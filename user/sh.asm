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
%define SYS_PROC_LIST 0x0007
%define SYS_FILE_OPEN 0x0100
%define SYS_FILE_CLOSE 0x0101
%define SYS_FILE_READ 0x0102
%define SYS_FILE_READDIR 0x0107
%define SYS_TTY_READ  0x0610
%define SYS_TTY_WRITE 0x0611

; The four bytes of a command, as a little-endian dword: memory order 'e','c','h','o'
; is 0x6F686365. Written out rather than as 'echo' because NASM's character
; constants are big-endian, which is the opposite of what a `cmp` against memory
; needs, and a comment is cheaper than the confusion.
%define W_ECHO 0x6F686365
%define W_HELP 0x706C6568
%define W_EXIT 0x74697865
; Two-byte commands, compared as a word: memory order 'l','s' is 0x736C.
%define W_LS   0x736C
%define W_PS   0x7370
%define SPACE  0x20
%define BACKSPACE 0x08
%define CR 0x0D
%define LF 0x0A

%define LINE_MAX 63

%define STATUS_READ  0x81
%define STATUS_WRITE 0x82
%define STATUS_PATH  0x83
%define STATUS_DIR   0x84
%define STATUS_LIST  0x85

; A name a command may reach: the namespace's own limit is 23 bytes.
%define PATH_MAX 23
; One directory record, as `file_readdir` defines it: `u32 ino`, `u32 kind`,
; `u8 name[24]`.
%define DIRENT 32
; How much of a file `cat` moves at a time.
%define CHUNK 256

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

; A printable byte: keep it if there is room and show what was kept, so the screen
; and the line agree. A byte that does not fit is dropped instead of shown: a
; character on screen that the shell did not take is the one lie a prompt can tell.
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

; The command word is everything before the first space. It is compared by its
; length and its bytes, not by a dword of the line: the line buffer is not cleared
; between lines, so the bytes after a short word are the previous line's.
;
; The length is also why the argument needs no check of its own: this scan stops at
; the first space, so a word shorter than the line is always followed by one, and
; `lsx` reaches `.unknown` because three letters is not `cat` -- not because the
; bytes after it were inspected.
    xor     rcx, rcx
.word:
    cmp     rcx, rbx
    jae     .word_done
    cmp     byte [line + rcx], SPACE
    je      .word_done
    inc     rcx
    jmp     .word
.word_done:
    cmp     rcx, 2
    je      .two
    cmp     rcx, 3
    je      .three
    cmp     rcx, 4
    je      .four
    jmp     .unknown

.two:
    cmp     word [line], W_LS
    je      .ls
    cmp     word [line], W_PS
    je      .ps
    jmp     .unknown

.three:
    cmp     word [line], 0x6163         ; 'c','a'
    jne     .unknown
    cmp     byte [line + 2], 't'
    jne     .unknown
    jmp     .cat

.four:
    cmp     dword [line], W_ECHO
    je      .echo
    cmp     dword [line], W_HELP
    je      .help
    cmp     dword [line], W_EXIT
    je      .exit
    jmp     .unknown

.help:
    cmp     rbx, 4
    jne     .unknown
    lea     rdi, [help_text]
    mov     esi, help_text_len
    call    output
    jmp     .newline

.exit:
    cmp     rbx, 4
    jne     .unknown
    jmp     exit_clean

.echo:
    cmp     rbx, 4
    je      .newline                    ; bare `echo`: an empty line of output
    lea     rdi, [line + 5]
    mov     rsi, rbx
    sub     rsi, 5
    call    output
    jmp     .newline

.ps:
    cmp     rbx, 2
    jne     .unknown
    call    run_ps
    jmp     .newline

.ls:
    cmp     rbx, 2
    je      .ls_root
    call    path_argument
    test    rax, rax
    jz      .ls_run
    cmp     rax, -1
    je      .ls_long
    lea     rdi, [ls_needs_name]
    mov     esi, ls_needs_name_len
    call    say
    jmp     .newline
.ls_long:
    lea     rdi, [ls_name_long]
    mov     esi, ls_name_long_len
    call    say
    jmp     .newline
