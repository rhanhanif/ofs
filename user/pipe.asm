; user/pipe.asm — two processes and one queue between them.
;
; Everything a pipe is lives in the disagreement between these two programs: the
; parent writes bytes nobody can see, the child reads bytes nobody wrote, and the
; only thing they share is a pair of handles and a kernel ring. The check that
; matters is not "the call returned" but "all 1025 bytes arrived, in order, and
; then the file ended" -- and 1025 is one more than the ring holds, so the run
; cannot finish without the ring being full at some point.
;
; Layout comes from user/linker.ld: code at 0x400000, data at 0x600000.

BITS 64
default rel

%define SYS_PROC_EXIT   0x0001
%define SYS_PROC_FORK   0x0002
%define SYS_PROC_WAIT   0x0004
%define SYS_FILE_CLOSE  0x0101
%define SYS_FILE_READ   0x0102
%define SYS_FILE_WRITE  0x0103
%define SYS_FILE_SEEK   0x0104
%define SYS_PIPE        0x0204
%define SYS_LOG_WRITE   0x0900

%define EBADF   -3
%define EINVAL  -11
%define EFAULT  -7
%define EPIPE   -19

%define STATUS_PIPE     0x61
%define STATUS_HANDLES  0x62
%define STATUS_ENDS     0x63
%define STATUS_POINTER  0x64
%define STATUS_FORK     0x65
%define STATUS_WRITE    0x66
%define STATUS_READ     0x67
%define STATUS_ORDER    0x68
%define STATUS_COUNT    0x69
%define STATUS_EOF      0x6A
%define STATUS_EPIPE    0x6B
%define STATUS_CLOSED   0x6C
%define STATUS_REUSE    0x6D
%define STATUS_POOL     0x6E
%define STATUS_WAIT     0x6F
%define STATUS_LOG      0x70

; One more than the ring holds, so a full pipe is not avoidable.
%define TOTAL   1025
; A page this program never maps: the destination a refusal is about.
%define UNMAPPED 0x1000

section .text
global _start
_start:
; P4: a pair pointer this process may not write is refused, and creates nothing.
; "Nothing" has two halves and only the second is something a program can see: no
; pipe is made, and no handle is taken. The handle half is visible precisely
; because this process is new and its table is empty, so the pipe it asks for
; next must land on the two lowest free slots. A refused call that had already
; made a pair would push that pipe to the third and fourth slot.
    mov     rax, SYS_PIPE
    mov     edi, UNMAPPED
    syscall
    cmp     rax, EFAULT
    jne     .fail_pointer

    mov     rax, SYS_PIPE
    lea     rdi, [pair]
    syscall
    test    rax, rax
    jnz     .fail_pipe
    cmp     qword [pair], 1
    jne     .fail_pointer
    cmp     qword [pair + 8], 2
    jne     .fail_pointer

; Given back at once, so the rest of the test starts from the empty table it
; expects -- and so the pipe just made has to free its slot for the next one.
    mov     rax, SYS_FILE_CLOSE
    mov     rdi, [pair]
    syscall
    mov     rax, SYS_FILE_CLOSE
    mov     rdi, [pair + 8]
    syscall

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [pointer_message]
    mov     rdx, pointer_message_len
    syscall
    cmp     rax, pointer_message_len
    jne     .fail_log

; --- the pipe, and the ends it is made of ------------------------------------
    mov     rax, SYS_PIPE
    lea     rdi, [pair]
    syscall
    test    rax, rax
    jnz     .fail_pipe

    mov     r12, [pair]                 ; read end
    mov     r13, [pair + 8]             ; write end
    cmp     r12, r13
    je      .fail_handles

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [ends_message]
    mov     rdx, ends_message_len
    syscall
    cmp     rax, ends_message_len
    jne     .fail_log

; P7: the wrong end is a wrong question about a real handle, not an empty answer.
    mov     rax, SYS_FILE_READ
    mov     rdi, r13
    lea     rsi, [cell]
    mov     edx, 1
    syscall
    cmp     rax, EBADF
    jne     .fail_ends

    mov     rax, SYS_FILE_WRITE
    mov     rdi, r12
    lea     rsi, [ends_message]
    mov     edx, 1
    syscall
    cmp     rax, EBADF
    jne     .fail_ends

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [wrong_end_message]
    mov     rdx, wrong_end_message_len
    syscall
    cmp     rax, wrong_end_message_len
    jne     .fail_log

