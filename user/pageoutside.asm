; user/pageoutside.asm — an address outside every slot.
;
; The window is three 2 MiB slots starting at 0x400000, so 0xC00000 is the first
; address past it. It is not "a page nobody mapped yet": it is not in the window at
; all, and the kernel's answer is the one it gives any bad address at ring 3 — the
; process ends, with the vector and the address in the log (specs/cow.md P3).
;
; The structure is the same as pagegap.asm's, and for the same reason: one line
; before the fault proves the program got there, and a line after it must never
; appear.

BITS 64
default rel

%define SYS_PROC_EXIT 0x0001
%define SYS_LOG_WRITE 0x0900

; One byte past the last slot: the stack slot ends where 0xC00000 begins.
%define FAULT_ADDRESS 0xC00000

section .text
global _start
_start:
    mov     rsi, message_touching
    mov     rdx, message_touching_len
    call    say

    mov     rax, [abs FAULT_ADDRESS]

; Reached only if the kernel answered a fault outside the window with a page.
    mov     rsi, message_served
    mov     rdx, message_served_len
    call    say
    xor     edi, edi
    mov     rax, SYS_PROC_EXIT
    syscall
    hlt

say:
    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    syscall
    ret

section .rodata
message_touching:
    db "pagefault: reading an address outside the window"
    db 0x0A
message_touching_len equ $ - message_touching

message_served:
    db "pagefault: an address outside the window was served"
    db 0x0A
message_served_len equ $ - message_served
