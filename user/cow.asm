; user/cow.asm — two processes, one frame, and the write that separates them.
;
; fork no longer copies the window: the parent's pages are mapped read-only in the
; child and become two pages only when one side writes. This program is the whole
; of that promise from the outside. Every check is two processes disagreeing about
; what one address holds, and the pipe is there so the disagreement can be ordered
; without a spin that would only usually be long enough.
;
; The stack check is the other half of the slice: the parent's stack page is a
; promise until the parent writes it, and a promise that arrived with the value in
; it is the proof that a fill and a share agree about what a page is.
;
; Layout comes from user/linker.ld: code at 0x400000, data at 0x600000, and `.bss`
; a page above the data.

BITS 64
default rel

%define SYS_PROC_EXIT   0x0001
%define SYS_PROC_FORK   0x0002
%define SYS_PROC_WAIT   0x0004
%define SYS_FILE_READ   0x0102
%define SYS_FILE_WRITE  0x0103
%define SYS_PIPE        0x0204
%define SYS_LOG_WRITE   0x0900

%define STATUS_PIPE      0xC1
%define STATUS_FORK      0xC2
%define STATUS_PARENT    0xC3
%define STATUS_CHILD     0xC4
%define STATUS_STACK     0xC5
%define STATUS_ORDER     0xC6
%define STATUS_WAIT      0xC7
%define STATUS_PROMISE   0xC8
%define STATUS_SIGNAL    0xC9

; Two pipes, and each side reads the one the other writes. One pipe would not do:
; the fork copies the handle table, so both sides would share one read position and
; the child could read back the byte it wrote instead of waiting for its parent.
;
; Handles come out of `pipe` in the order the ABI says, read then write, so the
; first pipe is 0 and 1 and the second is 2 and 3.
%define PARENT_HEARS 0     ; the read end of the first pipe
%define CHILD_SAYS   1     ; the write end of the first pipe
%define CHILD_HEARS  2     ; the read end of the second pipe
%define PARENT_SAYS  3     ; the write end of the second pipe

; The parent writes this into the cell before the fork. Both sides must see it
; until one of them writes, and after that neither may see the other's value.
%define PARENT_FIRST   0x600D0001
%define CHILD_OWN      0x600D0002
%define PARENT_SECOND  0x600D0003

; 8 KiB below the initial stack pointer: inside the stack slot, on a page the
; program has not touched, so reading or writing it is the first access to it.
%define STACK_PROBE    0x2000
%define STACK_MAGIC    0x600D57AC

; 12 KiB down: a stack page that neither side ever touches with an instruction.
; The kernel is the only reader and writer it ever has, because the promise is
; handed to a syscall rather than loaded from. A fresh page holds zeroes, and that
; is what the other side must receive (`specs/cow.md` D2, P4).
%define PROMISE_PROBE  0x3000

; The parent's half of the clock. Nonzero, so a byte that arrived from the fresh
; page above cannot be mistaken for it.
%define SIGNAL         0x5A

section .text
global _start
_start:
    mov     qword [rsp - STACK_PROBE], STACK_MAGIC
    mov     dword [cell], PARENT_FIRST

; The pipes are the clock. Each side reads a byte the other wrote, so "after the
; other side wrote the cell" is an ordering the kernel already guarantees rather
; than a spin that hopes to be long enough.
    mov     rax, SYS_PIPE
    lea     rdi, [pair]
    syscall
    test    rax, rax
    jnz     fail_pipe
    mov     rax, SYS_PIPE
    lea     rdi, [pair + 16]
    syscall
    test    rax, rax
    jnz     fail_pipe

    mov     rax, SYS_PROC_FORK
    syscall
    test    rax, rax
    js      fail_fork
    jz      child

; --- parent ------------------------------------------------------------------
    mov     r12, rax                    ; the child's pid, kept across the wait

; The child has written CHILD_OWN and said so. Our cell must still hold what we
; wrote before the fork: if the child's write reached us, the frame was shared and
; the copy-on-write never happened.
    mov     rdi, [pair + 8 * PARENT_HEARS]
    call    cow_read_byte
; The child's byte came out of a page whose contents the kernel had to invent, and
; a fresh page is zeroes. A byte that is not zero means the page was not fresh, or
; the kernel served the read with something other than the page.
    cmp     byte [scratch], 0
    jne     fail_signal
    cmp     dword [cell], PARENT_FIRST
    jne     fail_parent

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [message_parent]
    mov     rdx, message_parent_len
    syscall

