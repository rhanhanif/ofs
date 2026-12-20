; user/rogue.asm — a program that does something a ring 3 program may not do.
;
; `cli` is privileged. If the CPU is really at ring 3 the instruction raises a
; general protection fault, and the kernel must catch it, report it, and terminate
; this task without dying itself. If the CPU is still at ring 0, `cli` succeeds,
; this program reaches its own `proc_exit(7)`, and the kernel reports a task that
; exited instead of faulting — which is the failure the test is looking for.

BITS 64
default rel

%define SYS_PROC_EXIT   0x0001
%define SYS_LOG_WRITE   0x0900

section .text
global _start
_start:
    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [banner]
    mov     rdx, banner_len
    syscall

; Privileged: only ring 0 may clear the interrupt flag.
    cli

; Unreachable if ring 3 is real.
    mov     edi, 7
    mov     rax, SYS_PROC_EXIT
    syscall
    hlt

section .rodata
banner:
    db "[ofs-user] attempting a privileged instruction"
    db 0x0A
banner_len equ $ - banner
