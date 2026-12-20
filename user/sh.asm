; user/sh.asm — the shell: a prompt, a line, and three commands.
;
; It is the first program in this system written for a human rather than for a
; check. That changes what it has to do: it must echo what is typed so the typist
; can see it, it must handle backspace, and it must not be surprised by an empty
; line. Everything it prints goes through `tty_write`, which is the console's
; output side without the pid prefix `log_write` puts on every line.
;
; It reads one character per call rather than a line's worth, so that a character
; typed while the previous command is being run is still in the ring for this one
; (`specs/tty.md` T10). The kernel does not echo and does not interpret: the
; erasing backspace below is this program's decision (`specs/tty.md` T7, T11).
;
; Layout comes from user/linker.ld: code at 0x400000, data at 0x600000.

BITS 64
default rel

%define SYS_PROC_EXIT 0x0001
%define SYS_TTY_READ  0x0610
%define SYS_TTY_WRITE 0x0611

; The four bytes of a command, as a little-endian dword: memory order 'e','c','h','o'
; is 0x6F686365. Written out rather than as 'echo' because NASM's character
; constants are big-endian, which is the opposite of what a `cmp` against memory
; needs, and a comment is cheaper than the confusion.
%define W_ECHO 0x6F686365
%define W_HELP 0x706C6568
%define W_EXIT 0x74697865
%define SPACE  0x20
%define BACKSPACE 0x08
%define CR 0x0D
%define LF 0x0A

%define LINE_MAX 63

%define STATUS_READ  0x81
%define STATUS_WRITE 0x82

section .text
global _start
_start:
    call    prompt

.next:
; One character, blocking in the kernel while the ring is empty.
    mov     rax, SYS_TTY_READ
    lea     rdi, [character]
    mov     esi, 1
    syscall
    cmp     rax, 1
    jne     fail_read
    movzx   eax, byte [character]

    cmp     al, BACKSPACE
    je      .erase
    cmp     al, CR
    je      .line_end
    cmp     al, LF
    je      .line_end
    cmp     al, SPACE
    jb      .next                       ; other control bytes are not ours
    jmp     .take

; A printable byte: keep it if there is room, and show it either way so the line on
; screen is the line the shell has.
.take:
    mov     rbx, [length]
    cmp     rbx, LINE_MAX
    jae     .next
    mov     [line + rbx], al
    inc     rbx
    mov     [length], rbx
    mov     [character], al
    lea     rdi, [character]
    mov     esi, 1
    call    output
    jmp     .next

; T11: the byte leaves the line and `\b \b` takes it off the screen. At the start
; of a line there is nothing to erase, so nothing is printed.
.erase:
    mov     rbx, [length]
    test    rbx, rbx
    jz      .next
    dec     rbx
    mov     [length], rbx
    lea     rdi, [erase]
    mov     esi, 3
    call    output
    jmp     .next

.line_end:
    lea     rdi, [newline]
    mov     esi, 1
    call    output
    call    run_line
    mov     qword [length], 0
    call    prompt
    jmp     .next

; --- what the line said ------------------------------------------------------
run_line:
    push    rbx
    mov     rbx, [length]
    test    rbx, rbx
    jz      .done                       ; an empty line does nothing at all

    cmp     rbx, 4
    jb      .unknown

    mov     eax, [line]
    cmp     eax, W_HELP
    jne     .not_help
    cmp     rbx, 4
    jne     .unknown
    lea     rdi, [help_text]
    mov     esi, help_text_len
    call    output
    jmp     .newline

.not_help:
    cmp     eax, W_EXIT
    jne     .not_exit
    cmp     rbx, 4
    jne     .unknown
    jmp     exit_clean

.not_exit:
    cmp     eax, W_ECHO
    jne     .unknown
    cmp     rbx, 4
    je      .newline                    ; bare `echo`: an empty line of output
    cmp     byte [line + 4], SPACE
    jne     .unknown
    lea     rdi, [line + 5]
    mov     rsi, rbx
    sub     rsi, 5
    call    output
    jmp     .newline

; T12: the first word, then the complaint. Printing the whole line would repeat
; the spaces the typist left in it.
.unknown:
    xor     rsi, rsi
.scan:
    cmp     rsi, rbx
    jae     .scanned
    cmp     byte [line + rsi], SPACE
    je      .scanned
    inc     rsi
    jmp     .scan
.scanned:
    lea     rdi, [line]
    call    output
    lea     rdi, [no_such]
    mov     esi, no_such_len
    call    output

.newline:
    lea     rdi, [newline]
    mov     esi, 1
    call    output
.done:
    pop     rbx
    ret

; --- output ------------------------------------------------------------------
; rdi = bytes, rsi = length. Never blocks and never fails in a way this program
; can act on: the console is always there.
; The call's two arguments are already where the syscall wants them: `rdi` is the
; buffer and `rsi` its length, which is the order every call in this ABI uses.
output:
    mov     rax, SYS_TTY_WRITE
    syscall
    ret

prompt:
    lea     rdi, [prompt_text]
    mov     esi, prompt_text_len
    call    output
    ret

; --- exits -------------------------------------------------------------------
exit_clean:
    mov     rax, SYS_PROC_EXIT
    xor     edi, edi
    syscall

fail_read:
    mov     rax, SYS_PROC_EXIT
    mov     edi, STATUS_READ
    syscall

section .rodata
prompt_text: db "ofs> "
prompt_text_len equ $ - prompt_text
newline:     db 10
erase:       db 8, " ", 8
no_such:     db ": no such command"
no_such_len  equ $ - no_such
help_text:   db "echo <text>  print the rest of the line", 10
             db "help         this list", 10
             db "exit         end the shell", 10
help_text_len equ $ - help_text

section .data
length:    dq 0

section .bss
character: resb 1
line:      resb LINE_MAX + 1