; P10: a pipe has no position, and inventing one would be a number a program
; could believe.
    mov     rax, SYS_FILE_SEEK
    mov     rdi, r12
    xor     esi, esi
    xor     edx, edx
    syscall
    cmp     rax, EINVAL
    jne     .fail_ends

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [seek_message]
    mov     rdx, seek_message_len
    syscall
    cmp     rax, seek_message_len
    jne     .fail_log

; --- the two sides -----------------------------------------------------------
    mov     rax, SYS_PROC_FORK
    syscall
    test    rax, rax
    js      .fail_fork
    jz      .child

; --- parent: the writer ------------------------------------------------------
; Its copy of the read end is closed at once. Closing it is what makes the child
; the only reader, so the end of the file means "the child has ended", not "the
; parent still holds one".
    mov     rax, SYS_FILE_CLOSE
    mov     rdi, r12
    syscall
    test    rax, rax
    jnz     .fail_closed

; The bytes are 0, 1, 2, ... modulo 256, so the child can check order without
; being told anything but the rule.
    lea     rdi, [payload]
    xor     ecx, ecx
.fill:
    mov     eax, ecx
    mov     [rdi + rcx], al
    inc     ecx
    cmp     ecx, TOTAL
    jb      .fill

    xor     rbx, rbx                    ; bytes accepted so far
.write:
    cmp     rbx, TOTAL
    jae     .written
    mov     rax, SYS_FILE_WRITE
    mov     rdi, r13
    lea     rsi, [payload]
    add     rsi, rbx
    mov     rdx, TOTAL
    sub     rdx, rbx
    syscall
    test    rax, rax
    jle     .fail_write                 ; a short count is normal; zero is not
    add     rbx, rax
    jmp     .write
.written:

; The last writer closing is the end of the file, and the child is waiting for
; exactly that.
    mov     rax, SYS_FILE_CLOSE
    mov     rdi, r13
    syscall
    test    rax, rax
    jnz     .fail_closed

    mov     rax, SYS_PROC_WAIT
    xor     edi, edi
    lea     rsi, [status]
    xor     edx, edx
    syscall
    test    rax, rax
    jle     .fail_wait
    cmp     dword [status], 0
    jne     .fail_wait

; --- a reader that arrives before the writer ---------------------------------
; P6: an empty pipe whose writer is still open is a wait, not an end of file.
; This read has nothing to return and the only correct thing for it to do is
; stop, which is exactly what a zero would not be -- and a zero is what an
; implementation that treated "empty" as "ended" would return.
    mov     rax, SYS_PIPE
    lea     rdi, [pair]
    syscall
    test    rax, rax
    jnz     .fail_pipe
    mov     r12, [pair]
    mov     r13, [pair + 8]

    mov     rax, SYS_PROC_FORK
    syscall
    test    rax, rax
    js      .fail_fork
    jz      .child4

; The spin is the parent's way of being sure: when it writes, the child has been
; blocked for several ticks rather than about to ask.
    mov     ecx, 0x4000000
    dec     ecx
.parent_spin:
    dec     ecx
    jnz     .parent_spin

    mov     rax, SYS_FILE_WRITE
    mov     rdi, r13
    lea     rsi, [xbyte]
    mov     edx, 1
    syscall
    cmp     rax, 1
    jne     .fail_write

    mov     rax, SYS_FILE_CLOSE
    mov     rdi, r13
    syscall
    test    rax, rax
    jnz     .fail_closed

    mov     rax, SYS_PROC_WAIT
    xor     edi, edi
    lea     rsi, [status]
    xor     edx, edx
    syscall
    test    rax, rax
    jle     .fail_wait
    cmp     dword [status], 0
    jne     .fail_wait

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [waited_message]
    mov     rdx, waited_message_len
    syscall
    cmp     rax, waited_message_len
    jne     .fail_log

    mov     rax, SYS_FILE_CLOSE
    mov     rdi, r12
    syscall

; P8/P9: the reader is gone, so there is nowhere for a byte to go.
    mov     rax, SYS_PIPE
    lea     rdi, [pair]
    syscall
    test    rax, rax
    jnz     .fail_pipe
    mov     r14, [pair]
    mov     r15, [pair + 8]

    mov     rax, SYS_FILE_CLOSE
    mov     rdi, r14
    syscall

    mov     rax, SYS_FILE_WRITE
    mov     rdi, r15
    lea     rsi, [payload]
    mov     edx, 1
    syscall
    cmp     rax, EPIPE
    jne     .fail_epipe

    mov     rax, SYS_FILE_CLOSE
    mov     rdi, r15
    syscall

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [epipe_message]
    mov     rdx, epipe_message_len
    syscall
    cmp     rax, epipe_message_len
    jne     .fail_log