.ls_run:
    call    run_ls
    jmp     .newline
.ls_root:
    mov     byte [path], '/'
    mov     byte [path + 1], 0
    call    run_ls
    jmp     .newline

.cat:
    cmp     rbx, 3
    jbe     .cat_no_name
    call    path_argument
    test    rax, rax
    jz      .cat_run
    cmp     rax, -1
    je      .cat_long
    lea     rdi, [cat_needs_name]
    mov     esi, cat_needs_name_len
    call    say
    jmp     .newline
.cat_long:
    lea     rdi, [cat_name_long]
    mov     esi, cat_name_long_len
    call    say
    jmp     .newline
.cat_run:
    call    run_cat
    jmp     .newline
.cat_no_name:
    lea     rdi, [cat_named]
    mov     esi, cat_named_len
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

; --- the argument of a command -------------------------------------------------
; The bytes after the command word and its one space, copied into `path` and ended
; with a NUL, because `file_open` takes a C string and the line is not one.
;
; Returns rax = 0 with [path] ready, -1 for a name longer than the namespace
; allows, or -2 when there is nothing after the space. Nothing is printed here:
; the message belongs to the command that was typed (`specs/shell.md` S2).
path_argument:
    mov     rsi, rbx                    ; rbx is still the line length
    xor     rcx, rcx
.skip_word:
    cmp     rcx, rsi
    jae     .empty
    cmp     byte [line + rcx], SPACE
    je      .found
    inc     rcx
    jmp     .skip_word
.found:
    inc     rcx
    mov     r8, rsi
    sub     r8, rcx                     ; the argument's length
    test    r8, r8
    jz      .empty
    cmp     r8, PATH_MAX
    ja      .too_long
    xor     r9, r9
.copy:
    cmp     r9, r8
    jae     .copied
    mov     al, [line + rcx + r9]
    mov     [path + r9], al
    inc     r9
    jmp     .copy
.copied:
    mov     byte [path + r9], 0
    xor     eax, eax
    ret
.empty:
    mov     rax, -2
    ret
.too_long:
    mov     rax, -1
    ret

; say(rdi, rsi): the bytes and the newline that ends them.
say:
    call    output
    lea     rdi, [newline]
    mov     esi, 1
    call    output
    ret

; --- ls -----------------------------------------------------------------------
; One name per line, in table order, from `file_readdir`'s 32-byte records. The
; root itself is not one of them: `/` is where the entries are, not an entry
; (`specs/ramfs.md` F17), so `ls` prints the contents and not the directory it was
; asked about — which is what every other shell does too.
run_ls:
    push    rbx
    mov     rax, SYS_FILE_OPEN
    lea     rdi, [path]
    xor     esi, esi                    ; O_RDONLY
    xor     edx, edx
    syscall
    test    rax, rax
    js      .fail_open
    mov     r12, rax                    ; the directory's handle

.next:
    mov     rax, SYS_FILE_READDIR
    mov     rdi, r12
    lea     rsi, [dirent]
    mov     edx, DIRENT
    syscall
    test    rax, rax
    js      .fail_list
    jz      .done
    lea     rdi, [dirent + 8]           ; the name field
    call    name_length
    mov     rsi, rax
    lea     rdi, [dirent + 8]
    call    output
    lea     rdi, [newline]
    mov     esi, 1
    call    output
    jmp     .next

.done:
    mov     rax, SYS_FILE_CLOSE
    mov     rdi, r12
    syscall
    pop     rbx
    ret

.fail_list:
    ; The handle is closed before the complaint: a command that leaves one open
    ; is a command that makes the next one fail for a reason nobody can see.
    mov     r15, rax
    mov     rax, SYS_FILE_CLOSE
    mov     rdi, r12
    syscall
    lea     rdi, [ls_prefix]
    mov     esi, ls_prefix_len
    call    output
    call    blame
    pop     rbx
    ret
.fail_open:
    mov     r15, rax
    lea     rdi, [ls_prefix]
    mov     esi, ls_prefix_len
    call    output
    call    blame
    pop     rbx
    ret

