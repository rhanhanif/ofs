; user/pagegap.asm — a page inside a slot that no segment covers.
;
; The window is three slots and the loader maps the pages a segment's `memsz`
; covers, so the rest of the data slot is *absent*: not a zeroed page, not a
; promise, nothing to fill (specs/cow.md P2). A program that reads there has
; addressed memory it never asked for, and the kernel's answer is to end it, not to
; invent a page.
;
; This program is that read. It prints one line first, so a run can tell "the fault
; happened" from "the program never got that far", and it prints a second line only
; if it survives — the boot test requires that second line to be absent, so a kernel
; that serves the fault fails on either count.

BITS 64
default rel

%define SYS_PROC_EXIT 0x0001
%define SYS_LOG_WRITE 0x0900

; Inside the data slot (0x600000 .. 0x800000), far past `.bss`, so no segment
; covers it and the page table has no entry for it.
%define FAULT_ADDRESS 0x7F0000

section .text
global _start
_start:
    mov     rsi, message_touching
    mov     rdx, message_touching_len
    call    say

; The fault. `specs/cow.md` P3: an address no page covers ends the process, and the
; kernel reports the address it died on.
    mov     rax, [abs FAULT_ADDRESS]

; Reached only if the kernel answered that fault with a page.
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
    db "pagefault: reading a page no segment covers"
    db 0x0A
message_touching_len equ $ - message_touching

message_served:
    db "pagefault: a page no segment covers was mapped"
    db 0x0A
message_served_len equ $ - message_served