; P9: every end of both pipes is closed, so the slots are free and the next pipe
; gets the same handles. A pipe that keeps its slot after its last handle is gone
; is a pipe nobody can reach and a slot nobody can use.
    mov     rax, SYS_PIPE
    lea     rdi, [pair]
    syscall
    test    rax, rax
    jnz     .fail_pipe
    cmp     [pair], r12
    jne     .fail_reuse
    cmp     [pair + 8], r13
    jne     .fail_reuse

    mov     rax, SYS_FILE_CLOSE
    mov     rdi, [pair]
    syscall
    mov     rax, SYS_FILE_CLOSE
    mov     rdi, [pair + 8]
    syscall

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [reuse_message]
    mov     rdx, reuse_message_len
    syscall
    cmp     rax, reuse_message_len
    jne     .fail_log

; --- a writer that ends without closing its end ------------------------------
; The parent gives up its own copy of the write end, so the only writer left is
; the child's -- and the child does not close it, it just ends. P12 says an end
; held by a process that ends closes with it, which is what makes the parent's
; second read the end of the file instead of a wait for a writer that will never
; write again.
    mov     rax, SYS_PIPE
    lea     rdi, [pair]
    syscall
    test    rax, rax
    jnz     .fail_pipe
    mov     r12, [pair]
    mov     r13, [pair + 8]

    mov     rax, SYS_PROC_FORK
    syscall
    test    rax, rax
    js      .fail_fork
    jz      .child2

    mov     rax, SYS_FILE_CLOSE
    mov     rdi, r13
    syscall
    test    rax, rax
    jnz     .fail_closed

    mov     rax, SYS_FILE_READ
    mov     rdi, r12
    lea     rsi, [cell]
    mov     edx, 1
    syscall
    cmp     rax, 1
    jne     .fail_read
    cmp     byte [cell], 'z'
    jne     .fail_read

    mov     rax, SYS_FILE_READ
    mov     rdi, r12
    lea     rsi, [cell]
    mov     edx, 1
    syscall
    test    rax, rax
    jnz     .fail_read

    mov     rax, SYS_PROC_WAIT
    xor     edi, edi
    lea     rsi, [status]
    xor     edx, edx
    syscall
    test    rax, rax
    jle     .fail_wait
    cmp     dword [status], 0
    jne     .fail_wait

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [exit_message]
    mov     rdx, exit_message_len
    syscall
    cmp     rax, exit_message_len
    jne     .fail_log

    mov     rax, SYS_FILE_CLOSE
    mov     rdi, r12
    syscall

; --- a writer that ends without writing anything -----------------------------
; The parent gives up its write end and then reads an empty pipe whose only
; writer is a child that ends at once. The read must wait, and the close that the
; child's death performs is the only thing that can end that wait: this is the
; case where "closing wakes the reader" is not a nicety but the whole mechanism.
    mov     rax, SYS_PIPE
    lea     rdi, [pair]
    syscall
    test    rax, rax
    jnz     .fail_pipe
    mov     r12, [pair]
    mov     r13, [pair + 8]

    mov     rax, SYS_PROC_FORK
    syscall
    test    rax, rax
    js      .fail_fork
    jz      .child3

    mov     rax, SYS_FILE_CLOSE
    mov     rdi, r13
    syscall
    test    rax, rax
    jnz     .fail_closed

    mov     rax, SYS_FILE_READ
    mov     rdi, r12
    lea     rsi, [cell]
    mov     edx, 1
    syscall
    test    rax, rax
    jnz     .fail_read

    mov     rax, SYS_PROC_WAIT
    xor     edi, edi
    lea     rsi, [status]
    xor     edx, edx
    syscall
    test    rax, rax
    jle     .fail_wait
    cmp     dword [status], 0
    jne     .fail_wait

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [woken_message]
    mov     rdx, woken_message_len
    syscall
    cmp     rax, woken_message_len
    jne     .fail_log

    mov     rax, SYS_FILE_CLOSE
    mov     rdi, r12
    syscall

; --- P3/P9: a pipe with no end left gives its slot back ----------------------
; Four pipes is the most one process can hold at once -- eight handles, shared
; with files -- so three rounds ask for twelve slots out of a pool of eight. A
; slot that is never returned makes the third round fail, and the failure is
; `-ENOSPC` rather than a wrong answer, which is exactly what the pool's limit
; is for.
    mov     rbx, 0                      ; round
.round:
    xor     r15, r15                    ; pipes made this round
