; user/stresschild.asm — the image a stress child becomes when it execs.
;
; It exists so that `exec` in the stress loop is a real `exec` and still costs the
; log nothing: one line per iteration would be a serial log of a hundred thousand
; lines in an hour, and the evidence the run is about is the loop's counters, not a
; transcript. It ends at once and with status 0, so the parent's check of the
; status is a check that the new image ran and did not fault.
;
; Anything this program prints would be printed by a process whose image is not
; the stress program's, which would make the parent's accounting ambiguous.

BITS 64
default rel

%define SYS_PROC_EXIT      0x0001

section .text
global _start
_start:
    xor     edi, edi
    mov     rax, SYS_PROC_EXIT
    syscall
    hlt                                 ; never reached
