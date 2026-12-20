; user/init.asm — the first program that runs outside the kernel.
;
; It exists to be an honest witness: every check below is one the kernel claims to
; have made, and the program fails with a distinct exit status if the claim is
; false. Status 0 means all of them held.
;
; It runs as several processes at once, all at the same virtual addresses, so the
; last check is the one that matters most: it writes its own pid into its data
; page, spends long enough spinning to be preempted several times, and reads the
; page back. With a shared window the value would be another process's pid.
;
; Layout comes from user/linker.ld: code at 0x400000, data at 0x600000, so the two
; land in different 2 MiB pages and can be given different permissions.

BITS 64
default rel

%define SYS_PROC_EXIT   0x0001
%define SYS_PROC_GETPID 0x0005
%define SYS_LOG_WRITE   0x0900

%define STATUS_LOG_WRITE  1
%define STATUS_GETPID     2
%define STATUS_BSS        3
%define STATUS_DATA       4
%define STATUS_ENOSYS     5
%define STATUS_EFAULT     6
%define STATUS_CLOBBER    7
%define STATUS_FLAGS      8
%define STATUS_ISOLATION  9

section .text
global _start
_start:

; --- 1. the syscall path works end to end ------------------------------------
    mov     rax, SYS_LOG_WRITE
    xor     edi, edi                    ; level 0
    lea     rsi, [banner]
    mov     rdx, banner_len
    syscall
    cmp     rax, banner_len
    jne     .fail_log_write

; --- 2. the kernel knows which process this is -------------------------------
; Not a fixed number any more: there are several processes and each must see its
; own pid. The value is kept in a callee-saved register for the rest of the run.
    mov     rax, SYS_PROC_GETPID
    syscall
    test    rax, rax
    jz      .fail_getpid
    mov     rbx, rax                    ; this process's pid

; --- 3. .bss starts at zero, because the loader zeroed it --------------------
    cmp     byte [counter], 0
    jne     .fail_bss

; --- 4. the data segment is writable -----------------------------------------
    mov     byte [counter], 0x5A
    cmp     byte [counter], 0x5A
    jne     .fail_data

; --- 5. a syscall that does not exist is not an exception --------------------
    mov     rax, 0x0FFF
    syscall
    cmp     rax, -16                    ; -ENOSYS
    jne     .fail_enosys

; --- 6. a wild pointer is an error return, not a kernel page fault ------------
    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    mov     rsi, 0x00B00000             ; inside the window, above the stack
    mov     rdx, 4
    syscall
    cmp     rax, -7                     ; -EFAULT
    jne     .fail_efault

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [efault_message]
    mov     rdx, efault_message_len
    syscall

; --- 7. a syscall does not clobber the program's registers -------------------
; The kernel's handler is ordinary compiled code, and the C ABI lets it use every
; caller-saved register. This calls log_write, whose own implementation does use
; %r8, and then checks that the program still sees its own values. Only the entry
; path restoring them from the frame makes that true. %rbx holds the pid and must
; survive too.
    mov     rax, SYS_LOG_WRITE
    mov     rdi, 0                       ; level
    lea     rsi, [register_message]
    mov     rdx, register_message_len
    mov     r8,  0x44444444
    mov     r9,  0x55555555
    mov     r10, 0x66666666
    syscall
    cmp     rax, register_message_len
    jne     .fail_log_write
    cmp     rdi, 0
    jne     .fail_clobber
    lea     rcx, [register_message]
    cmp     rsi, rcx
    jne     .fail_clobber
    cmp     rdx, register_message_len
    jne     .fail_clobber
    cmp     r8,  0x44444444
    jne     .fail_clobber
    cmp     r9,  0x55555555
    jne     .fail_clobber
    cmp     r10, 0x66666666
    jne     .fail_clobber

; --- 8. the syscall returns with interrupts enabled --------------------------
    pushfq
    pop     rax
    test    rax, 0x200
    jz      .fail_flags

; --- 9. this process's memory is its own -------------------------------------
; Claim the data page with this process's pid, then spend long enough in a loop
; that the timer takes the CPU away several times and the other processes run --
; at the same virtual address, in their own frames. Then look again.
    mov     [owned], rbx

    mov     ecx, 0x2000000              ; long enough for several timer ticks
.spin:
    dec     ecx
    jnz     .spin

    cmp     [owned], rbx
    jne     .fail_isolation

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [isolation_message]
    mov     rdx, isolation_message_len
    syscall

; --- done --------------------------------------------------------------------
    xor     edi, edi                    ; status 0: every check held
    mov     rax, SYS_PROC_EXIT
    syscall
    hlt                                 ; never reached

.fail_log_write:
    mov     edi, STATUS_LOG_WRITE
    jmp     .die
.fail_getpid:
    mov     edi, STATUS_GETPID
    jmp     .die
.fail_bss:
    mov     edi, STATUS_BSS
    jmp     .die
.fail_data:
    mov     edi, STATUS_DATA
    jmp     .die
.fail_enosys:
    mov     edi, STATUS_ENOSYS
    jmp     .die
.fail_efault:
    mov     edi, STATUS_EFAULT
    jmp     .die
.fail_clobber:
    mov     edi, STATUS_CLOBBER
    jmp     .die
.fail_flags:
    mov     edi, STATUS_FLAGS
    jmp     .die
.fail_isolation:
    mov     edi, STATUS_ISOLATION

.die:
    mov     rax, SYS_PROC_EXIT
    syscall
    hlt

section .rodata
banner:
    db "hello from ring 3"
    db 0x0A
banner_len equ $ - banner

efault_message:
    db "unmapped pointer returned EFAULT"
    db 0x0A
efault_message_len equ $ - efault_message

register_message:
    db "registers survived the syscall"
    db 0x0A
register_message_len equ $ - register_message

isolation_message:
    db "data page is still mine after preemption"
    db 0x0A
isolation_message_len equ $ - isolation_message

section .bss
counter:
    resb 8

section .data
owned:
    dq 0
