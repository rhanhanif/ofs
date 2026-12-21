; user/exec-child.asm — the program that `user/exec.asm` becomes.
;
; It is reached only by `proc_exec`, and it can prove it because every register but
; %rsp is zero and the memory the previous image wrote is not there. What it checks
; is the whole contract of exec from the other side: the arguments arrived, the pid
; survived, and nothing else did.
;
; Layout comes from user/linker.ld: code at 0x400000, data at 0x600000.

BITS 64
default rel

%define SYS_PROC_EXIT   0x0001
%define SYS_PROC_GETPID 0x0005
%define SYS_FILE_READ   0x0102
%define SYS_FILE_WRITE  0x0103
%define SYS_LOG_WRITE   0x0900

; The same address the parent image wrote its marker to. An absolute address, not a
; symbol: the two images have different symbols and must still agree on where to
; look.
%define MARKER_ADDRESS  0x601000

%define STATUS_EXIT      0x42
%define STATUS_ARGC      0x71
%define STATUS_ALIGN     0x72
%define STATUS_REGS      0x73
%define STATUS_IMAGE     0x74
%define STATUS_ARGUMENT  0x75
%define STATUS_ENVIRONMENT 0x76
%define STATUS_PID       0x77
%define STATUS_STACK     0x78
%define STATUS_PIPE      0x79

section .text
global _start
_start:
; The ABI says: every register zero except %rsp, and %rsp pointing at the argument
; block (`specs/exec.md` E7, E8). Nothing here may assume a value.
    mov     rbx, rsp                    ; keep the block for the pointer math

    test    rsp, 15
    jnz     .fail_align

    test    r12, r12
    jnz     .fail_regs
    test    r13, r13
    jnz     .fail_regs
    test    rdi, rdi
    jnz     .fail_regs

    mov     r13, [rbx]                  ; argc
    cmp     r13, 4                      ; "exec-child", "hello", "4242", the pid
    jne     .fail_argc

    lea     r14, [rbx + 8]              ; argv
    lea     r15, [r14 + r13 * 8 + 8]    ; envp: after argv and its null

; --- the arguments -----------------------------------------------------------
    mov     rdi, [r14]
    lea     rsi, [expect_0]
    call    streq
    test    rax, rax
    jz      .fail_argument

    mov     rdi, [r14 + 8]
    lea     rsi, [expect_1]
    call    streq
    test    rax, rax
    jz      .fail_argument

    mov     rdi, [r14 + 16]
    lea     rsi, [expect_2]
    call    streq
    test    rax, rax
    jz      .fail_argument

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [message_arguments]
    mov     rdx, message_arguments_len
    syscall

; --- the environment ---------------------------------------------------------
    mov     rdi, [r15]
    lea     rsi, [expect_env]
    call    streq
    test    rax, rax
    jz      .fail_environment

; --- the image the parent had is gone ----------------------------------------
; The parent wrote a marker there before forking. This image is a different one, in
; a different address space, so the address must read zero: the loader zeroes what
; the image does not fill, and no frame of the parent is reachable here.
    cmp     dword [abs MARKER_ADDRESS], 0
    jne     .fail_image

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [message_image]
    mov     rdx, message_image_len
    syscall

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [message_registers]
    mov     rdx, message_registers_len
    syscall

; --- the pid survived --------------------------------------------------------
; The parent passed this process's pid as the fourth argument, because a register
; and a page are both gone by now and memory is not a place to keep a number across
; an exec.
    mov     rax, SYS_PROC_GETPID
    syscall
    mov     [pid_slot], rax             ; the image's own data page, freshly loaded
    mov     rsi, [pid_slot]
    mov     rdi, [r14 + 24]
    call    dec_equals
    test    rax, rax
    jz      .fail_pid

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [message_pid]
    mov     rdx, message_pid_len
    syscall

