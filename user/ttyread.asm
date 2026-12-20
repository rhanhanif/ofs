; user/ttyread.asm — asks the console for one character and reports it.
;
; Two copies of this run at once in the tty self test. Each one blocks in the
; kernel until a character exists, prints which character it got, and exits 0.
; What the test then checks is that one typed character produced exactly one of
; these lines: the queue has one byte and one reader gets it (`specs/tty.md` T6).
;
; Before it asks for a real character it asks for one at an address it may not
; write, and requires -EFAULT. That call is what makes "the range is checked
; before a character is taken" a statement about behaviour: a kernel that checked
; afterwards would consume the character and answer 1, and this program would end
; with a failure status instead (`specs/tty.md` T2).
;
; The pid is not printed by this program. It does not need to be: `log_write`
; prefixes every line with the pid the kernel knows, which is the one number a
; program cannot be wrong about.

BITS 64
default rel

%define SYS_PROC_EXIT 0x0001
%define SYS_TTY_READ  0x0610
%define SYS_TTY_WRITE 0x0611
%define SYS_LOG_WRITE 0x0900

%define STATUS_READ  0x81
%define STATUS_LOG   0x82
%define STATUS_GUARD 0x83

; A page this program never maps. Nothing to do with the stack or the data page,
; so a write there is the kernel's business to refuse.
%define UNMAPPED      0x1000

; The kernel's `-EFAULT`, which is its own numbering, not Linux's.
%define EFAULT        -7

section .text
global _start
_start:
; T2: the destination is checked before the queue is touched, even when the queue
; is empty -- the answer is -EFAULT, not a wait for a character to spend on it.
    mov     rax, SYS_TTY_READ
    mov     edi, UNMAPPED
    mov     esi, 1
    syscall
    cmp     rax, EFAULT
    jne     .fail_guard

; T15: the same on the writing side. An unreadable range prints nothing and
; faults nowhere; the answer is the same -EFAULT.
    mov     rax, SYS_TTY_WRITE
    mov     edi, UNMAPPED
    mov     esi, 4
    syscall
    cmp     rax, EFAULT
    jne     .fail_guard

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [guard_message]
    mov     rdx, guard_message_len
    syscall
    cmp     rax, guard_message_len
    jne     .fail_log

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [write_guard]
    mov     rdx, write_guard_len
    syscall
    cmp     rax, write_guard_len
    jne     .fail_log

; T8: two bytes asked for, one byte available, one byte returned. A call that
; waited for the buffer to fill would answer 2 here -- the second character is
; typed 600 ms later -- and this program would report a failure status.
    mov     rax, SYS_TTY_READ
    lea     rdi, [characters]
    mov     esi, 2
    syscall
    cmp     rax, 1
    jne     .fail_read

; The template is in the writable page and the character is stored into the gap
; between the quotes, so the message is one buffer with one length.
    mov     al, [characters]
    mov     [message + message_gap], al

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [message]
    mov     rdx, message_len
    syscall
    cmp     rax, message_len
    jne     .fail_log

    mov     rax, SYS_PROC_EXIT
    xor     edi, edi
    syscall

.fail_guard:
    mov     rax, SYS_PROC_EXIT
    mov     edi, STATUS_GUARD
    syscall
.fail_read:
    mov     rax, SYS_PROC_EXIT
    mov     edi, STATUS_READ
    syscall
.fail_log:
    mov     rax, SYS_PROC_EXIT
    mov     edi, STATUS_LOG
    syscall

section .data
guard_message:     db 'tty: reader refused a bad buffer'
guard_message_len  equ $ - guard_message

write_guard:       db 'tty: reader refused a bad write'
write_guard_len    equ $ - write_guard

message:     db 'tty: reader got "', 0, '"'
message_len  equ $ - message
message_gap  equ 17

section .bss
characters:  resb 2