.make:
    mov     rax, SYS_PIPE
    lea     rdi, [rings]
    mov     rcx, r15
    shl     rcx, 4
    add     rdi, rcx
    syscall
    test    rax, rax
    jnz     .fail_pool
    inc     r15
    cmp     r15, 4
    jb      .make

    xor     r15, r15                    ; handles given back
.drop:
    mov     rax, SYS_FILE_CLOSE
    lea     rcx, [rings]
    mov     rdx, r15
    shl     rdx, 3
    mov     rdi, [rcx + rdx]
    syscall
    test    rax, rax
    jnz     .fail_closed
    inc     r15
    cmp     r15, 8
    jb      .drop

    inc     rbx
    cmp     rbx, 3
    jb      .round

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [pool_message]
    mov     rdx, pool_message_len
    syscall
    cmp     rax, pool_message_len
    jne     .fail_log

    xor     edi, edi
    mov     rax, SYS_PROC_EXIT
    syscall
    hlt

; --- the writer that does not clean up ---------------------------------------
.child4:
; Its copy of the write end goes first, so the end of the file after the parent
; closes is this process's too.
    mov     rax, SYS_FILE_CLOSE
    mov     rdi, r13
    syscall
    test    rax, rax
    jnz     .child_fail_closed

    mov     rax, SYS_FILE_READ
    mov     rdi, r12
    lea     rsi, [cell]
    mov     edx, 1
    syscall
    cmp     rax, 1
    jne     .child_fail_read
    cmp     byte [cell], 'x'
    jne     .child_fail_order

    mov     rax, SYS_FILE_READ
    mov     rdi, r12
    lea     rsi, [cell]
    mov     edx, 1
    syscall
    test    rax, rax
    jnz     .child_fail_read

    xor     edi, edi
    mov     rax, SYS_PROC_EXIT
    syscall
    hlt

.child3:
; Spin before ending. Without this the child can die before the parent reaches
; its read, and the read would then find the pipe already ended and return zero
; without blocking -- a pass that proves nothing about waking a waiter. The spin
; is several ticks long, so the parent is certainly blocked when this exits, and
; the close that the exit performs is the only thing that can end that wait.
    mov     ecx, 0x4000000
.spin:
    dec     ecx
    jnz     .spin
    xor     edi, edi
    mov     rax, SYS_PROC_EXIT
    syscall
    hlt

.child2:
    mov     rax, SYS_FILE_WRITE
    mov     rdi, r13
    lea     rsi, [zbyte]
    mov     edx, 1
    syscall
    cmp     rax, 1
    jne     .fail_write
    xor     edi, edi
    mov     rax, SYS_PROC_EXIT
    syscall
    hlt

; --- child: the reader -------------------------------------------------------
.child:
; Its copy of the write end is closed at once, so the pipe ends when the parent
; closes, and not before.
    mov     rax, SYS_FILE_CLOSE
    mov     rdi, r13
    syscall
    test    rax, rax
    jnz     .child_fail_closed

; Spin before reading. The parent fills the ring and has nowhere to put the 1025th
; byte, so it blocks -- which is the write path this test exists to cover, and it
; is only that path if the reader is not there to drain the ring as it fills. A
; reader that starts at once lets the parent finish without ever waiting.
    mov     ecx, 0x4000000
.child_spin:
    dec     ecx
    jnz     .child_spin

    xor     r14, r14                    ; the byte the rule says comes next
    xor     rbx, rbx                    ; bytes received

.read:
    mov     rax, SYS_FILE_READ
    mov     rdi, r12
    lea     rsi, [cell]
    mov     edx, 1
    syscall
    test    rax, rax
    js      .child_fail_read
    jz      .eof

; P6/P17: a destination the process may not write is refused, and the byte it was
; refused for must still be there for the next call -- which the order check below
; proves, because a byte that was consumed by the refused call would make the
; stream skip.
    test    rbx, rbx
    jnz     .count
    mov     rax, SYS_FILE_READ
    mov     rdi, r12
    mov     esi, UNMAPPED
    mov     edx, 1
    syscall
    cmp     rax, EFAULT
    jne     .child_fail_read

.count:
    movzx   eax, byte [cell]
    mov     ecx, r14d
    and     ecx, 0xFF
    cmp     eax, ecx
    jne     .child_fail_order
    inc     r14
    inc     rbx
    jmp     .read

