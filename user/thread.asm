; user/thread.asm — one process, four contexts, and the memory between them.
;
; A thread cannot be tested by the kernel alone: everything that matters is what
; two contexts in the same address space can see. So the checks here are all
; disagreements — the main thread writes a value the worker must find, the worker
; writes one the main thread must find, the two of them read one file through one
; handle and have to see consecutive bytes.
;
; Every marker this program prints is also proof of something the process cannot
; lie about: the log line's prefix is the *process's* pid, which the kernel prints
; for a thread that asked for it (specs/threads.md T3).
;
; Layout comes from user/linker.ld: code at 0x400000, data at 0x600000.

BITS 64
default rel

%define SYS_PROC_EXIT      0x0001
%define SYS_PROC_FORK      0x0002
%define SYS_PROC_EXEC      0x0003
%define SYS_PROC_WAIT      0x0004
%define SYS_PROC_GETPID    0x0005
%define SYS_PROC_LIST      0x0007
%define SYS_FILE_OPEN      0x0100
%define SYS_FILE_READ      0x0102
%define SYS_FILE_SEEK      0x0104
%define SYS_THREAD_CREATE  0x0020
%define SYS_THREAD_EXIT    0x0021
%define SYS_THREAD_YIELD   0x0022
%define SYS_THREAD_SETAFF  0x0023
%define SYS_LOG_WRITE      0x0900

%define O_RDONLY 0
%define EINVAL   -11
%define EFAULT    -7
%define ESRCH    -20

; What the main thread writes and the worker must find, and the other way round.
%define SHARED_MAGIC 0x5EED1234
%define WORKER_MAGIC 0x0BADF00D
; The argument the kernel must hand the worker in %rdi.
%define ARGUMENT_MAGIC 0x600D5EED

; One status per check, so a failure names itself in the log.
%define STATUS_OPEN        0xA1
%define STATUS_PROBE       0xA2
%define STATUS_SEEK        0xA3
%define STATUS_CREATE      0xA4
%define STATUS_ARGUMENT    0xA5
%define STATUS_HANDLE      0xA6
%define STATUS_WORKER      0xA7
%define STATUS_LIST        0xA8
%define STATUS_AFFINITY    0xA9
%define STATUS_SPINNER     0xAA
%define STATUS_ALIVE       0xAB
%define STATUS_SURVIVED    0xAC
%define STATUS_PID         0xAD
%define STATUS_YIELD       0xAE
%define STATUS_FORK        0xAF
%define STATUS_EXEC        0xB0
%define STATUS_WATCH       0xB1
%define STATUS_WAIT        0xB2
%define STATUS_CHILD       0xB3
%define STATUS_REQUEST_FLAGS  0xB4
%define STATUS_REQUEST_ENTRY  0xB5
%define STATUS_REQUEST_ALIGN  0xB6
%define STATUS_REQUEST_RANGE  0xB7
%define STATUS_REQUEST_POINTER 0xB8

section .text
global _start
_start:
; --- the file and the two bytes that make a shared position visible -----------
;
; One handle, read by two threads: the worker takes the first byte and this thread
; must then see the second one. A per-thread position would give both of them the
; first byte, which is exactly what a copy of the table would look like.
    mov     rax, SYS_PROC_GETPID
    syscall
    mov     [main_pid], rax

    mov     rax, SYS_FILE_OPEN
    lea     rdi, [motd]
    mov     esi, O_RDONLY
    xor     edx, edx
    syscall
    test    rax, rax
    jle     .fail_open
    mov     [handle], rax
    mov     rbx, rax

    mov     rax, SYS_FILE_READ
    mov     rdi, rbx
    lea     rsi, [probe]
    mov     edx, 2
    syscall
    cmp     rax, 2
    jne     .fail_probe
    movzx   eax, byte [probe]
    mov     [byte0], eax
    movzx   eax, byte [probe + 1]
    mov     [byte1], eax

; Back to the start, so the worker reads byte 0 and this thread reads byte 1.
    mov     rax, SYS_FILE_SEEK
    mov     rdi, rbx
    xor     esi, esi
    xor     edx, edx
    syscall
    test    rax, rax
    jne     .fail_seek

; --- the memory the worker has to find ---------------------------------------
    mov     dword [shared_memory], SHARED_MAGIC
    mov     qword [argument], ARGUMENT_MAGIC