; Now it is our turn to write, and the child is told to look again.
    mov     dword [cell], PARENT_SECOND
    mov     byte [scratch], SIGNAL
    mov     rdi, [pair + 8 * PARENT_SAYS]
    call    cow_write_byte

    mov     rax, SYS_PROC_WAIT
    mov     rdi, r12
    lea     rsi, [status]
    xor     edx, edx
    syscall
    cmp     rax, r12
    jne     fail_wait
    cmp     dword [status], 0
    jne     fail_wait

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [message_done]
    mov     rdx, message_done_len
    syscall

    xor     edi, edi
    mov     rax, SYS_PROC_EXIT
    syscall
    hlt

; --- child -------------------------------------------------------------------
child:
; The parent wrote PARENT_FIRST before the fork. Reading it here proves the child
; was handed the parent's frame and its contents, not a fresh zeroed one.
    cmp     dword [cell], PARENT_FIRST
    jne     fail_child

; The stack page the parent wrote is shared the same way, which is what makes a
; promise, a fill and a share one mechanism instead of three.
    cmp     qword [rsp - STACK_PROBE], STACK_MAGIC
    jne     fail_stack

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [message_child_read]
    mov     rdx, message_child_read_len
    syscall

; Claim the cell in this copy only, then tell the parent it has been written.
    mov     dword [cell], CHILD_OWN

; The signal is a byte read out of the promise page, not out of `.bss`: this is the
; program asking the kernel to look at memory the tables do not have yet, which the
; kernel must fill rather than refuse (`specs/cow.md` P4). A refusal would come back
; as -EFAULT instead of one byte.
    mov     rax, SYS_FILE_WRITE
    mov     rdi, [pair + 8 * CHILD_SAYS]
    lea     rsi, [rsp - PROMISE_PROBE]
    mov     edx, 1
    syscall
    cmp     rax, 1
    jne     fail_promise

; Wait for the parent's write, then look again. Our value must have survived it.
;
; The parent's byte is read into the same promise page. This is the other half of
; P4: the kernel is writing memory that is not in the tables yet, and it has to make
; the page before it writes, the same way the fault path would.
    mov     rax, SYS_FILE_READ
    mov     rdi, [pair + 8 * CHILD_HEARS]
    lea     rsi, [rsp - PROMISE_PROBE]
    mov     edx, 1
    syscall
    cmp     rax, 1
    jne     fail_promise
; The page is present now, so this load is an ordinary one: the value it finds is
; what the kernel wrote, not a fault and not a zero.
    cmp     byte [rsp - PROMISE_PROBE], SIGNAL
    jne     fail_signal

    cmp     dword [cell], CHILD_OWN
    jne     fail_order

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [message_child_kept]
    mov     rdx, message_child_kept_len
    syscall

    xor     edi, edi
    mov     rax, SYS_PROC_EXIT
    syscall
    hlt

; --- the two-byte clock --------------------------------------------------------
cow_read_byte:
    mov     rax, SYS_FILE_READ
    lea     rsi, [scratch]
    mov     edx, 1
    syscall
    cmp     rax, 1
    jne     fail_order
    ret

cow_write_byte:
    mov     rax, SYS_FILE_WRITE
    lea     rsi, [scratch]
    mov     edx, 1
    syscall
    cmp     rax, 1
    jne     fail_order
    ret

; --- failures ------------------------------------------------------------------
fail_pipe:
    mov     edi, STATUS_PIPE
    jmp     die
fail_fork:
    mov     edi, STATUS_FORK
    jmp     die
fail_parent:
    mov     edi, STATUS_PARENT
    jmp     die
fail_child:
    mov     edi, STATUS_CHILD
    jmp     die
fail_stack:
    mov     edi, STATUS_STACK
    jmp     die
fail_order:
    mov     edi, STATUS_ORDER
    jmp     die
fail_wait:
    mov     edi, STATUS_WAIT
    jmp     die
fail_promise:
    mov     edi, STATUS_PROMISE
    jmp     die
fail_signal:
    mov     edi, STATUS_SIGNAL

die:
    mov     rax, SYS_PROC_EXIT
    syscall
    hlt

section .rodata
message_child_read:
    db "cow: the child read the page its parent wrote"
    db 0x0A
message_child_read_len equ $ - message_child_read

message_parent:
    db "cow: the child's write did not reach the parent"
    db 0x0A
message_parent_len equ $ - message_parent

message_child_kept:
    db "cow: the parent's write after the child's did not reach the child"
    db 0x0A
message_child_kept_len equ $ - message_child_kept

message_done:
    db "cow: the child's stack came back with the value it left there"
    db 0x0A
message_done_len equ $ - message_done

section .bss
pair:
    resq 4
status:
    resd 1
scratch:
    resb 1
cell:
    resd 1

section .data
    ; Nothing: every address this program names is in `.bss`, which is what makes
    ; the data page a page the loader maps and the stack a page the kernel fills.
