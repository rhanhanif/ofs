; user/vmchild.asm — the program an `exec` becomes, and the address it must not
; still have.
;
; `user/vm.asm` maps a page at a fixed address before it forks, and its child
; `exec`s this image. `exec` builds a new address space out of this image's own
; segments (`specs/vma.md` V11), so the address below has no region behind it and
; the load faults. A kernel that copied the old region list into the new space
; would hand back the parent's magic instead, and this program would print and
; exit with STATUS_REACHED instead of being killed.
;
; It touches no stack on purpose: `user/vm.asm` counts the pages it caused to be
; filled, and a `call` here would be one more of them.

BITS 64
default rel

%define SYS_PROC_EXIT   0x0001

%define FIX_ADDR        0x30000000
%define STATUS_REACHED 0xE1

section .text
global _start
_start:
    mov     eax, dword [FIX_ADDR]
    mov     edi, STATUS_REACHED
    mov     rax, SYS_PROC_EXIT
    syscall
    hlt

section .rodata
    ; Nothing: this program exists to fault, and a message it could only print
    ; after the fault would never be printed.
section .bss
    ; Nothing either.
section .data
    ; Nothing.