; --- the requests that must create nothing ------------------------------------
;
; T5: a create that cannot be honoured is refused before anything is allocated, so
; a refusal costs a slot nothing. The check of that claim is the kernel's own
; count at the end of the test: it must print five threads created, and a refusal
; that had made one would print six.
;
; Every case leaves the same buffer behind and changes one field, so the failure
; names the field that was not checked.
    lea     rax, [worker]
    mov     [request], rax
    mov     qword [request + 8], 0x009FF000
    lea     rax, [argument]
    mov     [request + 16], rax
    mov     qword [request + 24], 0

    mov     rax, SYS_THREAD_CREATE      ; flags that are not zero
    lea     rdi, [request]
    mov     qword [request + 24], 1
    syscall
    cmp     rax, EINVAL
    jne     .fail_flags

    mov     qword [request + 24], 0
    mov     qword [request], 0x00300000 ; below the code window
    mov     rax, SYS_THREAD_CREATE
    lea     rdi, [request]
    syscall
    cmp     rax, EINVAL
    jne     .fail_entry

    lea     rax, [worker]
    mov     [request], rax
    mov     qword [request + 8], 0x009FF007 ; in the window, not 16-aligned
    mov     rax, SYS_THREAD_CREATE
    lea     rdi, [request]
    syscall
    cmp     rax, EINVAL
    jne     .fail_align

    mov     qword [request + 8], 0x00B00000 ; past the top of the stack window
    mov     rax, SYS_THREAD_CREATE
    lea     rdi, [request]
    syscall
    cmp     rax, EINVAL
    jne     .fail_range

    mov     rax, SYS_THREAD_CREATE      ; a request this thread cannot read
    mov     edi, 0x10
    syscall
    cmp     rax, EFAULT
    jne     .fail_pointer

    mov     rsi, message_request
    mov     rdx, message_request_len
    call    say

; --- create the worker -------------------------------------------------------
    lea     rax, [worker]
    mov     [request], rax
    mov     qword [request + 8], 0x009FF000     ; inside the stack window, 16-aligned
    lea     rax, [argument]
    mov     [request + 16], rax
    mov     qword [request + 24], 0

    mov     rax, SYS_THREAD_CREATE
    lea     rdi, [request]
    syscall
    test    rax, rax
    jle     .fail_create

; Spin until it has said everything it has to say. This thread never blocks, so it
; is always ready when the worker yields, which is what makes every yield switch.
.wait_worker:
    cmp     dword [worker_done], 1
    jne     .wait_worker

    cmp     dword [worker_status], 0
    jne     .fail_worker

; T1's other half: the worker wrote this, and a call is not needed to see it.
    cmp     dword [worker_memory], WORKER_MAGIC
    jne     .fail_worker

; T2's other half: the worker read byte 0 through the handle, so this read is the
; next byte of the file, not the first one again.
    mov     rax, SYS_FILE_READ
    mov     rdi, [handle]
    lea     rsi, [probe]
    mov     edx, 1
    syscall
    cmp     rax, 1
    jne     .fail_handle
    movzx   eax, byte [probe]
    cmp     eax, [byte1]
    jne     .fail_handle

; The process is still here: a thread ended and its pid, its handle table and its
; address space did not (`T8`, `T9`).
    mov     rsi, message_alive
    mov     rdx, message_alive_len
    call    say

; --- a second thread, to ask what the kernel thinks of it --------------------
    lea     rax, [spinner]
    mov     [request], rax
    mov     qword [request + 8], 0x009FE000
    mov     qword [request + 16], 0
    mov     qword [request + 24], 0

    mov     rax, SYS_THREAD_CREATE
    lea     rdi, [request]
    syscall
    test    rax, rax
    jle     .fail_create
    mov     [spinner_tid], rax

.wait_spinner:
    cmp     dword [spinner_started], 1
    jne     .wait_spinner

; T16: two contexts are alive, and the process is one row of the table. A record
; per context would count this one twice.
    mov     rax, SYS_PROC_LIST
    lea     rdi, [table]
    mov     esi, 256
    syscall
    test    rax, rax
    jle     .fail_list

    mov     r13, rax                    ; bytes written
    lea     rbx, [table]
    xor     r12, r12                    ; records
    xor     r14, r14                    ; records that are this process
    mov     eax, [main_pid]
.walk:
    test    r13, r13
    jz      .walked
    inc     r12
    cmp     dword [rbx], eax
    jne     .next
    inc     r14
.next:
    add     rbx, 16
    sub     r13, 16
    jmp     .walk
