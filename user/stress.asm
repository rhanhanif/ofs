; user/stress.asm — the same calls, over and over, and an account of what they left.
;
; Every call in this loop was proved by an earlier slice; what is new here is the
; repetition. A process that leaks one frame per fork leaks a frame the first time
; too, and no test that runs the fork once will see it. So this program runs the
; whole lifecycle -- pipe, fork, write, read, exit, wait, thread, join, and every
; fourth time an `exec` -- until the clock says the target has passed, and then
; prints how many times it managed it.
;
; The accounting is not done here. This program can only report its own count; the
; kernel holds the frame allocator, the heap, the process table and the keystroke
; script, and only the kernel can say whether they ended where they started
; (`specs/resilience.md` §3.4, R11, R12). That is why the last line is a count and
; not a verdict.
;
; Layout comes from user/linker.ld: code at 0x400000, data at 0x600000.

BITS 64
default rel

%define SYS_PROC_EXIT      0x0001
%define SYS_PROC_FORK      0x0002
%define SYS_PROC_EXEC      0x0003
%define SYS_PROC_WAIT      0x0004
%define SYS_THREAD_CREATE  0x0020
%define SYS_THREAD_EXIT    0x0021
%define SYS_THREAD_YIELD   0x0022
%define SYS_FILE_CLOSE     0x0101
%define SYS_FILE_READ      0x0102
%define SYS_FILE_WRITE     0x0103
%define SYS_PIPE           0x0204
%define SYS_CLOCK_GET      0x0303
%define SYS_LOG_WRITE      0x0900

; The target, in 100 Hz ticks, from `nasm -d STRESS_TICKS=...` (`kernel/build.rs`).
; The default is a boot test's second, not an hour: a build that says nothing runs
; the loop long enough to exercise every path, and the long runs are the ones that
; ask for them (`specs/resilience.md` R13).
%ifndef STRESS_TICKS
%define STRESS_TICKS 100
%endif
%define TARGET_MS (STRESS_TICKS * 10)

; One page-typed buffer per side, so the pipe carries something with a shape rather
; than a repeat of one byte: a comparison that cannot tell 64 bytes from 63 needs a
; length bug it would miss.
%define PATTERN_LEN 64

%define PARENT_MARK_BEFORE 0x11112222
%define PARENT_MARK_AFTER  0x33334444
%define CHILD_MARK         0x55556666
%define THREAD_MARK        0x77778888

; The thread's stack: inside the window the kernel documents, 16-aligned. A thread
; per iteration reuses it because the previous one has ended by the time the next
; one starts (`specs/threads.md` T5).
%define THREAD_STACK_TOP 0x009FF000

; One status per way to fail, so a non-zero exit names the call that broke and the
; kernel's own outcome line carries it into the log.
%define STATUS_CLOCK   0xD1
%define STATUS_PIPE    0xD2
%define STATUS_FORK    0xD3
%define STATUS_WAIT    0xD4
%define STATUS_CHILD   0xD5
%define STATUS_THREAD  0xD6
%define STATUS_COW     0xD7
%define STATUS_LOG     0xD8

%define CHILD_WRITE    0xE1
%define CHILD_READ     0xE2
%define CHILD_COMPARE  0xE3
%define CHILD_EXEC     0xE4
%define CHILD_COW      0xE5

section .text
global _start
_start:
    call    now_ms
    mov     [start_ms], rax
    mov     qword [iterations], 0

; --- the loop ----------------------------------------------------------------
;
; The condition is the clock, not a count: how many iterations fit in a second is a
; property of the machine, and a test that ran a fixed number would run for an hour
; on one machine and a minute on another (`specs/resilience.md` §3.4).
.loop:
    call    now_ms
    sub     rax, [start_ms]
    cmp     rax, TARGET_MS
    jae     .finished

    inc     qword [iterations]
    call    one_iteration
    jmp     .loop

.finished:
    call    report

; --- one iteration -----------------------------------------------------------
;
; The order is the lifecycle's: make the pipe, fork, let the child use it and end,
; wait for it, then the thread. A thread is not created across the fork because a
; thread of the parent would not exist in the child, and this program has nothing
; to prove about that -- `thread.asm` already did.
one_iteration:
; A page this program owns and writes before the fork, so the child's copy is a
; copy-on-write page and not a read-only share (`specs/cow.md`).
    mov     dword [side_page], PARENT_MARK_BEFORE

    mov     rax, SYS_PIPE
    lea     rdi, [pair]
    syscall
    test    rax, rax
    jnz     .fail_pipe