.eof:
    cmp     rbx, TOTAL
    jne     .child_fail_count

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [crossed_message]
    mov     rdx, crossed_message_len
    syscall
    cmp     rax, crossed_message_len
    jne     .child_fail_log

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [order_message]
    mov     rdx, order_message_len
    syscall
    cmp     rax, order_message_len
    jne     .child_fail_log

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [eof_message]
    mov     rdx, eof_message_len
    syscall
    cmp     rax, eof_message_len
    jne     .child_fail_log

; P9: a handle that has been closed is not a handle, and saying so is the
; difference between closing twice and closing nothing.
    mov     rax, SYS_FILE_READ
    mov     rdi, r13
    lea     rsi, [cell]
    mov     edx, 1
    syscall
    cmp     rax, EBADF
    jne     .child_fail_closed

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [closed_message]
    mov     rdx, closed_message_len
    syscall
    cmp     rax, closed_message_len
    jne     .child_fail_log

    xor     edi, edi
    mov     rax, SYS_PROC_EXIT
    syscall
    hlt

; --- failures ----------------------------------------------------------------
.fail_pipe:
    mov     edi, STATUS_PIPE
    jmp     .die
.fail_handles:
    mov     edi, STATUS_HANDLES
    jmp     .die
.fail_ends:
    mov     edi, STATUS_ENDS
    jmp     .die
.fail_pointer:
    mov     edi, STATUS_POINTER
    jmp     .die
.fail_fork:
    mov     edi, STATUS_FORK
    jmp     .die
.fail_read:
    mov     edi, STATUS_READ
    jmp     .die
.fail_write:
    mov     edi, STATUS_WRITE
    jmp     .die
.fail_closed:
    mov     edi, STATUS_CLOSED
    jmp     .die
.fail_wait:
    mov     edi, STATUS_WAIT
    jmp     .die
.fail_epipe:
    mov     edi, STATUS_EPIPE
    jmp     .die
.fail_reuse:
    mov     edi, STATUS_REUSE
    jmp     .die
.fail_pool:
    mov     edi, STATUS_POOL
    jmp     .die
.fail_log:
    mov     edi, STATUS_LOG
    jmp     .die

.child_fail_closed:
    mov     edi, STATUS_CLOSED
    jmp     .child_die
.child_fail_read:
    mov     edi, STATUS_READ
    jmp     .child_die
.child_fail_order:
    mov     edi, STATUS_ORDER
    jmp     .child_die
.child_fail_count:
    mov     edi, STATUS_COUNT
    jmp     .child_die
.child_fail_log:
    mov     edi, STATUS_LOG
    jmp     .child_die

.die:
    mov     rax, SYS_PROC_EXIT
    syscall
    hlt
.child_die:
    mov     rax, SYS_PROC_EXIT
    syscall
    hlt

section .rodata
ends_message:
    db "pipe: read end and write end are different handles", 0x0A
ends_message_len equ $ - ends_message

wrong_end_message:
    db "pipe: the wrong end is a bad handle", 0x0A
wrong_end_message_len equ $ - wrong_end_message

seek_message:
    db "pipe: a pipe has no position", 0x0A
seek_message_len equ $ - seek_message

closed_message:
    db "pipe: a closed handle is not a handle", 0x0A
closed_message_len equ $ - closed_message

pointer_message:
    db "pipe: a bad pointer creates nothing", 0x0A
pointer_message_len equ $ - pointer_message

crossed_message:
    db "pipe: 1025 bytes crossed the pipe", 0x0A
crossed_message_len equ $ - crossed_message

order_message:
    db "pipe: the bytes arrived in order and none were lost", 0x0A
order_message_len equ $ - order_message

eof_message:
    db "pipe: end of file after the last writer closed", 0x0A
eof_message_len equ $ - eof_message

waited_message:
    db "pipe: a reader waited for the first byte", 0x0A
waited_message_len equ $ - waited_message

woken_message:
    db "pipe: a reader waiting when the writer ends is woken", 0x0A
woken_message_len equ $ - woken_message

exit_message:
    db "pipe: a process that ends closes its end", 0x0A
exit_message_len equ $ - exit_message

epipe_message:
    db "pipe: writing to a pipe with no reader is refused", 0x0A
epipe_message_len equ $ - epipe_message

pool_message:
    db "pipe: eight slots served twelve pipes", 0x0A
pool_message_len equ $ - pool_message

reuse_message:
    db "pipe: the pipe was freed and the slot reused", 0x0A
reuse_message_len equ $ - reuse_message

zbyte:      db 'z'
xbyte:      db 'x'

section .bss
pair:       resq 2
rings:      resq 8
cell:       resb 1
payload:    resb TOTAL
status:     resd 1