.walked:
    test    r12, r12
    jz      .fail_list
    cmp     r14, 1                      ; once, not once per thread
    jne     .fail_list

    mov     rsi, message_ps
    mov     rdx, message_ps_len
    call    say

; T15: accepted for a thread of this process, refused for a mask that names no
; CPU and for an id that is not a thread here.
    mov     rax, SYS_THREAD_SETAFF
    mov     rdi, [spinner_tid]
    mov     esi, 1
    syscall
    test    rax, rax
    jnz     .fail_affinity

    mov     rax, SYS_THREAD_SETAFF
    mov     rdi, [spinner_tid]
    xor     esi, esi                    ; no CPU 0
    syscall
    cmp     rax, EINVAL
    jne     .fail_affinity

    mov     rax, SYS_THREAD_SETAFF
    mov     rdi, [spinner_tid]
    mov     esi, 2                      ; a mask without bit 0
    syscall
    cmp     rax, EINVAL
    jne     .fail_affinity

    mov     rax, SYS_THREAD_SETAFF
    mov     rdi, 0xDEAD                 ; not a thread of this process
    mov     esi, 1
    syscall
    cmp     rax, ESRCH
    jne     .fail_affinity

    mov     rsi, message_affinity
    mov     rdx, message_affinity_len
    call    say

; Let it end, then give it the CPU so it can.
    mov     dword [spinner_stop], 1
.wait_stopped:
    cmp     dword [spinner_stopped], 1
    jne     .wait_stopped

    mov     r12, 4
.breathe:
    mov     rax, SYS_THREAD_YIELD
    syscall
    dec     r12
    jnz     .breathe

    cmp     dword [spinner_status], 0
    jne     .fail_spinner

    mov     rsi, message_left
    mov     rdx, message_left_len
    call    say

; --- a thread that runs while its leader is blocked -------------------------
;
; T14 and T16 together: the leading thread blocks in `proc_wait`, and a thread of
; the same process runs and asks the kernel what it thinks the process is doing.
; The answer must be `running`, because a context of it is running -- the asking
; one -- even though the thread that owns the pid is waiting.
;
; The child exists to give this thread a wait to block in; it spins for long enough
; that the watcher is certainly scheduled before the wait returns.
    mov     rax, SYS_PROC_FORK
    syscall
    test    rax, rax
    js      .fail_fork
    jz      child
    mov     [child_pid], rax

    lea     rax, [watcher]
    mov     [request], rax
    mov     qword [request + 8], 0x009FC000
    mov     qword [request + 16], 0
    mov     qword [request + 24], 0

    mov     rax, SYS_THREAD_CREATE
    lea     rdi, [request]
    syscall
    test    rax, rax
    jle     .fail_create

    mov     rax, SYS_PROC_WAIT
    mov     rdi, [child_pid]
    lea     rsi, [wait_status]
    xor     edx, edx
    syscall
    cmp     rax, [child_pid]
    jne     .fail_wait
    cmp     dword [wait_status], 0
    jne     .fail_wait

    cmp     dword [watcher_done], 1
    jne     .fail_watch
    cmp     dword [watcher_status], 0
    jne     .fail_watch

; --- the last thread, which must not outlive this one ------------------------
;
; It spins for long enough to be scheduled, and prints if it ever gets to the end
; of its loop. The leader's exit has to release it before it runs again; if it
; does not, the boot test fails on the presence of that line rather than on a
; timeout, which is what "the process ended and took its threads with it" means
; (T9).
    lea     rax, [survivor]
    mov     [request], rax
    mov     qword [request + 8], 0x009FD000
    mov     qword [request + 16], 0
    mov     qword [request + 24], 0

    mov     rax, SYS_THREAD_CREATE
    lea     rdi, [request]
    syscall
    test    rax, rax
    jle     .fail_create

    xor     edi, edi
    mov     rax, SYS_PROC_EXIT
    syscall
    hlt                                 ; never reached

.fail_open:
    mov     edi, STATUS_OPEN
    jmp     main_die
.fail_probe:
    mov     edi, STATUS_PROBE
    jmp     main_die
.fail_seek:
    mov     edi, STATUS_SEEK
    jmp     main_die
.fail_create:
    mov     edi, STATUS_CREATE
    jmp     main_die
.fail_flags:
    mov     edi, STATUS_REQUEST_FLAGS
    jmp     main_die
.fail_entry:
    mov     edi, STATUS_REQUEST_ENTRY
    jmp     main_die
.fail_align:
    mov     edi, STATUS_REQUEST_ALIGN
    jmp     main_die
