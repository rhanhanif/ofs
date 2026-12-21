; user/smp.asm — four writers into one pipe, plus a fifth context that keeps the
; machine oversubscribed so timer preemption is exercised on more than one CPU.
;
; This is the one test the kernel lock has to pass, and it is written so that a
; missing lock produces a *number* rather than a hang (`specs/smp.md` §5).
;
; Four contexts of this process each write twelve sixteen-byte blocks of one value
; into the same pipe. The pipe's ring is shared kernel state whose head, tail and
; count are read, changed and written back, so two CPUs inside `pipe_write` at the
; same time lose or duplicate bytes unless the kernel serialises them. After all
; four writers have finished, this context reads the pipe back and counts. With the
; lock every count is exactly the number of bytes that writer wrote.
;
; A fifth context spins until the four writers count themselves done. With five
; contexts on four CPUs one context is always ready while another runs, so the
; timer has to preempt a running context on a CPU without disturbing the context
; on any other CPU (`specs/smp.md` M15, M16).
;
; Each writer builds its block on its own stack. A buffer in the data segment would
; be shared by all four contexts in this address space, so two writers would fill
; the same sixteen bytes with different values and the test would corrupt itself
; before the kernel was ever asked a question.
;
; Layout comes from user/linker.ld: code at 0x400000, data at 0x600000.

BITS 64
default rel

%define SYS_PROC_EXIT      0x0001
%define SYS_FILE_READ      0x0102
%define SYS_FILE_WRITE     0x0103
%define SYS_THREAD_CREATE  0x0020
%define SYS_THREAD_EXIT    0x0021
%define SYS_THREAD_YIELD   0x0022
%define SYS_PIPE           0x0204
%define SYS_LOG_WRITE      0x0900

; One value per writer, and the same value in every byte that writer sends.
%define VALUE_LEADER    0x11
%define VALUE_ONE       0x22
%define VALUE_TWO       0x33
%define VALUE_THREE     0x44
%define BYTES_PER_ROUND 16
%define ROUNDS          12
%define BYTES_PER_WRITER (BYTES_PER_ROUND * ROUNDS)
%define WRITERS         4
%define TOTAL           (WRITERS * BYTES_PER_WRITER)

; One status per check, so a failure names itself in the log.
%define STATUS_PIPE     0xC1
%define STATUS_CREATE   0xC2
%define STATUS_WRITE    0xC3
%define STATUS_READ     0xC4
%define STATUS_COUNT    0xC5
%define STATUS_STUCK    0xC6

section .text
global _start

_start:
    ; --- one pipe, two descriptors shared by every context --------------------
    mov     rax, SYS_PIPE
    lea     rdi, [pair]
    syscall
    test    rax, rax
    jnz     fail_pipe

    ; --- three more writers ---------------------------------------------------
    lea     rax, [writer]
    mov     [request], rax
    mov     qword [request + 8], 0x009FE000     ; inside the stack window, aligned
    mov     qword [request + 16], VALUE_ONE     ; the value this writer repeats
    mov     qword [request + 24], 0
    mov     rax, SYS_THREAD_CREATE
    lea     rdi, [request]
    syscall
    test    rax, rax
    jle     fail_create

    mov     qword [request + 8], 0x009FD000
    mov     qword [request + 16], VALUE_TWO
    mov     rax, SYS_THREAD_CREATE
    lea     rdi, [request]
    syscall
    test    rax, rax
    jle     fail_create

    mov     qword [request + 8], 0x009FC000
    mov     qword [request + 16], VALUE_THREE
    mov     rax, SYS_THREAD_CREATE
    lea     rdi, [request]
    syscall
    test    rax, rax
    jle     fail_create

    ; --- a fifth context keeps a ready context in the table -------------------
    lea     rax, [spinner]
    mov     [request], rax
    mov     qword [request + 8], 0x009FB000
    mov     qword [request + 16], 0
    mov     rax, SYS_THREAD_CREATE
    lea     rdi, [request]
    syscall
    test    rax, rax
    jle     fail_create

    ; --- this context is the fourth writer ------------------------------------
    mov     edi, VALUE_LEADER
    call    write_rounds

    ; A lock-free increment: the value it produces is the number of writers that
    ; have finished, and it is the only thing this context waits on, so it never
    ; holds a writer up.
    lock inc qword [finished]

    ; --- read the pipe back while the other writers are still writing ---------
    ; Reading at the same time as they write is what puts two CPUs in the pipe's
    ; ring at once: the reader's `take` and a writer's `put` both change the ring's
    ; head, tail and count. Without the kernel lock the counts below come out
    ; short or long instead of exactly 768.
    xor     r12, r12                            ; bytes read so far