; --- cat ----------------------------------------------------------------------
; The file's bytes and nothing else: no added newline, no interpretation. A file
; that does not end with one leaves the prompt on the same line, which is what
; `cat` means.
run_cat:
    push    rbx
    mov     rax, SYS_FILE_OPEN
    lea     rdi, [path]
    xor     esi, esi
    xor     edx, edx
    syscall
    test    rax, rax
    js      .fail_open
    mov     r12, rax

.next:
    mov     rax, SYS_FILE_READ
    mov     rdi, r12
    lea     rsi, [chunk]
    mov     edx, CHUNK
    syscall
    test    rax, rax
    js      .fail_read
    jz      .done
    lea     rdi, [chunk]
    mov     rsi, rax
    call    output
    jmp     .next

.done:
    mov     rax, SYS_FILE_CLOSE
    mov     rdi, r12
    syscall
    pop     rbx
    ret
.fail_read:
    mov     r15, rax
    mov     rax, SYS_FILE_CLOSE
    mov     rdi, r12
    syscall
    lea     rdi, [cat_prefix]
    mov     esi, cat_prefix_len
    call    output
    call    blame
    pop     rbx
    ret
.fail_open:
    mov     r15, rax
    lea     rdi, [cat_prefix]
    mov     esi, cat_prefix_len
    call    output
    call    blame
    pop     rbx
    ret

; --- ps -----------------------------------------------------------------------
; The kernel's view of the process table, 16 bytes at a time: pid, parent, state.
; A header first, because three columns of numbers with no names are a puzzle.
run_ps:
    push    rbx
    mov     rax, SYS_PROC_LIST
    lea     rdi, [processes]
    mov     esi, PROCESS_BYTES
    syscall
    test    rax, rax
    js      .fail
    mov     r13, rax                    ; bytes written
    lea     rdi, [ps_header]
    mov     esi, ps_header_len
    call    output
    xor     r14, r14
.record:
    cmp     r14, r13
    jae     .done
    lea     rbx, [processes + r14]
    mov     edi, [rbx]
    call    print_dec
    lea     rdi, [gap]
    mov     esi, gap_len
    call    output
    mov     edi, [rbx + 4]
    call    print_dec
    lea     rdi, [gap]
    mov     esi, gap_len
    call    output
    mov     eax, [rbx + 8]
    call    state_name
    add     r14, 16
    jmp     .record
.done:
    pop     rbx
    ret
.fail:
    lea     rdi, [ps_failed]
    mov     esi, ps_failed_len
    call    output
    pop     rbx
    ret

; state_name(eax = 1..4): the word for it, and the newline that ends the row.
state_name:
    cmp     eax, 1
    jne     .two
    lea     rdi, [state_ready]
    mov     esi, state_ready_len
    jmp     .print
.two:
    cmp     eax, 2
    jne     .three
    lea     rdi, [state_running]
    mov     esi, state_running_len
    jmp     .print
.three:
    cmp     eax, 3
    jne     .four
    lea     rdi, [state_waiting]
    mov     esi, state_waiting_len
    jmp     .print
.four:
    lea     rdi, [state_zombie]
    mov     esi, state_zombie_len
.print:
    call    output
    lea     rdi, [newline]
    mov     esi, 1
    call    output
    ret

; --- blame --------------------------------------------------------------------
; `<path>: <reason>` from the error in r15, on one line. The caller has already
; printed the command's name. A number would be a message for whoever wrote the
; kernel; a word is a message for whoever typed the command.
blame:
    lea     rdi, [path]
    call    name_length
    mov     rsi, rax
    lea     rdi, [path]
    call    output
    lea     rdi, [colon_reason]
    mov     esi, colon_reason_len
    call    output
    cmp     r15, -2                     ; -ENOENT
    jne     .not_missing
    lea     rdi, [reason_missing]
    mov     esi, reason_missing_len
    jmp     .print
.not_missing:
    cmp     r15, -9                     ; -ENOTDIR
    jne     .not_notdir
    lea     rdi, [reason_notdir]
    mov     esi, reason_notdir_len
    jmp     .print
