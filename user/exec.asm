; user/exec.asm — a program that forks, has the child become another program, and
; checks what survived the change.
;
; exec is the only syscall that destroys its caller's memory, so the test is a list
; of things that must be gone afterwards (the marker, the register file) and a list
; of things that must not be (the pid, the arguments).
;
; Layout comes from user/linker.ld: code at 0x400000, data at 0x600000.
;
; The marker lives at MARKER_ADDRESS, the first word of `.bss` (which
; user/linker.ld places at a fixed address), so the parent and the child image
; cannot disagree about where to look: the address is written in both files, not
; derived from a linker symbol either image could lay out differently.

BITS 64
default rel

%define SYS_PROC_EXIT   0x0001
%define SYS_PROC_FORK   0x0002
%define SYS_PROC_EXEC   0x0003
%define SYS_PROC_WAIT   0x0004
%define SYS_PROC_GETPID 0x0005
%define SYS_FILE_WRITE  0x0103
%define SYS_PIPE        0x0204
%define SYS_LOG_WRITE   0x0900

%define MARKER_ADDRESS  0x601000
%define MARKER          0x600DF00D
%define HAND_ME_DOWN    0xDEADBEEF      ; left in %r12 across the exec
%define CHILD_STATUS    0x42

%define STATUS_WAIT_PID  0x61
%define STATUS_WAIT_STAT 0x62
%define STATUS_NOENT     0x63
%define STATUS_MARKER    0x64
%define STATUS_EXEC_BACK 0x65
%define STATUS_PIPE      0x66

section .text
global _start
_start:
    mov     dword [abs MARKER_ADDRESS], MARKER

    mov     rax, SYS_PROC_FORK
    syscall
    test    rax, rax
    jz      .child

; --- parent ------------------------------------------------------------------
    mov     r12, rax                    ; the child's pid
    mov     rax, SYS_PROC_WAIT
    mov     rdi, r12
    lea     rsi, [status]
    xor     edx, edx
    syscall
    cmp     rax, r12
    jne     .fail_wait_pid
    cmp     dword [status], CHILD_STATUS
    jne     .fail_wait_status

; A failed exec must be a no-op, not a partial one: the parent asks for an image
; that does not exist and then checks that it is still itself.
    mov     rax, SYS_PROC_EXEC
    lea     rdi, [missing_name]
    xor     esi, esi
    xor     edx, edx
    syscall
    cmp     rax, -2                     ; -ENOENT
    jne     .fail_noent

    cmp     dword [abs MARKER_ADDRESS], MARKER
    jne     .fail_marker

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [parent_message]
    mov     rdx, parent_message_len
    syscall

    xor     edi, edi
    mov     rax, SYS_PROC_EXIT
    syscall
    hlt

; --- child -------------------------------------------------------------------
.child:
; Everything below this comment happens in the parent's copy of the image and ends
; when exec succeeds. If any of it is still visible afterwards, exec did not replace
; what it says it replaced.
    mov     r12, HAND_ME_DOWN

; The pid goes into the argument list, because after the exec there is no register
; and no page left to carry it. This process's own pid, read before the call.
    mov     rax, SYS_PROC_GETPID
    syscall
    lea     rdi, [pid_text]
    call    dec_write

; argv and envp as this program builds them: pointers into its own data page, which
; the kernel has to read before it destroys that page.
    lea     rax, [argument_0]
    mov     [argument_vector], rax
    lea     rax, [argument_1]
    mov     [argument_vector + 8], rax
    lea     rax, [argument_2]
    mov     [argument_vector + 16], rax
    lea     rax, [pid_text]
    mov     [argument_vector + 24], rax
    mov     qword [argument_vector + 32], 0

    lea     rax, [environment_0]
    mov     [environment_vector], rax
    mov     qword [environment_vector + 8], 0

; A pipe, before the exec, with one byte in it. No handle is open in this image, so
; the two ends land on handles 1 and 2, which is what lets the image that replaces
; this one use them without being told. What it reads there is the check
; `specs/pipe.md` P13 makes: exec replaces the memory and the image, and the handle
; table is neither.
    mov     rax, SYS_PIPE
    lea     rdi, [pipe_pair]
    syscall
    test    rax, rax
    jnz     .fail_pipe
    cmp     qword [pipe_pair], 1
    jne     .fail_pipe
    cmp     qword [pipe_pair + 8], 2
    jne     .fail_pipe

    mov     rax, SYS_FILE_WRITE
    mov     rdi, [pipe_pair + 8]
    lea     rsi, [survivor]
    mov     edx, 1
    syscall
    cmp     rax, 1
    jne     .fail_pipe

    mov     rax, SYS_PROC_EXEC
    lea     rdi, [child_name]
    lea     rsi, [argument_vector]
    lea     rdx, [environment_vector]
    syscall

; exec returns only to say it failed, and this program has nothing sensible to do
; about that: a child that keeps running is a child that was never replaced.
    mov     edi, STATUS_EXEC_BACK
    mov     rax, SYS_PROC_EXIT
    syscall
    hlt

.fail_wait_pid:
    mov     edi, STATUS_WAIT_PID
    jmp     .die
.fail_wait_status:
    mov     edi, STATUS_WAIT_STAT
    jmp     .die
.fail_noent:
    mov     edi, STATUS_NOENT
    jmp     .die
.fail_marker:
    mov     edi, STATUS_MARKER
    jmp     .die
.fail_pipe:
    mov     edi, STATUS_PIPE
.die:
    mov     rax, SYS_PROC_EXIT
    syscall
    hlt

; dec_write(rdi = buffer, rax = value): the value in decimal, then a NUL.
dec_write:
    lea     rsi, [rdi + 24]             ; digits are built backwards from here
    mov     byte [rsi], 0
    mov     r8, 10
.digits:
    xor     edx, edx
    div     r8
    add     dl, '0'
    dec     rsi
    mov     [rsi], dl
    test    rax, rax
    jnz     .digits
.copy:
    mov     al, [rsi]
    mov     [rdi], al
    inc     rsi
    inc     rdi
    test    al, al
    jnz     .copy
    ret

section .rodata
child_name:
    db "/exec-child", 0
missing_name:
    db "/nobody", 0

argument_0:
    db "exec-child", 0
argument_1:
    db "hello", 0
argument_2:
    db "4242", 0
environment_0:
    db "OFS=1", 0

parent_message:
    db "a failed exec left this program alone", 0x0A
parent_message_len equ $ - parent_message

survivor:   db 'k'

section .bss
; The word at MARKER_ADDRESS. Both this image and the one it becomes reserve it,
; because after the exec the child must find it zero: a marker that survived would
; mean the new image is standing in the old one's frames (`specs/exec.md` E5).
marker_slot:
    resq 1
pipe_pair:  resq 2
status:
    resd 1
pid_text:
    resb 32
argument_vector:
    resq 5
environment_vector:
    resq 2