read_loop:
    cmp     r12, TOTAL
    jae     read_done
    mov     rax, SYS_FILE_READ
    mov     rdi, [pair]                         ; read end
    lea     rsi, [received]
    add     rsi, r12
    mov     edx, TOTAL
    sub     rdx, r12
    syscall
    test    rax, rax
    jle     fail_read                           ; a zero is the end of the file: bytes were lost
    add     r12, rax
    jmp     read_loop
read_done:

    ; --- wait until every writer has sent everything --------------------------
wait_writers:
    cmp     qword [finished], WRITERS
    jb      wait_writers

    ; The spinner leaves after it sees the same count; wait for it to say so and
    ; then yield, so its own `thread_exit` is not raced by this process exiting.
wait_spinner:
    cmp     qword [spinner_done], 1
    jb      wait_spinner
    mov     r12d, 16
yield_once:
    mov     rax, SYS_THREAD_YIELD
    syscall
    dec     r12d
    jnz     yield_once

    ; Count each value, one pass over the ring's worth of bytes.
    xor     r12, r12                            ; offset
    xor     r13, r13                            ; leader count
    xor     r14, r14                            ; value one count
    xor     r15, r15                            ; value two count
    xor     rbx, rbx                            ; value three count
count_loop:
    movzx   eax, byte [received + r12]
    cmp     al, VALUE_LEADER
    je      is_leader
    cmp     al, VALUE_ONE
    je      is_one
    cmp     al, VALUE_TWO
    je      is_two
    cmp     al, VALUE_THREE
    je      is_three
    jmp     fail_count                          ; a byte nobody wrote
is_leader:
    inc     r13
    jmp     next_byte
is_one:
    inc     r14
    jmp     next_byte
is_two:
    inc     r15
    jmp     next_byte
is_three:
    inc     rbx
next_byte:
    inc     r12
    cmp     r12, TOTAL
    jb      count_loop

    ; Every writer's value must appear exactly as often as that writer sent it.
    ; A missing lock shows up as one count short and another long, or as a byte
    ; that was overwritten while it was being written.
    cmp     r13, BYTES_PER_WRITER
    jne     fail_count
    cmp     r14, BYTES_PER_WRITER
    jne     fail_count
    cmp     r15, BYTES_PER_WRITER
    jne     fail_count
    cmp     rbx, BYTES_PER_WRITER
    jne     fail_count

    ; Report the four counts and the total in hex, on one line. One line and not a
    ; character at a time: every log write is its own kernel log entry, and a
    ; number split across thirty lines is a number the log cannot check.
    ;
    ; r13, r14, r15 and rbx still hold the four counts; the line builder uses
    ; rax and rcx, so the counts are moved into the data area first.
    mov     [counts + 0], r13d
    mov     [counts + 4], r14d
    mov     [counts + 8], r15d
    mov     [counts + 12], ebx

    call    line_begin
    lea     rsi, [message_counts]               ; "smp: counts 0x11 0x22 0x33 0x44 total 0x"
    call    line_string
    mov     edi, [counts + 0]
    call    line_hex_word
    mov     edi, ' '
    call    line_char
    mov     edi, [counts + 4]
    call    line_hex_word
    mov     edi, ' '
    call    line_char
    mov     edi, [counts + 8]
    call    line_hex_word
    mov     edi, ' '
    call    line_char
    mov     edi, [counts + 12]
    call    line_hex_word
    mov     edi, ' '
    call    line_char
    mov     edi, TOTAL
    call    line_hex_word
    mov     edi, 10
    call    line_char
    call    line_send

    call    line_begin
    lea     rsi, [message_ok]
    call    line_string
    mov     edi, 10
    call    line_char
    call    line_send

    xor     edi, edi
    mov     rax, SYS_PROC_EXIT
    syscall

; --- a thread body: its rounds, then count yourself finished ------------------
writer:
    push    rdi                                 ; the value, from the request
    call    write_rounds
    lock inc qword [finished]
    xor     edi, edi
    mov     rax, SYS_THREAD_EXIT
    syscall

