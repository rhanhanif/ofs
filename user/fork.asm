; user/fork.asm — a parent, a child, and the memory between them.
;
; fork is the first syscall whose result cannot be faked by the kernel: the child
; is a copy of a *running* program, so what it can see and what it cannot is the
; whole test. Nothing here checks a bookkeeping number; every check is two
; programs disagreeing about what one address holds.
;
; Layout comes from user/linker.ld: code at 0x400000, data at 0x600000.

BITS 64
default rel

%define SYS_PROC_EXIT   0x0001
%define SYS_PROC_FORK   0x0002
%define SYS_PROC_WAIT   0x0004
%define SYS_PROC_GETPID 0x0005
%define SYS_LOG_WRITE   0x0900

%define STATUS_FORK      0x41
%define STATUS_MEMORY    0x51
%define STATUS_WAIT_PID  0x52
%define STATUS_WAIT_STAT 0x53
%define STATUS_ECHILD    0x54
%define STATUS_COPY      0x55
%define STATUS_STACK     0x56

; What the child exits with, so the parent's wait has a value to carry.
%define CHILD_STATUS     0x42

; The parent writes this before the fork; both copies must keep it.
%define MAGIC            0x600DF00D
; The child writes this after the fork; the parent must never see it.
%define CHILD_MAGIC      0x0BADCAFE

section .text
global _start
_start:
    mov     rax, SYS_PROC_GETPID
    syscall
    mov     rbx, rax                    ; this process's pid

    mov     dword [owned], MAGIC

    mov     rax, SYS_PROC_FORK
    syscall

    test    rax, rax
    jz      .child

; --- parent ------------------------------------------------------------------
; rax is the child's pid, and it cannot be ours.
    cmp     rax, rbx
    je      .fail_fork
    mov     r12, rax                    ; the child's pid, kept across the wait

; Before the child has run, our page still holds what we wrote. This is the cheap
; half of the check; the interesting half is repeated after the wait.
    cmp     dword [owned], MAGIC
    jne     .fail_memory

; The child is still spinning, so this must give up the CPU and be resumed when
; the child ends. If the kernel returned without waiting, the status below would
; be whatever the data page held.
;
; The stack pointer is recorded first and checked afterwards. A syscall returns to
; the stack it was made on, and so must one that blocked in the middle: if the
; kernel kept the user stack pointer in one place for all processes, the parent
; would come back on the child's stack, which no amount of memory checking would
; notice.
    mov     [stack_before], rsp

    mov     rax, SYS_PROC_WAIT
    mov     rdi, r12
    lea     rsi, [status]
    xor     edx, edx
    syscall
    cmp     rax, r12                    ; the pid of the child that ended
    jne     .fail_wait_pid
    cmp     dword [status], CHILD_STATUS
    jne     .fail_wait_status

    mov     rax, rsp
    cmp     rax, [stack_before]
    jne     .fail_stack

; The child wrote CHILD_MAGIC into its own copy of this page. If we can see it,
; the "copy" was a shared mapping and every isolation claim in the kernel is
; false.
    cmp     dword [owned], MAGIC
    jne     .fail_memory

; A second wait for a child that has already been collected has nothing to wait
; for, and saying so is the difference between wait and a hang.
    mov     rax, SYS_PROC_WAIT
    mov     rdi, r12
    xor     esi, esi
    xor     edx, edx
    syscall
    cmp     rax, -18                    ; -ECHILD
    jne     .fail_echild

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [parent_message]
    mov     rdx, parent_message_len
    syscall

    xor     edi, edi                    ; status 0: every check held
    mov     rax, SYS_PROC_EXIT
    syscall
    hlt                                 ; never reached

; --- child -------------------------------------------------------------------
.child:
; rax is 0 here and nowhere else, which is how the two sides know which one they
; are. The data page must already hold what the parent wrote before the fork.
    cmp     dword [owned], MAGIC
    jne     .child_fail_copy

; Move off the stack the parent left this process on, for the rest of its life.
;
; Not for the child's benefit: the two stack pages are *copies at the same
; addresses*, so a kernel that kept one saved user stack pointer for all
; processes would hand the parent the child's value and the parent would not
; notice, because the address is valid in its own page too. Making the child
; stand somewhere else is what turns "the parent resumed on the wrong stack" into
; something the parent can observe (specs/process-lifecycle.md L17). The window is
; 2 MiB and the parent's stack starts at its top, so 2 KiB down is still inside
; it.
    sub     rsp, 0x800

; Claim the page in this copy only. The parent must not see this value, and this
; process must not see the parent change its own.
    mov     dword [owned], CHILD_MAGIC

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [child_message]
    mov     rdx, child_message_len
    syscall

; Spin long enough that the parent is certainly inside proc_wait before this
; exits: several timer ticks, so the parent is resumed, reaches the wait, and
; blocks. Without it, "the parent blocked" would be a race the test could not
; distinguish from "the child had already finished".
    mov     ecx, 0x4000000
.spin:
    dec     ecx
    jnz     .spin

; The parent wrote MAGIC before the fork; if this process now reads CHILD_MAGIC,
; it is still reading its own page and nobody has overwritten it.
    cmp     dword [owned], CHILD_MAGIC
    jne     .child_fail_copy

    mov     edi, CHILD_STATUS
    mov     rax, SYS_PROC_EXIT
    syscall
    hlt

.child_fail_copy:
    mov     edi, STATUS_COPY
    mov     rax, SYS_PROC_EXIT
    syscall
    hlt

.fail_fork:
    mov     edi, STATUS_FORK
    jmp     .die
.fail_memory:
    mov     edi, STATUS_MEMORY
    jmp     .die
.fail_wait_pid:
    mov     edi, STATUS_WAIT_PID
    jmp     .die
.fail_wait_status:
    mov     edi, STATUS_WAIT_STAT
    jmp     .die
.fail_echild:
    mov     edi, STATUS_ECHILD
    jmp     .die
.fail_stack:
    mov     edi, STATUS_STACK

.die:
    mov     rax, SYS_PROC_EXIT
    syscall
    hlt

section .rodata
child_message:
    db "child says the copy is a copy"
    db 0x0A
child_message_len equ $ - child_message

parent_message:
    db "wait returned the child's pid and status"
    db 0x0A
parent_message_len equ $ - parent_message

section .bss
status:
    resd 1

section .data
owned:
    dd 0
stack_before:
    dq 0