.fail_range:
    mov     edi, STATUS_REQUEST_RANGE
    jmp     main_die
.fail_pointer:
    mov     edi, STATUS_REQUEST_POINTER
    jmp     main_die
.fail_worker:
    mov     edi, STATUS_WORKER
    jmp     main_die
.fail_handle:
    mov     edi, STATUS_HANDLE
    jmp     main_die
.fail_list:
    mov     edi, STATUS_LIST
    jmp     main_die
.fail_affinity:
    mov     edi, STATUS_AFFINITY
    jmp     main_die
.fail_spinner:
    mov     edi, STATUS_SPINNER
    jmp     main_die
.fail_fork:
    mov     edi, STATUS_FORK
    jmp     main_die
.fail_wait:
    mov     edi, STATUS_WAIT
    jmp     main_die
.fail_watch:
    mov     edi, STATUS_WATCH
    jmp     main_die

; --- the child the watcher's parent waits for --------------------------------
;
; A copy of the whole process, which is what a fork from the leader gives: one
; context, one address space, one handle table. It only has to still be alive when
; the watcher looks, so it spins first.
child:
    mov     ecx, 0x8000000
.spin:
    dec     ecx
    jnz     .spin
    xor     edi, edi
    mov     rax, SYS_PROC_EXIT
    syscall
    hlt

; --- the worker --------------------------------------------------------------
;
; Entered with every general register zero except %rsp (its own stack) and %rdi
; (the argument), which is the one documented register file a new context has
; (`T6`).
worker:
    cmp     rdi, 0
    je      .bad_argument
    cmp     qword [rdi], ARGUMENT_MAGIC
    jne     .bad_argument

    mov     rsi, message_argument
    mov     rdx, message_argument_len
    call    say

; T1: the main thread's memory, with no call in between.
    cmp     dword [shared_memory], SHARED_MAGIC
    jne     .bad_memory
    mov     dword [worker_memory], WORKER_MAGIC

    mov     rsi, message_memory
    mov     rdx, message_memory_len
    call    say

; T2: the handle the main thread opened, under the number it opened it with.
    mov     rax, SYS_FILE_READ
    mov     rdi, [handle]
    lea     rsi, [worker_byte]
    mov     edx, 1
    syscall
    cmp     rax, 1
    jne     .bad_handle
    movzx   eax, byte [worker_byte]
    cmp     eax, [byte0]
    jne     .bad_handle

    mov     rsi, message_handle
    mov     rdx, message_handle_len
    call    say

; T3: a thread is not a process, so the pid is the one the main thread has.
    mov     rax, SYS_PROC_GETPID
    syscall
    cmp     rax, [main_pid]
    jne     .bad_pid

    mov     rsi, message_pid
    mov     rdx, message_pid_len
    call    say

; T11: a thread cannot fork or exec. Both would have to copy or replace the
; address space the other contexts are standing in, so both are refused before
; anything is allocated.
    mov     rax, SYS_PROC_FORK
    syscall
    cmp     rax, EINVAL
    jne     .bad_fork

    mov     rax, SYS_PROC_EXEC
    lea     rdi, [init_name]
    xor     esi, esi
    xor     edx, edx
    syscall
    cmp     rax, EINVAL
    jne     .bad_exec

    mov     rsi, message_refused
    mov     rdx, message_refused_len
    call    say

; T13: four yields, each of which returns zero, and each of which has somewhere to
; go because the main thread is spinning rather than blocked.
    mov     r12, 4
.yield:
    mov     rax, SYS_THREAD_YIELD
    syscall
    test    rax, rax
    jnz     .bad_yield
    dec     r12
    jnz     .yield

    mov     rsi, message_yield
    mov     rdx, message_yield_len
    call    say

    jmp     worker_finish

.bad_argument:
    mov     dword [worker_status], STATUS_ARGUMENT
    jmp     worker_finish
.bad_memory:
    mov     dword [worker_status], STATUS_WORKER
    jmp     worker_finish
.bad_handle:
    mov     dword [worker_status], STATUS_HANDLE
    jmp     worker_finish
.bad_pid:
    mov     dword [worker_status], STATUS_PID
    jmp     worker_finish
.bad_fork:
    mov     dword [worker_status], STATUS_FORK
    jmp     worker_finish
.bad_exec:
    mov     dword [worker_status], STATUS_EXEC
    jmp     worker_finish
.bad_yield:
    mov     dword [worker_status], STATUS_YIELD