; --- a fifth context: spin until four writers say they are done, then leave --
spinner:
    cmp     qword [finished], WRITERS
    jb      spinner
    lock inc qword [spinner_done]
    xor     edi, edi
    mov     rax, SYS_THREAD_EXIT
    syscall

; --- writes ROUNDS blocks of the byte in %dil ---------------------------------
write_rounds:
    push    rbx
    push    r12
    push    r13
    mov     r12d, edi                           ; keep the value in a callee-saved reg
    mov     r13d, ROUNDS
round_loop:
    sub     rsp, BYTES_PER_ROUND                ; this context's own stack
    mov     rcx, BYTES_PER_ROUND
    mov     rbx, rsp
fill_block:
    mov     [rbx], r12b
    inc     rbx
    dec     rcx
    jnz     fill_block

    ; One write per round. On the kernel side this is one call into `pipe_write`,
    ; whose read-modify-write of the ring is what the lock protects.
    mov     rax, SYS_FILE_WRITE
    mov     rdi, [pair + 8]                     ; write end
    mov     rsi, rsp
    mov     edx, BYTES_PER_ROUND
    syscall
    add     rsp, BYTES_PER_ROUND
    cmp     rax, BYTES_PER_ROUND
    jne     short_write

    dec     r13d
    jnz     round_loop

    pop     r13
    pop     r12
    pop     rbx
    ret
short_write:
    mov     edi, STATUS_WRITE
    jmp     die

; --- say, and the small printers ----------------------------------------------
; Writes a fixed block: %rsi is the bytes, %rdx how many.
say:
    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    syscall
    ret

; --- a line built in `line`, sent with one log write ---------------------------
; `line_len` is the cursor, so a helper may use any register it likes.
line_begin:
    mov     qword [line_len], 0
    ret

line_char:
    push    rdi
    mov     rcx, [line_len]
    pop     rax
    lea     rsi, [line]
    mov     [rsi + rcx], al
    inc     rcx
    mov     [line_len], rcx
    ret

line_string:
    ; %rsi is a NUL-terminated string. The cursor is in %rcx.
    push    rsi
    cld
    mov     rcx, [line_len]
line_string_loop:
    lodsb
    test    al, al
    jz      line_string_done
    mov     [line + rcx], al
    inc     rcx
    jmp     line_string_loop
line_string_done:
    mov     [line_len], rcx
    pop     rsi
    ret

; Appends the four hex digits of the word in %edi.
line_hex_word:
    push    rdi
    shr     edi, 8
    call    line_hex_byte
    pop     rdi
    call    line_hex_byte
    ret

; Appends the two hex digits of the byte in %dil.
line_hex_byte:
    push    rdi
    shr     edi, 4
    call    line_hex_digit
    pop     rdi
    call    line_hex_digit
    ret

line_hex_digit:
    mov     eax, edi
    and     eax, 0xF
    cmp     eax, 10
    jb      line_hex_num
    add     eax, 'a' - 10
    jmp     line_hex_store
line_hex_num:
    add     eax, '0'
line_hex_store:
    mov     edi, eax
    jmp     line_char

; Sends the built line, as one log write.
line_send:
    lea     rsi, [line]
    mov     rdx, [line_len]
    jmp     say

; --- failures ----------------------------------------------------------------
fail_pipe:
    mov     edi, STATUS_PIPE
    jmp     die
fail_create:
    mov     edi, STATUS_CREATE
    jmp     die
fail_read:
    mov     edi, STATUS_READ
    jmp     die
fail_count:
    mov     edi, STATUS_COUNT
    jmp     die
die:
    mov     rsi, message_fail
    mov     rdx, message_fail_len
    call    say
    ; The status is the exit value, so the kernel's own log line carries it too.
    mov     eax, edi
    mov     rax, SYS_PROC_EXIT
    syscall

; --- data --------------------------------------------------------------------
section .data

message_counts:
    db "smp: counts 0x11 0x22 0x33 0x44 total 0x", 0
message_ok:
    db "smp: every writer's byte arrived exactly as often as it was sent", 0
message_fail:
    db "smp: a writer's bytes did not all arrive", 0
message_fail_len equ $ - message_fail

section .bss

align 8
pair:
    resq 2
request:
    resq 4
finished:
    resq 1
spinner_done:
    resq 1
received:
    resb TOTAL
counts:
    resd 4
line_len:
    resq 1
line:
    resb 128