; Every fourth iteration the child execs instead of using the pipe, so the address
; space is torn down by `exec` as often as by `exit` (`specs/resilience.md` §3.4).
    mov     rax, [iterations]
    and     eax, 3
    mov     [child_kind], eax           ; 0 -> the child execs

    mov     rax, SYS_PROC_FORK
    syscall
    test    rax, rax
    js      .fail_fork
    jz      child_path

; --- the parent --------------------------------------------------------------
    mov     [child_pid], rax

; Its own copies of the ends, given back at once: the child has its own, and a
; handle left open here is a handle the loop would leak once per iteration.
    mov     rax, SYS_FILE_CLOSE
    mov     rdi, [pair]
    syscall
    mov     rax, SYS_FILE_CLOSE
    mov     rdi, [pair + 8]
    syscall

; The other side of the copy-on-write page: this write happens while the child is
; still running (or about to), and the child must not see it.
    mov     dword [side_page], PARENT_MARK_AFTER

    mov     rax, SYS_PROC_WAIT
    mov     rdi, [child_pid]
    lea     rsi, [wait_status]
    xor     edx, edx
    syscall
    cmp     rax, [child_pid]
    jne     .fail_wait
    cmp     dword [wait_status], 0
    jne     .fail_child

    cmp     dword [side_page], PARENT_MARK_AFTER
    jne     .fail_cow

; --- the thread --------------------------------------------------------------
    mov     dword [thread_magic], 0
    mov     dword [thread_done], 0

    lea     rax, [thread_body]
    mov     [request], rax
    mov     qword [request + 8], THREAD_STACK_TOP
    mov     qword [request + 16], 0
    mov     qword [request + 24], 0

    mov     rax, SYS_THREAD_CREATE
    lea     rdi, [request]
    syscall
    test    rax, rax
    jle     .fail_thread

; Yield until it has finished: this thread never blocks, so every yield switches,
; and the flag is the only thing that ends the wait.
.wait_thread:
    cmp     dword [thread_done], 1
    je      .thread_done
    mov     rax, SYS_THREAD_YIELD
    syscall
    jmp     .wait_thread
.thread_done:
    cmp     dword [thread_magic], THREAD_MARK
    jne     .fail_thread

    ret

.fail_pipe:
    mov     edi, STATUS_PIPE
    jmp     main_die
.fail_fork:
    mov     edi, STATUS_FORK
    jmp     main_die
.fail_wait:
    mov     edi, STATUS_WAIT
    jmp     main_die
.fail_child:
; The child's own status is the diagnosis, so it is this process's status too: the
; kernel prints the number it collected.
    mov     edi, [wait_status]
    jmp     main_die
.fail_thread:
    mov     edi, STATUS_THREAD
    jmp     main_die
.fail_cow:
    mov     edi, STATUS_COW
    jmp     main_die

; --- the child ---------------------------------------------------------------
child_path:
    cmp     dword [child_kind], 0
    jne     .child_pipe

; `exec` replaces this image: the pipe, the handles and the page are all given back
; by the address-space teardown, which is the path this quarter exists to run. The
; name is in the kernel's namespace, so this is a real lookup (`specs/exec.md`).
    mov     rax, SYS_PROC_EXEC
    lea     rdi, [stresschild]
    xor     esi, esi
    xor     edx, edx
    syscall

; An `exec` that returns did not happen.
    mov     edi, CHILD_EXEC
    jmp     child_die

.child_pipe:
; A pattern that depends on the iteration, so the bytes this child reads back are
; the bytes it wrote and not a leftover from the last time through.
    mov     rsi, [iterations]
    lea     rdi, [pattern]
    mov     ecx, PATTERN_LEN
    xor     edx, edx
.make:
    mov     al, dl
    imul    eax, eax, 7
    add     al, sil
    mov     [rdi], al
    inc     rdi
    inc     edx
    dec     ecx
    jnz     .make

    mov     rax, SYS_FILE_WRITE
    mov     rdi, [pair + 8]
    lea     rsi, [pattern]
    mov     edx, PATTERN_LEN
    syscall
    cmp     rax, PATTERN_LEN
    jne     .bad_write

    mov     rax, SYS_FILE_READ
    mov     rdi, [pair]
    lea     rsi, [echo]
    mov     edx, PATTERN_LEN
    syscall
    cmp     rax, PATTERN_LEN
    jne     .bad_read

    lea     rsi, [pattern]
    lea     rdi, [echo]
    mov     ecx, PATTERN_LEN
.compare:
    mov     al, [rsi]
    cmp     al, [rdi]
    jne     .bad_compare
    inc     rsi
    inc     rdi
    dec     ecx
    jnz     .compare

