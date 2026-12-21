; user/threadfault.asm — a thread faults, and the process is what dies.
;
; A fault in a thread is not a fault in a thread: the whole process ends, because
; the address space, the handles and the stack the others stand in are the
; process's, and a context that dies under the others leaves them with nothing they
; can trust (specs/threads.md T10).
;
; So this program does the one thing a test can do about it: it starts a thread that
; executes an invalid instruction and then spins. If the fault ended only the
; thread, this program would reach the end of the spin, print that it survived, and
; exit with a status; the boot test requires that line to be absent, so either half
; of the mistake fails the run.
;
; Layout comes from user/linker.ld: code at 0x400000, data at 0x600000.

BITS 64
default rel

%define SYS_PROC_EXIT     0x0001
%define SYS_THREAD_CREATE 0x0020
%define SYS_THREAD_EXIT   0x0021
%define SYS_LOG_WRITE     0x0900

%define STATUS_CREATE 0xB1
%define STATUS_SURVIVED 0xB2

section .text
global _start
_start:
    mov     rsi, message_before
    mov     rdx, message_before_len
    call    say

    lea     rax, [boom]
    mov     [request], rax
    mov     qword [request + 8], 0x009FF000
    mov     qword [request + 16], 0
    mov     qword [request + 24], 0

    mov     rax, SYS_THREAD_CREATE
    lea     rdi, [request]
    syscall
    test    rax, rax
    jle     .fail_create

; Spin long enough that the fault has certainly happened if it is going to. The
; fault kills this context where it stands, so reaching the end of the loop means
; the fault did not end the process.
    mov     ecx, 0x4000000
.spin:
    dec     ecx
    jnz     .spin

    mov     rsi, message_survived
    mov     rdx, message_survived_len
    call    say
    mov     edi, STATUS_SURVIVED
    jmp     .die

.fail_create:
    mov     edi, STATUS_CREATE

.die:
    mov     rax, SYS_PROC_EXIT
    syscall
    hlt

; --- the thread that does something no program may do ----------------------
boom:
    ud2                                 ; #UD, vector 6, at ring 3
    xor     edi, edi
    mov     rax, SYS_THREAD_EXIT
    syscall
    hlt

say:
    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    syscall
    ret

section .rodata
message_before:
    db "thread: a fault in a thread ends its process", 0x0A
message_before_len equ $ - message_before

message_survived:
    db "thread: the process survived a fault in its thread", 0x0A
message_survived_len equ $ - message_survived

section .bss
request: resq 4