.not_notdir:
    cmp     r15, -10                    ; -EISDIR
    jne     .not_isdir
    lea     rdi, [reason_isdir]
    mov     esi, reason_isdir_len
    jmp     .print
.not_isdir:
    cmp     r15, -6                     ; -EACCES
    jne     .other
    lea     rdi, [reason_denied]
    mov     esi, reason_denied_len
    jmp     .print
.other:
    lea     rdi, [reason_other]
    mov     esi, reason_other_len
.print:
    call    output
    lea     rdi, [newline]
    mov     esi, 1
    call    output
    ret

; --- names and numbers ---------------------------------------------------------
; name_length(rdi): how many bytes before the NUL.
name_length:
    xor     eax, eax
.loop:
    cmp     byte [rdi + rax], 0
    je      .done
    inc     rax
    jmp     .loop
.done:
    ret

; print_dec(rdi = value): the value in decimal, no padding, no newline.
print_dec:
    mov     rax, rdi
    lea     rsi, [digits + 24]          ; one past the last possible digit
    mov     r10, rsi
    mov     rcx, 10
.digit:
    xor     edx, edx
    div     rcx                         ; rax = quotient, rdx = remainder
    add     dl, '0'
    dec     rsi
    mov     [rsi], dl
    test    rax, rax
    jnz     .digit
    mov     rdi, rsi                    ; the first digit
    mov     rsi, r10
    sub     rsi, rdi                    ; its length
    call    output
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
ps_header:   db "PID  PPID STATE", 10
ps_header_len equ $ - ps_header
gap:         db "    "
gap_len      equ $ - gap
state_ready: db "ready"
state_ready_len equ $ - state_ready
state_running: db "running"
state_running_len equ $ - state_running
state_waiting: db "waiting"
state_waiting_len equ $ - state_waiting
state_zombie: db "zombie"
state_zombie_len equ $ - state_zombie
ps_failed:   db "ps: cannot read the process table", 10
ps_failed_len equ $ - ps_failed
ls_prefix:   db "ls: "
ls_prefix_len equ $ - ls_prefix
cat_prefix:  db "cat: "
cat_prefix_len equ $ - cat_prefix
colon_reason: db ": "
colon_reason_len equ $ - colon_reason
reason_missing: db "no such file"
reason_missing_len equ $ - reason_missing
reason_notdir: db "not a directory"
reason_notdir_len equ $ - reason_notdir
reason_isdir: db "is a directory"
reason_isdir_len equ $ - reason_isdir
reason_denied: db "permission denied"
reason_denied_len equ $ - reason_denied
reason_other: db "cannot be opened"
reason_other_len equ $ - reason_other
ls_needs_name: db "ls: needs a name", 10
ls_needs_name_len equ $ - ls_needs_name
ls_name_long: db "ls: the name is longer than the namespace allows", 10
ls_name_long_len equ $ - ls_name_long
cat_needs_name: db "cat: needs a name", 10
cat_needs_name_len equ $ - cat_needs_name
cat_name_long: db "cat: the name is longer than the namespace allows", 10
cat_name_long_len equ $ - cat_name_long
cat_named:   db "cat: no file named", 10
cat_named_len equ $ - cat_named
prompt_text: db "ofs> "
prompt_text_len equ $ - prompt_text
newline:     db 10
erase:       db 8, " ", 8
no_such:     db ": no such command"
no_such_len  equ $ - no_such
help_text:   db "echo <text>  print the rest of the line", 10
             db "ls [path]    list a directory", 10
             db "cat <path>   print a file", 10
             db "ps           list the processes", 10
             db "help         this list", 10
             db "exit         end the shell", 10
help_text_len equ $ - help_text

section .data
length:    dq 0

section .bss
character: resb 1
line:      resb LINE_MAX + 1
; A name, NUL-terminated for `file_open`, and one directory record or file chunk
; at a time.
path:      resb PATH_MAX + 1
dirent:    resb DIRENT
chunk:     resb CHUNK
; The process table's records: sixteen processes, sixteen bytes each
; (`specs/shell.md` S10).
PROCESS_BYTES equ 16 * 16
processes: resb PROCESS_BYTES
digits:    resb 32