; --- the handle table survived -----------------------------------------------
; The image that was here before this one made a pipe and put one byte in it, and
; no handle was open before that, so the ends are handles 1 and 2. Reading the byte
; here is the whole check of `specs/pipe.md` P13: exec replaced the memory and the
; image, and the handle table is neither -- the pipe object, its byte, and both
; counts are exactly where they were.
    mov     rax, SYS_FILE_READ
    mov     edi, 1
    lea     rsi, [byte_slot]
    mov     edx, 1
    syscall
    cmp     rax, 1
    jne     .fail_pipe
    cmp     byte [byte_slot], 'k'
    jne     .fail_pipe

; And the write end still works, which it would not if the count had gone with the
; image: a pipe whose writer count had been reset would refuse this with EPIPE.
    mov     rax, SYS_FILE_WRITE
    mov     edi, 2
    lea     rsi, [byte_slot]
    mov     edx, 1
    syscall
    cmp     rax, 1
    jne     .fail_pipe

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [message_pipe]
    mov     rdx, message_pipe_len
    syscall

    mov     edi, STATUS_EXIT
    mov     rax, SYS_PROC_EXIT
    syscall
    hlt

.fail_align:
    mov     edi, STATUS_ALIGN
    jmp     .die
.fail_argc:
    mov     edi, STATUS_ARGC
    jmp     .die
.fail_regs:
    mov     edi, STATUS_REGS
    jmp     .die
.fail_image:
    mov     edi, STATUS_IMAGE
    jmp     .die
.fail_argument:
    mov     edi, STATUS_ARGUMENT
    jmp     .die
.fail_environment:
    mov     edi, STATUS_ENVIRONMENT
    jmp     .die
.fail_pid:
    mov     edi, STATUS_PID
    jmp     .die
.fail_pipe:
    mov     edi, STATUS_PIPE
.die:
    mov     rax, SYS_PROC_EXIT
    syscall
    hlt

; --- helpers -----------------------------------------------------------------
; streq(rdi, rsi) -> 1 when the NUL-terminated strings are equal, else 0.
streq:
.loop:
    mov     al, [rdi]
    mov     dl, [rsi]
    cmp     al, dl
    jne     .no
    test    al, al
    jz      .yes
    inc     rdi
    inc     rsi
    jmp     .loop
.yes:
    mov     eax, 1
    ret
.no:
    xor     eax, eax
    ret

; dec_equals(rdi = decimal string, rsi = value) -> 1 when they are the same number.
dec_equals:
    xor     ecx, ecx                    ; the number read so far
    xor     r8d, r8d                    ; digits seen
.loop:
    movzx   edx, byte [rdi]
    test    dl, dl
    jz      .done
    sub     edx, '0'
    cmp     edx, 9
    ja      .no                         ; not a digit
    imul    rcx, rcx, 10
    add     rcx, rdx
    inc     rdi
    inc     r8
    jmp     .loop
.done:
    test    r8, r8
    jz      .no                         ; an empty string is not a number
    xor     eax, eax
    cmp     rcx, rsi
    sete    al
    ret
.no:
    xor     eax, eax
    ret

message_pipe:
    db "exec: the pipe survived the new image", 0x0A
message_pipe_len equ $ - message_pipe

section .bss
; The same word as exec.asm's, at the same fixed address: the parent wrote a marker
; there, and this image must find zero. A zero proves the frames are new ones.
marker_slot:
    resq 1
; Touched on purpose: an image with no writable segment gets no data page at all,
; and then even this slot is not a zero, it is an unmapped page that faults.
byte_slot:  resb 1
pid_slot:
    resq 1

section .rodata
expect_0:
    db "exec-child", 0
expect_1:
    db "hello", 0
expect_2:
    db "4242", 0
expect_env:
    db "OFS=1", 0

message_arguments:
    db "exec was given the arguments", 0x0A
message_arguments_len equ $ - message_arguments
message_image:
    db "the image before exec is gone", 0x0A
message_image_len equ $ - message_image
message_registers:
    db "the registers before exec are gone", 0x0A
message_registers_len equ $ - message_registers
message_pid:
    db "exec kept my pid", 0x0A
message_pid_len equ $ - message_pid