; The child's own write to the shared page, which the parent must not see.
    cmp     dword [side_page], PARENT_MARK_BEFORE
    jne     .bad_cow
    mov     dword [side_page], CHILD_MARK

    xor     edi, edi
    jmp     child_die

.bad_write:
    mov     edi, CHILD_WRITE
    jmp     child_die
.bad_read:
    mov     edi, CHILD_READ
    jmp     child_die
.bad_compare:
    mov     edi, CHILD_COMPARE
    jmp     child_die
.bad_cow:
    mov     edi, CHILD_COW

child_die:
    mov     rax, SYS_PROC_EXIT
    syscall
    hlt                                 ; never reached

; --- the thread --------------------------------------------------------------
thread_body:
    mov     dword [thread_magic], THREAD_MARK
; The flag is written last, so a main thread that sees it has seen the magic.
    mov     dword [thread_done], 1
    xor     edi, edi
    mov     rax, SYS_THREAD_EXIT
    syscall
    hlt

; --- now_ms: milliseconds since boot in %rax ---------------------------------
;
; The kernel's only clock is the timer tick, and `clock_get` reports it as a
; timespec whose nanosecond field carries the tick's grain. Multiplying the
; seconds and dividing the nanoseconds are exact, so the loop's deadline is the
; same number the kernel would compute (`specs/syscall-ofs.md` §4).
now_ms:
    sub     rsp, 24
    mov     rax, SYS_CLOCK_GET
    xor     edi, edi
    mov     rsi, rsp
    syscall
    test    rax, rax
    jnz     .bad

    mov     rax, [rsp]
    mov     rcx, 1000
    mul     rcx                         ; rdx:rax = seconds * 1000
    mov     r8, rax
    mov     rax, [rsp + 8]
    xor     edx, edx
    mov     rcx, 1000000
    div     rcx                         ; rax = nanoseconds / 10^6
    add     rax, r8
    add     rsp, 24
    ret
.bad:
    add     rsp, 24
    mov     edi, STATUS_CLOCK
    jmp     main_die

; --- report: "stress: N iterations, no failure" ------------------------------
;
; The count is built into a buffer and written with one call, because a log line
; assembled out of four calls is four lines on a machine that can interleave them.
report:
    lea     rdi, [line]
    lea     rsi, [prefix]
    mov     ecx, prefix_len
.copy_prefix:
    mov     al, [rsi]
    mov     [rdi], al
    inc     rsi
    inc     rdi
    dec     ecx
    jnz     .copy_prefix

; The digits come out of a division in the wrong order, so they are built from the
; end of a scratch buffer and copied forwards -- the same shape as the shell's
; number printer.
    lea     rsi, [digits + 20]
    mov     rax, [iterations]
    mov     rbx, 10
.digits:
    xor     edx, edx
    div     rbx
    add     dl, '0'
    dec     rsi
    mov     [rsi], dl
    test    rax, rax
    jnz     .digits
    lea     rcx, [digits + 20]
    sub     rcx, rsi                     ; how many digits there were
.copy_digits:
    test    rcx, rcx
    jz      .digits_copied
    mov     al, [rsi]
    mov     [rdi], al
    inc     rsi
    inc     rdi
    dec     rcx
    jmp     .copy_digits
.digits_copied:

    lea     rsi, [suffix]
    mov     ecx, suffix_len
.copy_suffix:
    mov     al, [rsi]
    mov     [rdi], al
    inc     rsi
    inc     rdi
    dec     ecx
    jnz     .copy_suffix

; The length is kept in %r13 across the call: the syscall's return goes in %rax,
; and a length in %rdx would be a length the kernel was free to reuse.
    lea     r13, [line]
    mov     rdx, rdi
    sub     rdx, r13                     ; the line's length
    mov     r12, rdx
    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [line]
    syscall
    cmp     rax, r12
    jne     .bad_log

    xor     edi, edi
    mov     rax, SYS_PROC_EXIT
    syscall
    hlt
.bad_log:
    mov     edi, STATUS_LOG
    jmp     main_die

main_die:
    mov     rax, SYS_PROC_EXIT
    syscall
    hlt                                 ; never reached

section .rodata
stresschild:
    db "stresschild", 0
prefix:
    db "stress: "
prefix_len equ $ - prefix
suffix:
    db " iterations, no failure", 0x0A
suffix_len equ $ - suffix

section .bss
start_ms:    resq 1
iterations:  resq 1
pair:        resq 2
child_kind:  resd 1
child_pid:   resq 1
wait_status: resd 1
side_page:   resd 1
request:     resq 4
thread_magic: resd 1
thread_done: resd 1
pattern:     resb PATTERN_LEN
echo:        resb PATTERN_LEN
line:        resb 64
digits:      resb 24