worker_finish:
; The flag is the last thing written, so a main thread that sees it has seen every
; check before it.
    mov     dword [worker_done], 1
    xor     edi, edi
    mov     rax, SYS_THREAD_EXIT
    syscall
    hlt

; --- the thread that reports what the kernel says the process is doing ------
watcher:
    mov     rax, SYS_PROC_LIST
    lea     rdi, [table2]
    mov     esi, 256
    syscall
    test    rax, rax
    jle     .bad

    mov     r13, rax
    lea     rbx, [table2]
    mov     eax, [main_pid]
.walk:
    test    r13, r13
    jz      .bad
    cmp     dword [rbx], eax
    je      .found
    add     rbx, 16
    sub     r13, 16
    jmp     .walk
.found:
    cmp     dword [rbx + 8], 2          ; 2 = running
    jne     .bad
    mov     rsi, message_watch
    mov     rdx, message_watch_len
    call    say
    jmp     .die
.bad:
    mov     dword [watcher_status], STATUS_CHILD
.die:
    mov     dword [watcher_done], 1
    xor     edi, edi
    mov     rax, SYS_THREAD_EXIT
    syscall
    hlt

; --- the thread that asks to be scheduled elsewhere --------------------------
spinner:
    mov     dword [spinner_started], 1
.wait:
    cmp     dword [spinner_stop], 0
    je      .wait
    mov     dword [spinner_stopped], 1
    xor     edi, edi
    mov     rax, SYS_THREAD_EXIT
    syscall
    hlt

; --- the thread the leader's exit has to end --------------------------------
survivor:
    mov     ecx, 0x2000000
.spin:
    dec     ecx
    jnz     .spin

; Reaching this line means the leader ended and this context was still in the
; table, running in a process that no longer has a pid.
    mov     rsi, message_survived
    mov     rdx, message_survived_len
    call    say
    xor     edi, edi
    mov     rax, SYS_THREAD_EXIT
    syscall
    hlt

; --- helpers -----------------------------------------------------------------
;
; `say` writes one line to the log through the kernel's prefix. rsi and rdx hold
; the text and its length, and every register a caller keeps is kept.
say:
    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    syscall
    ret

main_die:
    mov     rax, SYS_PROC_EXIT
    syscall
    hlt

section .rodata
motd:
    db "motd", 0

message_argument:
    db "thread: the new context started at its entry with its argument", 0x0A
message_argument_len equ $ - message_argument

message_memory:
    db "thread: the thread found the main thread's memory", 0x0A
message_memory_len equ $ - message_memory

message_handle:
    db "thread: the thread read the handle the main thread opened", 0x0A
message_handle_len equ $ - message_handle

message_pid:
    db "thread: the thread was told the process's pid", 0x0A
message_pid_len equ $ - message_pid

message_yield:
    db "thread: yield returned zero", 0x0A
message_yield_len equ $ - message_yield

message_alive:
    db "thread: a thread ended and the process kept running", 0x0A
message_alive_len equ $ - message_alive

message_ps:
    db "thread: ps showed one process with two threads", 0x0A
message_ps_len equ $ - message_ps

message_affinity:
    db "thread: affinity was accepted, and a zero mask and a stranger's tid refused", 0x0A
message_affinity_len equ $ - message_affinity

message_left:
    db "thread: the process is still alive with one thread left", 0x0A
message_left_len equ $ - message_left

message_survived:
    db "thread: the spinner survived the leader", 0x0A
message_survived_len equ $ - message_survived

message_request:
    db "thread: every create that could not be honoured was refused", 0x0A
message_request_len equ $ - message_request

message_refused:
    db "thread: fork and exec are refused in a thread", 0x0A
message_refused_len equ $ - message_refused

message_watch:
    db "thread: ps showed the process running while the main thread waited", 0x0A
message_watch_len equ $ - message_watch

init_name:
    db "init", 0

section .bss
main_pid:      resq 1
handle:        resq 1
request:       resq 4
worker_byte:   resb 1
probe:         resb 8
byte0:         resd 1
byte1:         resd 1
shared_memory: resd 1
argument:      resq 1
worker_status: resd 1
worker_done:   resd 1
spinner_tid:   resq 1
spinner_started: resd 1
spinner_stop:  resd 1
spinner_stopped: resd 1
spinner_status: resd 1
table:         resb 256
table2:        resb 256
child_pid:     resq 1
wait_status:   resd 1
watcher_done:  resd 1
watcher_status: resd 1
worker_memory:      resd 1
