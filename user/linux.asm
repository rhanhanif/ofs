; user/linux.asm — the Linux ABI from ring 3, with Linux's numbers and Linux's errors.
;
; The kernel's own probe can prove refusals and encodings; it cannot prove delivery. This
; program asks for descriptors, installs signal handlers, raises signals on itself, forks
; children that die by signal, fault, or catch their fault, and exits with a status code per
; failed check (0 is success). `specs/linux-abi.md` §3.5-§3.6 and `specs/signals.md` §10 name
; the behaviours asserted here.

BITS 64
default rel

; Linux x86_64 numbers (`kernel/src/linux.rs` TABLE).
%define SYS_READ            0
%define SYS_WRITE           1
%define SYS_CLOSE           3
%define SYS_FSTAT           5
%define SYS_LSEEK           8
%define SYS_MMAP            9
%define SYS_MUNMAP          11
%define SYS_BRK             12
%define SYS_RT_SIGACTION    13
%define SYS_RT_SIGPROCMASK  14
%define SYS_RT_SIGRETURN    15
%define SYS_PREAD64         17
%define SYS_PWRITE64        18
%define SYS_READV           19
%define SYS_WRITEV          20
%define SYS_SCHED_YIELD     24
%define SYS_DUP             32
%define SYS_DUP2            33
%define SYS_GETPPID         37
%define SYS_GETPID          39
%define SYS_FORK            57
%define SYS_WAIT4           61
%define SYS_KILL            62
%define SYS_UNAME           63
%define SYS_FCNTL           72
%define SYS_GETTIMEOFDAY    96
%define SYS_GETUID          102
%define SYS_GETGID          104
%define SYS_GETEUID         107
%define SYS_GETEGID         108
%define SYS_GETTID          186
%define SYS_CLOCK_GETTIME   228
%define SYS_EXIT_GROUP      231
%define SYS_TGKILL          234
%define SYS_OPENAT          257

%define AT_FDCWD            -100
%define O_RDWR              2
%define PROT_READ           1
%define PROT_WRITE          2
%define MAP_PRIVATE         0x02
%define MAP_ANONYMOUS       0x20

%define SA_SIGINFO          0x00000004
%define SA_RESTORER         0x04000000

%define SIG_BLOCK           0
%define SIG_UNBLOCK         1
%define SIG_SETMASK         2

; Linux errno numbers, as a program reads them.
%define L_EBADF             -9
%define L_EFAULT            -14
%define L_EINVAL            -22
%define L_ENOENT            -2
%define L_ESRCH             -3

%macro exit_now 1
    mov     edi, %1
    mov     eax, SYS_EXIT_GROUP
    syscall
    ud2
%endmacro

; Compares %rax to %1 and exits with status %2 when they differ.
%macro expect 2
    mov     rcx, %1
    cmp     rax, rcx
    je      %%ok
    exit_now %2
%%ok:
%endmacro

; Compares the qword at symbol %1 to %2.
%macro expect_mem 3
    mov     rax, [%1]
    mov     rcx, %2
    cmp     rax, rcx
    je      %%ok
    exit_now %3
%%ok:
%endmacro

section .text
global _start
_start:
; --- identity and the startup group ------------------------------------------
    mov     eax, SYS_GETPID
    syscall
    test    rax, rax
    jnz     .pid_ok
    exit_now 0x01
.pid_ok:
    mov     [pid_slot], rax
    mov     eax, SYS_GETTID
    syscall
    mov     rcx, [pid_slot]
    cmp     rax, rcx
    je      .tid_ok
    exit_now 0x02
.tid_ok:
    mov     eax, SYS_GETPPID
    syscall
    expect  0, 0x03
    mov     eax, SYS_GETUID
    syscall
    expect  0, 0x04
    mov     eax, SYS_GETGID
    syscall
    expect  0, 0x05
    mov     eax, SYS_GETEUID
    syscall
    expect  0, 0x06
    mov     eax, SYS_GETEGID
    syscall
    expect  0, 0x07
    mov     eax, SYS_SCHED_YIELD
    syscall
    expect  0, 0x08

; --- uname, its content and its refusal --------------------------------------
    lea     rdi, [uts]
    mov     eax, SYS_UNAME
    syscall
    expect  0, 0x09
    mov     eax, [uts]
    cmp     eax, 0x756E694C              ; "Linu"
    jne     .uname_bad
    movzx   eax, byte [uts + 4]
    cmp     eax, 'x'
    jne     .uname_bad
    mov     rax, [uts + 130]             ; release starts at the third field
    mov     rcx, 0x666F2D302E302E31     ; "1.0.0-of"
    cmp     rax, rcx
    jne     .uname_bad
    movzx   eax, byte [uts + 138]
    cmp     eax, 's'
    jne     .uname_bad
    jmp     .uname_ok
.uname_bad:
    exit_now 0x0A
.uname_ok:
    mov     eax, SYS_UNAME
    mov     edi, 0x70000000
    syscall
    expect  L_EFAULT, 0x0B

; --- clocks: clock_gettime and gettimeofday -----------------------------------
    mov     eax, SYS_CLOCK_GETTIME
    xor     edi, edi                     ; CLOCK_MONOTONIC
    lea     rsi, [timespec]
    syscall
    expect  0, 0x0C
    mov     rax, [timespec + 8]
    mov     rcx, 1000000000
    cmp     rax, rcx
    jb      .clock_ok
    exit_now 0x0D
.clock_ok:
    mov     eax, SYS_CLOCK_GETTIME
    mov     edi, 1                       ; CLOCK_REALTIME is not implemented
    lea     rsi, [timespec]
    syscall
    expect  L_EINVAL, 0x0E
    mov     eax, SYS_GETTIMEOFDAY
    lea     rdi, [timeval]
    lea     rsi, [timezone]
    syscall
    expect  0, 0x0F
    mov     rax, [timeval + 8]
    mov     rcx, 1000000
    cmp     rax, rcx
    jb      .gettimeofday_ok
    exit_now 0x10
.gettimeofday_ok:
    mov     eax, SYS_GETTIMEOFDAY
    mov     edi, 0x70000000
    xor     esi, esi
    syscall
    expect  L_EFAULT, 0x11

; --- brk: grow, touch, shrink -------------------------------------------------
    mov     eax, SYS_BRK
    xor     edi, edi
    syscall
    test    rax, rax
    jnz     .brk_ok
    exit_now 0x12
.brk_ok:
    mov     [brk_base], rax
    lea     rdi, [rax + 8192]
    mov     eax, SYS_BRK
    syscall
    mov     rcx, [brk_base]
    add     rcx, 8192
    cmp     rax, rcx
    jne     .brk_fail
    mov     rdi, [brk_base]
    mov     rcx, 0x1122334455667788
    mov     [rdi], rcx
    mov     rax, [rdi]
    cmp     rax, rcx
    jne     .brk_fail
    mov     eax, SYS_BRK
    mov     rdi, [brk_base]
    syscall
    mov     rcx, [brk_base]
    cmp     rax, rcx
    jne     .brk_fail
    jmp     .brk_done
.brk_fail:
    exit_now 0x13
.brk_done:

; --- mmap/munmap through Linux's arguments ------------------------------------
    mov     eax, SYS_MMAP
    xor     edi, edi
    mov     esi, 0x2000
    mov     edx, PROT_READ | PROT_WRITE
    mov     r10d, MAP_PRIVATE | MAP_ANONYMOUS
    mov     r8, -1
    xor     r9d, r9d
    syscall
    test    rax, rax
    jns     .mmap_ok
    exit_now 0x14
.mmap_ok:
    mov     [map_base], rax
    mov     rcx, 0xCAFEBABE
    mov     [rax], rcx
    cmp     [rax], rcx
    jne     .mmap_fail
    mov     eax, SYS_MUNMAP
    mov     rdi, [map_base]
    mov     esi, 0x2000
    syscall
    expect  0, 0x15
    mov     eax, SYS_MMAP
    xor     edi, edi
    mov     esi, 0x1000
    mov     edx, PROT_READ
    mov     r10d, MAP_PRIVATE | 0x01 | MAP_ANONYMOUS
    mov     r8, -1
    xor     r9d, r9d
    syscall
    expect  L_EINVAL, 0x16
    jmp     .mmap_done
.mmap_fail:
    exit_now 0x17
.mmap_done:

; --- files: openat, fstat, readv, pread64, dup, fcntl, dup2 -------------------
    mov     eax, SYS_OPENAT
    mov     rdi, AT_FDCWD
    lea     rsi, [path_motd]
    xor     edx, edx
    xor     r10d, r10d
    syscall
    expect  1, 0x18
    mov     [fd_motd], rax

    mov     eax, SYS_FSTAT
    mov     rdi, [fd_motd]
    lea     rsi, [stat_buf]
    syscall
    expect  0, 0x19
    mov     eax, [stat_buf + 24]
    expect  0x81A4, 0x1A                   ; st_mode = 0100644
    mov     rax, [stat_buf + 48]
    expect  37, 0x1B                       ; motd is 37 bytes

    lea     rax, [io_buf]
    mov     [iov], rax
    mov     qword [iov + 8], 8
    lea     rax, [io_buf + 16]
    mov     [iov + 16], rax
    mov     qword [iov + 24], 8
    mov     eax, SYS_READV
    mov     rdi, [fd_motd]
    lea     rsi, [iov]
    mov     edx, 2
    syscall
    expect  16, 0x1C
    mov     rax, [io_buf]
    mov     rcx, 0x612073692053464F       ; "OFS is a"
    cmp     rax, rcx
    jne     .readv_bad
    mov     rax, [io_buf + 16]
    mov     rcx, 0x2C6C656E72656B20       ; " kernel,"
    cmp     rax, rcx
    jne     .readv_bad
    jmp     .readv_ok
.readv_bad:
    exit_now 0x1D
.readv_ok:

    mov     eax, SYS_LSEEK
    mov     rdi, [fd_motd]
    xor     esi, esi
    xor     edx, edx
    syscall
    expect  0, 0x1E
    mov     eax, SYS_PREAD64
    mov     rdi, [fd_motd]
    lea     rsi, [io_buf + 32]
    mov     edx, 8
    mov     r10d, 8
    syscall
    expect  8, 0x1F
    mov     rax, [io_buf + 32]
    mov     rcx, 0x2C6C656E72656B20
    cmp     rax, rcx
    jne     .pread_bad
    mov     eax, SYS_READ
    mov     rdi, [fd_motd]
    lea     rsi, [io_buf + 48]
    mov     edx, 8
    syscall
    expect  8, 0x20                        ; pread64 did not move the offset
    mov     rax, [io_buf + 48]
    mov     rcx, 0x612073692053464F
    cmp     rax, rcx
    jne     .pread_bad
    jmp     .pread_ok
.pread_bad:
    exit_now 0x21
.pread_ok:

    mov     eax, SYS_DUP
    mov     rdi, [fd_motd]
    syscall
    expect  2, 0x22
    mov     [fd_dup], rax
    mov     eax, SYS_DUP2
    mov     rdi, [fd_motd]
    mov     esi, 7
    syscall
    expect  7, 0x23
    mov     eax, SYS_DUP2
    mov     edi, 7
    mov     esi, 7
    syscall
    expect  7, 0x24
    mov     eax, SYS_DUP2
    mov     edi, 99
    mov     esi, 8
    syscall
    expect  L_EBADF, 0x25

    mov     eax, SYS_FCNTL
    mov     rdi, [fd_motd]
    mov     esi, 1                        ; F_GETFD
    xor     edx, edx
    syscall
    expect  0, 0x26
    mov     eax, SYS_FCNTL
    mov     rdi, [fd_motd]
    mov     esi, 2                        ; F_SETFD
    mov     edx, 1
    syscall
    expect  0, 0x27
    mov     eax, SYS_FCNTL
    mov     rdi, [fd_motd]
    mov     esi, 1
    xor     edx, edx
    syscall
    expect  1, 0x28
    mov     eax, SYS_FCNTL
    mov     rdi, [fd_motd]
    mov     esi, 1030                     ; F_DUPFD_CLOEXEC
    xor     edx, edx
    syscall
    expect  3, 0x29
    mov     [fd_fdup], rax
    mov     eax, SYS_FCNTL
    mov     rdi, [fd_fdup]
    mov     esi, 1
    xor     edx, edx
    syscall
    expect  1, 0x2A
    mov     eax, SYS_FCNTL
    mov     rdi, [fd_motd]
    xor     esi, esi                      ; F_DUPFD
    mov     edx, 5
    syscall
    expect  L_EINVAL, 0x2B
    mov     eax, SYS_FCNTL
    mov     edi, 4                        ; the refused slot must be free again
    mov     esi, 1
    xor     edx, edx
    syscall
    expect  L_EBADF, 0x2C

; dup copies the offset at the moment of the copy, then the two move apart.
    mov     eax, SYS_READ
    mov     rdi, [fd_dup]
    lea     rsi, [io_buf]
    mov     edx, 8
    syscall
    expect  8, 0x2D
    mov     rax, [io_buf]
    mov     rcx, 0x2C6C656E72656B20
    cmp     rax, rcx
    jne     .dup_bad
    mov     eax, SYS_READ
    mov     rdi, [fd_motd]
    lea     rsi, [io_buf]
    mov     edx, 2
    syscall
    expect  2, 0x2E
    movzx   eax, word [io_buf]
    expect  0x6B20, 0x2F                  ; " k"
    jmp     .dup_ok
.dup_bad:
    exit_now 0x30
.dup_ok:

; --- the writable file: writev, read, pwrite64 --------------------------------
    mov     eax, SYS_OPENAT
    mov     rdi, AT_FDCWD
    lea     rsi, [path_hello]
    mov     edx, O_RDWR
    xor     r10d, r10d
    syscall
    test    rax, rax
    jg      .hello_ok
    exit_now 0x31
.hello_ok:
    mov     [fd_hello], rax
    mov     eax, SYS_LSEEK
    mov     rdi, [fd_hello]
    xor     esi, esi
    xor     edx, edx
    syscall
    expect  0, 0x32
    lea     rax, [text_a]
    mov     [iov], rax
    mov     qword [iov + 8], 5
    lea     rax, [text_b]
    mov     [iov + 16], rax
    mov     qword [iov + 24], 5
    mov     eax, SYS_WRITEV
    mov     rdi, [fd_hello]
    lea     rsi, [iov]
    mov     edx, 2
    syscall
    expect  10, 0x33
    mov     eax, SYS_LSEEK
    mov     rdi, [fd_hello]
    xor     esi, esi
    xor     edx, edx
    syscall
    expect  0, 0x34
    mov     eax, SYS_READ
    mov     rdi, [fd_hello]
    lea     rsi, [io_buf]
    mov     edx, 64
    syscall
    ; fs_self_test left "hello from ring 3\n" (18 bytes) in /hello.txt. A write over
    ; the first ten bytes must not truncate the tail.
    expect  18, 0x35
    mov     rax, [io_buf]
    mov     rcx, 0x62612078756E696C       ; "linux ab"
    cmp     rax, rcx
    jne     .hello_bad
    movzx   eax, word [io_buf + 8]
    expect  0x0A69, 0x36                  ; "i\n"
    mov     rax, [io_buf + 10]
    mov     rcx, 0x0A3320676E697220       ; " ring 3\n"
    cmp     rax, rcx
    jne     .hello_bad
    jmp     .hello_write_ok
.hello_bad:
    exit_now 0x37
.hello_write_ok:
    mov     eax, SYS_PWRITE64
    mov     rdi, [fd_hello]
    lea     rsi, [text_x]
    mov     edx, 1
    xor     r10d, r10d
    syscall
    expect  1, 0x38
    mov     eax, SYS_LSEEK
    mov     rdi, [fd_hello]
    xor     esi, esi
    xor     edx, edx
    syscall
    expect  0, 0x39
    mov     eax, SYS_READ
    mov     rdi, [fd_hello]
    lea     rsi, [io_buf]
    mov     edx, 10
    syscall
    expect  10, 0x3A
    mov     rax, [io_buf]
    mov     rcx, 0x62612078756E6958       ; "Xinux ab"
    cmp     rax, rcx
    jne     .pwrite_bad
    movzx   eax, word [io_buf + 8]
    expect  0x0A69, 0x3B
    jmp     .pwrite_ok
.pwrite_bad:
    exit_now 0x3C
.pwrite_ok:

; --- close and the negative descriptor paths ----------------------------------
    mov     rdi, [fd_hello]
    mov     eax, SYS_CLOSE
    syscall
    expect  0, 0x3D
    mov     rdi, [fd_motd]
    mov     eax, SYS_CLOSE
    syscall
    expect  0, 0x3E
    mov     rdi, [fd_dup]
    mov     eax, SYS_CLOSE
    syscall
    expect  0, 0x3F
    mov     rdi, [fd_fdup]
    mov     eax, SYS_CLOSE
    syscall
    expect  0, 0x40
    mov     edi, 7
    mov     eax, SYS_CLOSE
    syscall
    expect  0, 0x41

    mov     eax, SYS_READ
    mov     rdi, [fd_motd]
    lea     rsi, [io_buf]
    mov     edx, 1
    syscall
    expect  L_EBADF, 0x42
    mov     eax, SYS_FSTAT
    mov     rdi, [fd_motd]
    lea     rsi, [stat_buf]
    syscall
    expect  L_EBADF, 0x43
    mov     eax, SYS_LSEEK
    mov     rdi, [fd_motd]
    xor     esi, esi
    xor     edx, edx
    syscall
    expect  L_EBADF, 0x44
    mov     eax, SYS_DUP
    mov     rdi, [fd_motd]
    syscall
    expect  L_EBADF, 0x45
    mov     eax, SYS_DUP2
    mov     rdi, [fd_motd]
    mov     esi, 8
    syscall
    expect  L_EBADF, 0x46
    mov     eax, SYS_FCNTL
    mov     rdi, [fd_motd]
    mov     esi, 1
    xor     edx, edx
    syscall
    expect  L_EBADF, 0x47

    mov     eax, SYS_OPENAT
    mov     rdi, AT_FDCWD
    lea     rsi, [path_motd]
    mov     edx, 0x1000                   ; not a flag this kernel knows
    xor     r10d, r10d
    syscall
    expect  L_EINVAL, 0x48
    mov     eax, SYS_OPENAT
    xor     edi, edi                      ; only AT_FDCWD is accepted
    lea     rsi, [path_motd]
    xor     edx, edx
    xor     r10d, r10d
    syscall
    expect  L_EINVAL, 0x49
    mov     eax, SYS_OPENAT
    mov     rdi, AT_FDCWD
    mov     esi, 0x70000000               ; a kernel pointer is not a path
    xor     edx, edx
    xor     r10d, r10d
    syscall
    expect  L_EFAULT, 0x4A
    mov     eax, SYS_OPENAT
    mov     rdi, AT_FDCWD
    lea     rsi, [path_missing]
    xor     edx, edx
    xor     r10d, r10d
    syscall
    expect  L_ENOENT, 0x4B
    mov     eax, SYS_READV
    mov     edi, 1
    lea     rsi, [iov]
    xor     edx, edx                      ; no vectors
    syscall
    expect  L_EINVAL, 0x4C
    mov     eax, SYS_WRITEV
    mov     edi, 1
    mov     esi, 0x70000000               ; a kernel pointer is not an iovec array
    mov     edx, 1
    syscall
    expect  L_EFAULT, 0x4D

; --- rt_sigaction: install, query, refusals -----------------------------------
    lea     rax, [handler_siginfo]
    mov     [sigact], rax
    mov     qword [sigact + 8], SA_RESTORER | SA_SIGINFO
    lea     rax, [restorer]
    mov     [sigact + 16], rax
    mov     qword [sigact + 24], 0
    mov     eax, SYS_RT_SIGACTION
    mov     edi, 10
    lea     rsi, [sigact]
    lea     rdx, [sigold]
    mov     r10d, 8
    syscall
    expect  0, 0x4E
    expect_mem sigold, 0, 0x4F            ; the old action was default
    mov     eax, SYS_RT_SIGACTION
    mov     edi, 10
    xor     esi, esi                      ; act == 0 queries
    lea     rdx, [sigold]
    mov     r10d, 8
    syscall
    expect  0, 0x50
    mov     rax, [sigold]
    lea     rcx, [handler_siginfo]
    cmp     rax, rcx
    jne     .action_bad
    mov     rax, [sigold + 8]
    mov     rcx, SA_RESTORER | SA_SIGINFO
    cmp     rax, rcx
    jne     .action_bad
    mov     rax, [sigold + 16]
    lea     rcx, [restorer]
    cmp     rax, rcx
    jne     .action_bad
    mov     rax, [sigold + 24]
    test    rax, rax
    jne     .action_bad
    jmp     .action_ok
.action_bad:
    exit_now 0x51
.action_ok:
    mov     eax, SYS_RT_SIGACTION
    xor     edi, edi                      ; signal 0
    xor     esi, esi
    xor     edx, edx
    mov     r10d, 8
    syscall
    expect  L_EINVAL, 0x52
    mov     eax, SYS_RT_SIGACTION
    mov     edi, 65
    xor     esi, esi
    xor     edx, edx
    mov     r10d, 8
    syscall
    expect  L_EINVAL, 0x53
    mov     eax, SYS_RT_SIGACTION
    mov     edi, 9                        ; SIGKILL cannot be caught
    xor     esi, esi
    xor     edx, edx
    mov     r10d, 8
    syscall
    expect  L_EINVAL, 0x54
    mov     eax, SYS_RT_SIGACTION
    mov     edi, 19                       ; SIGSTOP cannot be caught
    xor     esi, esi
    xor     edx, edx
    mov     r10d, 8
    syscall
    expect  L_EINVAL, 0x55
    mov     eax, SYS_RT_SIGACTION
    mov     edi, 10
    xor     esi, esi
    xor     edx, edx
    mov     r10d, 4                       ; sigsetsize must be 8
    syscall
    expect  L_EINVAL, 0x56

    lea     rax, [sigact]
    mov     qword [rax], 2                ; handler 2 is neither DFL, IGN nor a code address
    mov     qword [rax + 8], SA_RESTORER
    lea     rcx, [restorer]
    mov     [rax + 16], rcx
    mov     qword [rax + 24], 0
    mov     eax, SYS_RT_SIGACTION
    mov     edi, 10
    lea     rsi, [sigact]
    xor     edx, edx
    mov     r10d, 8
    syscall
    expect  L_EINVAL, 0x57

    lea     rax, [sigact]
    lea     rcx, [handler_siginfo]
    mov     [rax], rcx
    mov     qword [rax + 8], SA_RESTORER | SA_SIGINFO
    mov     qword [rax + 16], 0           ; SA_RESTORER without a restorer
    mov     qword [rax + 24], 0
    mov     eax, SYS_RT_SIGACTION
    mov     edi, 10
    lea     rsi, [sigact]
    xor     edx, edx
    mov     r10d, 8
    syscall
    expect  L_EINVAL, 0x58

    lea     rax, [sigact]
    mov     qword [rax + 16], 0
    lea     rcx, [restorer]
    mov     [rax + 16], rcx
    mov     qword [rax + 8], 0x14000004   ; includes SA_RESTART, not supported
    mov     eax, SYS_RT_SIGACTION
    mov     edi, 10
    lea     rsi, [sigact]
    xor     edx, edx
    mov     r10d, 8
    syscall
    expect  L_EINVAL, 0x59

    lea     rax, [sigact]
    mov     qword [rax], 0x1000           ; handler outside the code window
    mov     qword [rax + 8], SA_RESTORER
    lea     rcx, [restorer]
    mov     [rax + 16], rcx
    mov     eax, SYS_RT_SIGACTION
    mov     edi, 10
    lea     rsi, [sigact]
    xor     edx, edx
    mov     r10d, 8
    syscall
    expect  L_EINVAL, 0x5A

    lea     rax, [sigact]
    lea     rcx, [handler_siginfo]
    mov     [rax], rcx
    mov     qword [rax + 8], SA_RESTORER | SA_SIGINFO
    mov     qword [rax + 16], 0x1000      ; restorer outside the code window
    mov     eax, SYS_RT_SIGACTION
    mov     edi, 10
    lea     rsi, [sigact]
    xor     edx, edx
    mov     r10d, 8
    syscall
    expect  L_EINVAL, 0x5B

    mov     eax, SYS_RT_SIGACTION
    mov     edi, 10
    xor     esi, esi
    mov     edx, 0x70000000               ; oldact in kernel memory
    mov     r10d, 8
    syscall
    expect  L_EFAULT, 0x5C
    mov     eax, SYS_RT_SIGACTION
    mov     edi, 10
    mov     esi, 0x70000000               ; act in kernel memory
    xor     edx, edx
    mov     r10d, 8
    syscall
    expect  L_EFAULT, 0x5D

; Install the real SIGUSR1 action again, since the refusals left it as it was.
    lea     rax, [handler_siginfo]
    mov     [sigact], rax
    mov     qword [sigact + 8], SA_RESTORER | SA_SIGINFO
    lea     rax, [restorer]
    mov     [sigact + 16], rax
    mov     qword [sigact + 24], 0

; --- SA_SIGINFO delivery, register restore, and the frame ----------------------
    mov     qword [siginfo_count], 0
    mov     qword [h_rax], 0xDEAD
    mov     qword [h_rsi], 0
    mov     qword [h_si_signo], 0xDEAD
    mov     qword [h_si_addr], 0xDEAD
    mov     qword [h_oldmask], 0xDEAD
    mov     qword [h_inmask], 0xDEAD
    mov     rbx, 0x1111111111111111
    mov     rbp, 0x2222222222222222
    mov     r12, 0x3333333333333333
    mov     r13, 0x4444444444444444
    mov     r14, 0x5555555555555555
    mov     r15, 0x6666666666666666
    mov     rax, 0x7777777777777777
    push    rax
    mov     eax, SYS_KILL
    mov     rdi, [pid_slot]
    mov     esi, 10
    syscall
    expect  0, 0x5E
    pop     rdx
    mov     rcx, 0x7777777777777777
    cmp     rdx, rcx
    je      .stack_ok
    exit_now 0x5F
.stack_ok:
    mov     rcx, 0x1111111111111111
    cmp     rbx, rcx
    jne     .canary_bad
    mov     rcx, 0x2222222222222222
    cmp     rbp, rcx
    jne     .canary_bad
    mov     rcx, 0x3333333333333333
    cmp     r12, rcx
    jne     .canary_bad
    mov     rcx, 0x4444444444444444
    cmp     r13, rcx
    jne     .canary_bad
    mov     rcx, 0x5555555555555555
    cmp     r14, rcx
    jne     .canary_bad
    mov     rcx, 0x6666666666666666
    cmp     r15, rcx
    jne     .canary_bad
    jmp     .canary_ok
.canary_bad:
    exit_now 0x60
.canary_ok:
    expect_mem siginfo_count, 1, 0x61
    expect_mem h_rdi, 10, 0x62
    expect_mem h_rax, 0, 0x63
    expect_mem h_rbx, 0, 0x64
    expect_mem h_r12, 0, 0x65
    mov     rax, [h_rsi]
    test    rax, rax
    jz      .siginfo_ptr_bad
    mov     rax, [h_rdx]
    test    rax, rax
    jz      .siginfo_ptr_bad
    jmp     .siginfo_ptr_ok
.siginfo_ptr_bad:
    exit_now 0x66
.siginfo_ptr_ok:
    expect_mem h_oldmask, 0, 0x67
    expect_mem h_si_signo, 10, 0x68       ; si_signo 10, si_errno 0
    expect_mem h_si_code, 0, 0x69
    expect_mem h_si_addr, 0, 0x6A
    expect_mem h_inmask, 0x200, 0x6B      ; the handled signal is blocked inside
    mov     eax, SYS_RT_SIGPROCMASK
    xor     edi, edi
    xor     esi, esi
    lea     rdx, [oldset]
    mov     r10d, 8
    syscall
    expect  0, 0x6C
    expect_mem oldset, 0, 0x6D            ; and restored after sigreturn

; --- a non-SA_SIGINFO handler and a masked signal waiting for sigreturn --------
    lea     rax, [handler_basic]
    mov     [sigact], rax
    mov     qword [sigact + 8], SA_RESTORER
    lea     rax, [restorer]
    mov     [sigact + 16], rax
    mov     qword [sigact + 24], 0x200    ; SIGUSR1 blocked while SIGUSR2 runs
    mov     eax, SYS_RT_SIGACTION
    mov     edi, 12
    lea     rsi, [sigact]
    xor     edx, edx
    mov     r10d, 8
    syscall
    expect  0, 0x6E

    mov     qword [basic_count], 0
    mov     qword [siginfo_count], 0
    mov     qword [b_rsi], 0xDEAD
    mov     qword [b_rdx], 0xDEAD
    mov     qword [b_rax], 0xDEAD
    mov     qword [b_kill_result], 0xDEAD
    mov     eax, SYS_KILL
    mov     rdi, [pid_slot]
    mov     esi, 12
    syscall
    expect  0, 0x6F
    expect_mem basic_count, 1, 0x70
    expect_mem siginfo_count, 1, 0x71      ; SIGUSR1 delivered after sigreturn
    expect_mem b_rdi, 12, 0x72
    expect_mem b_rsi, 0, 0x73              ; no SA_SIGINFO: pointers are zero
    expect_mem b_rdx, 0, 0x74
    expect_mem b_rax, 0, 0x75
    expect_mem b_inmask, 0xA00, 0x76       ; action mask | signal's own bit
    expect_mem b_kill_result, 0, 0x77
    expect_mem h_rdi, 10, 0x78
    expect_mem h_oldmask, 0, 0x79
    expect_mem h_inmask, 0x200, 0x7A

; --- SIG_IGN and default-ignore signals ---------------------------------------
    lea     rax, [sigact]
    mov     qword [rax], 1                ; SIG_IGN
    mov     qword [rax + 8], 0
    mov     qword [rax + 16], 0
    mov     qword [rax + 24], 0
    mov     eax, SYS_RT_SIGACTION
    mov     edi, 10
    lea     rsi, [sigact]
    xor     edx, edx
    mov     r10d, 8
    syscall
    expect  0, 0x7B
    mov     qword [siginfo_count], 0
    mov     eax, SYS_KILL
    mov     rdi, [pid_slot]
    mov     esi, 10
    syscall
    expect  0, 0x7C
    expect_mem siginfo_count, 0, 0x7D
    lea     rax, [handler_siginfo]
    mov     [sigact], rax
    mov     qword [sigact + 8], SA_RESTORER | SA_SIGINFO
    lea     rax, [restorer]
    mov     [sigact + 16], rax
    mov     qword [sigact + 24], 0
    mov     eax, SYS_RT_SIGACTION
    mov     edi, 10
    lea     rsi, [sigact]
    xor     edx, edx
    mov     r10d, 8
    syscall
    expect  0, 0x7E
    mov     eax, SYS_GETPID
    syscall
    expect_mem siginfo_count, 0, 0x7F      ; the ignored signal did not stay pending

    mov     eax, SYS_KILL
    mov     rdi, [pid_slot]
    mov     esi, 17                        ; SIGCHLD: default action is ignore
    syscall
    expect  0, 0x80
    mov     eax, SYS_GETPID
    syscall

; --- blocking, coalescing, and the two unblockable bits -----------------------
    mov     qword [siginfo_count], 0
    mov     qword [sigset], 0x200
    mov     eax, SYS_RT_SIGPROCMASK
    mov     edi, SIG_BLOCK
    lea     rsi, [sigset]
    lea     rdx, [oldset]
    mov     r10d, 8
    syscall
    expect  0, 0x81
    expect_mem oldset, 0, 0x82
    mov     eax, SYS_KILL
    mov     rdi, [pid_slot]
    mov     esi, 10
    syscall
    expect  0, 0x83
    mov     eax, SYS_KILL
    mov     rdi, [pid_slot]
    mov     esi, 10
    syscall
    expect  0, 0x84
    expect_mem siginfo_count, 0, 0x85      ; blocked: delivered nowhere yet
    mov     eax, SYS_RT_SIGPROCMASK
    xor     edi, edi
    xor     esi, esi
    lea     rdx, [oldset]
    mov     r10d, 8
    syscall
    expect  0, 0x86
    expect_mem oldset, 0x200, 0x87
    mov     eax, SYS_RT_SIGPROCMASK
    mov     edi, SIG_UNBLOCK
    lea     rsi, [sigset]
    xor     edx, edx
    mov     r10d, 8
    syscall
    expect  0, 0x88
    expect_mem siginfo_count, 1, 0x89      ; two raises coalesced into one delivery
    mov     eax, SYS_RT_SIGPROCMASK
    xor     edi, edi
    xor     esi, esi
    lea     rdx, [oldset]
    mov     r10d, 8
    syscall
    expect  0, 0x8A
    expect_mem oldset, 0, 0x8B

    mov     qword [sigset], 0x40300        ; SIGKILL, SIGSTOP and SIGUSR1
    mov     eax, SYS_RT_SIGPROCMASK
    mov     edi, SIG_SETMASK
    lea     rsi, [sigset]
    lea     rdx, [oldset]
    mov     r10d, 8
    syscall
    expect  0, 0x8C
    expect_mem oldset, 0, 0x8D
    mov     eax, SYS_RT_SIGPROCMASK
    xor     edi, edi
    xor     esi, esi
    lea     rdx, [oldset]
    mov     r10d, 8
    syscall
    expect  0, 0x8E
    expect_mem oldset, 0x200, 0x8F         ; only SIGUSR1 survived the mask
    mov     qword [sigset], 0
    mov     eax, SYS_RT_SIGPROCMASK
    mov     edi, SIG_SETMASK
    lea     rsi, [sigset]
    xor     edx, edx
    mov     r10d, 8
    syscall
    expect  0, 0x90

    mov     eax, SYS_RT_SIGPROCMASK
    mov     edi, 3                         ; not one of the three how values
    xor     esi, esi
    xor     edx, edx
    mov     r10d, 8
    syscall
    expect  L_EINVAL, 0x91
    mov     eax, SYS_RT_SIGPROCMASK
    xor     edi, edi
    xor     esi, esi
    xor     edx, edx
    mov     r10d, 4
    syscall
    expect  L_EINVAL, 0x92
    mov     eax, SYS_RT_SIGPROCMASK
    mov     edi, SIG_BLOCK
    mov     esi, 0x70000000
    xor     edx, edx
    mov     r10d, 8
    syscall
    expect  L_EFAULT, 0x93
    mov     eax, SYS_RT_SIGPROCMASK
    xor     edi, edi
    xor     esi, esi
    mov     edx, 0x70000000
    mov     r10d, 8
    syscall
    expect  L_EFAULT, 0x94

; --- kill and tgkill: probes and refusals -------------------------------------
    mov     eax, SYS_KILL
    mov     rdi, [pid_slot]
    xor     esi, esi
    syscall
    expect  0, 0x95
    mov     eax, SYS_KILL
    mov     edi, 999999
    xor     esi, esi
    syscall
    expect  L_ESRCH, 0x96
    mov     eax, SYS_KILL
    xor     edi, edi
    mov     esi, 15
    syscall
    expect  L_EINVAL, 0x97
    mov     eax, SYS_KILL
    mov     rdi, -1
    xor     esi, esi
    syscall
    expect  L_EINVAL, 0x98
    mov     eax, SYS_KILL
    mov     rdi, [pid_slot]
    mov     esi, 65
    syscall
    expect  L_EINVAL, 0x99
    mov     eax, SYS_TGKILL
    mov     rdi, [pid_slot]
    mov     rsi, [pid_slot]
    xor     edx, edx
    syscall
    expect  0, 0x9A
    mov     eax, SYS_TGKILL
    mov     rdi, [pid_slot]
    mov     rsi, [pid_slot]
    inc     rsi
    xor     edx, edx
    syscall
    expect  L_ESRCH, 0x9B
    mov     eax, SYS_TGKILL
    xor     edi, edi
    mov     rsi, [pid_slot]
    xor     edx, edx
    syscall
    expect  L_ESRCH, 0x9C
    mov     eax, SYS_TGKILL
    mov     rdi, [pid_slot]
    mov     rsi, [pid_slot]
    mov     edx, 65
    syscall
    expect  L_EINVAL, 0x9D
    mov     qword [siginfo_count], 0
    mov     eax, SYS_TGKILL
    mov     rdi, [pid_slot]
    mov     rsi, [pid_slot]
    mov     edx, 10
    syscall
    expect  0, 0x9E
    expect_mem siginfo_count, 1, 0x9F
    expect_mem h_rdi, 10, 0xA0

; --- fork: default SIGTERM terminates the child with wait status 15 -----------
    mov     eax, SYS_FORK
    syscall
    test    rax, rax
    jz      .child_term
    js      .fork_fail
    mov     [fork_pid], rax
    mov     eax, SYS_WAIT4
    mov     rdi, [fork_pid]
    lea     rsi, [wait_status]
    xor     edx, edx
    xor     r10d, r10d
    syscall
    cmp     rax, [fork_pid]
    jne     .wait_fail
    mov     eax, [wait_status]
    expect  15, 0xA1
    jmp     .after_term

.child_term:
    mov     eax, SYS_GETPID
    syscall
    mov     rdi, rax
    mov     esi, 15
    mov     eax, SYS_KILL
    syscall
    exit_now 0xA2                          ; a delivered default SIGTERM must not return

.after_term:
; --- fork: a caught SIGSEGV runs handler_segv and exits 77 --------------------
    mov     eax, SYS_FORK
    syscall
    test    rax, rax
    jz      .child_segv
    js      .fork_fail
    mov     [fork_pid], rax
    mov     eax, SYS_WAIT4
    mov     rdi, [fork_pid]
    lea     rsi, [wait_status]
    xor     edx, edx
    xor     r10d, r10d
    syscall
    cmp     rax, [fork_pid]
    jne     .wait_fail
    mov     eax, [wait_status]
    expect  0x4D00, 0xA3                   ; exit status 77 shifted into bits 8..15
    jmp     .after_segv_caught

.child_segv:
    lea     rax, [handler_segv]
    mov     [sigact], rax
    mov     qword [sigact + 8], SA_RESTORER | SA_SIGINFO
    lea     rax, [restorer]
    mov     [sigact + 16], rax
    mov     qword [sigact + 24], 0
    mov     eax, SYS_RT_SIGACTION
    mov     edi, 11
    lea     rsi, [sigact]
    xor     edx, edx
    mov     r10d, 8
    syscall
    test    rax, rax
    jz      .segv_armed
    exit_now 0xA4
.segv_armed:
    mov     rax, 0x12345000
    mov     rcx, [rax]                     ; fault; handler_segv exits 77 or 78
    exit_now 0xA5

.after_segv_caught:
; --- fork: an uncaught SIGSEGV dies with wait status 11 -----------------------
    mov     eax, SYS_FORK
    syscall
    test    rax, rax
    jz      .child_segv_uncaught
    js      .fork_fail
    mov     [fork_pid], rax
    mov     eax, SYS_WAIT4
    mov     rdi, [fork_pid]
    lea     rsi, [wait_status]
    xor     edx, edx
    xor     r10d, r10d
    syscall
    cmp     rax, [fork_pid]
    jne     .wait_fail
    mov     eax, [wait_status]
    expect  11, 0xA6
    jmp     .after_segv_uncaught

.child_segv_uncaught:
    mov     rax, 0x12345000
    mov     rcx, [rax]
    exit_now 0xA7

.after_segv_uncaught:
; --- fork: dispositions and mask are inherited, pending is not ----------------
    mov     qword [siginfo_count], 0
    mov     qword [sigset], 0x200
    mov     eax, SYS_RT_SIGPROCMASK
    mov     edi, SIG_BLOCK
    lea     rsi, [sigset]
    xor     edx, edx
    mov     r10d, 8
    syscall
    expect  0, 0xA8
    mov     eax, SYS_KILL
    mov     rdi, [pid_slot]
    mov     esi, 10
    syscall
    expect  0, 0xA9
    expect_mem siginfo_count, 0, 0xAA
    mov     eax, SYS_FORK
    syscall
    test    rax, rax
    jz      .child_inherit
    js      .fork_fail
    mov     [fork_pid], rax
    mov     eax, SYS_WAIT4
    mov     rdi, [fork_pid]
    lea     rsi, [wait_status]
    xor     edx, edx
    xor     r10d, r10d
    syscall
    cmp     rax, [fork_pid]
    jne     .wait_fail
    mov     eax, [wait_status]
    expect  0, 0xAB                        ; child passed its checks and exited 0
    ; The parent still has its blocked pending signal; unblocking delivers it once.
    mov     eax, SYS_RT_SIGPROCMASK
    mov     edi, SIG_UNBLOCK
    lea     rsi, [sigset]
    xor     edx, edx
    mov     r10d, 8
    syscall
    expect  0, 0xAC
    expect_mem siginfo_count, 1, 0xAD
    jmp     .after_inherit

.child_inherit:
    mov     eax, SYS_RT_SIGACTION
    mov     edi, 10
    xor     esi, esi
    lea     rdx, [sigold]
    mov     r10d, 8
    syscall
    test    rax, rax
    jz      .inherit_q_ok
    exit_now 0xAE
.inherit_q_ok:
    mov     rax, [sigold]
    lea     rcx, [handler_siginfo]
    cmp     rax, rcx
    jne     .inherit_bad
    mov     rax, [sigold + 8]
    mov     rcx, SA_RESTORER | SA_SIGINFO
    cmp     rax, rcx
    jne     .inherit_bad
    mov     eax, SYS_RT_SIGPROCMASK
    xor     edi, edi
    xor     esi, esi
    lea     rdx, [oldset]
    mov     r10d, 8
    syscall
    test    rax, rax
    jnz     .inherit_bad
    cmp     qword [oldset], 0x200
    jne     .inherit_bad
    mov     qword [siginfo_count], 0
    mov     eax, SYS_RT_SIGPROCMASK
    mov     edi, SIG_UNBLOCK
    lea     rsi, [sigset]
    xor     edx, edx
    mov     r10d, 8
    syscall
    test    rax, rax
    jnz     .inherit_bad
    cmp     qword [siginfo_count], 0       ; the parent's pending bit did not cross
    jne     .inherit_bad
    exit_now 0
.inherit_bad:
    exit_now 0xAF

.after_inherit:
; --- fork: a restorer that moves rsp makes rt_sigreturn refuse the frame ------
    mov     eax, SYS_FORK
    syscall
    test    rax, rax
    jz      .child_bad_restorer
    js      .fork_fail
    mov     [fork_pid], rax
    mov     eax, SYS_WAIT4
    mov     rdi, [fork_pid]
    lea     rsi, [wait_status]
    xor     edx, edx
    xor     r10d, r10d
    syscall
    cmp     rax, [fork_pid]
    jne     .wait_fail
    mov     eax, [wait_status]
    expect  11, 0xB0
    jmp     .after_bad_restorer

.child_bad_restorer:
    lea     rax, [handler_siginfo]
    mov     [sigact], rax
    mov     qword [sigact + 8], SA_RESTORER | SA_SIGINFO
    lea     rax, [bad_restorer]
    mov     [sigact + 16], rax
    mov     qword [sigact + 24], 0
    mov     eax, SYS_RT_SIGACTION
    mov     edi, 10
    lea     rsi, [sigact]
    xor     edx, edx
    mov     r10d, 8
    syscall
    test    rax, rax
    jnz     .bad_restorer_fail
    mov     eax, SYS_GETPID
    syscall
    mov     rdi, rax
    mov     esi, 10
    mov     eax, SYS_KILL
    syscall
    exit_now 0xB1
.bad_restorer_fail:
    exit_now 0xB2

.after_bad_restorer:
; --- fork: SIGKILL cannot be blocked and terminates with status 9 -------------
    mov     eax, SYS_FORK
    syscall
    test    rax, rax
    jz      .child_kill
    js      .fork_fail
    mov     [fork_pid], rax
    mov     eax, SYS_WAIT4
    mov     rdi, [fork_pid]
    lea     rsi, [wait_status]
    xor     edx, edx
    xor     r10d, r10d
    syscall
    cmp     rax, [fork_pid]
    jne     .wait_fail
    mov     eax, [wait_status]
    expect  9, 0xB3
    jmp     .all_done

.child_kill:
    mov     qword [sigset], 0x100          ; try to block SIGKILL
    mov     eax, SYS_RT_SIGPROCMASK
    mov     edi, SIG_SETMASK
    lea     rsi, [sigset]
    xor     edx, edx
    mov     r10d, 8
    syscall
    test    rax, rax
    jnz     .kill_fail
    mov     eax, SYS_GETPID
    syscall
    mov     rdi, rax
    mov     esi, 9
    mov     eax, SYS_KILL
    syscall
    exit_now 0xB4
.kill_fail:
    exit_now 0xB5

.fork_fail:
    exit_now 0xB6
.wait_fail:
    exit_now 0xB7
.all_done:
    exit_now 0

; --- handlers ----------------------------------------------------------------
; SA_SIGINFO handler: records what the kernel promised, and returns through the restorer.
handler_siginfo:
    mov     [h_rax], rax
    mov     [h_rbx], rbx
    mov     [h_r12], r12
    mov     [h_rdi], rdi
    mov     [h_rsi], rsi
    mov     [h_rdx], rdx
    mov     rax, [rsi]                     ; si_signo (u32), si_errno (u32)
    mov     [h_si_signo], rax
    mov     rax, [rsi + 8]                 ; si_code (u32), padding
    mov     [h_si_code], rax
    mov     rax, [rsi + 16]                ; si_addr
    mov     [h_si_addr], rax
    mov     rax, [rdx]                     ; interrupted mask
    mov     [h_oldmask], rax
    inc     qword [siginfo_count]
    mov     eax, SYS_RT_SIGPROCMASK
    xor     edi, edi
    xor     esi, esi
    lea     rdx, [h_inmask]
    mov     r10d, 8
    syscall
    ret

; Non-SA_SIGINFO handler: rsi/rdx must be zero, and it raises SIGUSR1 while the action mask
; blocks it, so the pending signal is delivered only after rt_sigreturn restores the mask.
handler_basic:
    mov     [b_rdi], rdi
    mov     [b_rsi], rsi
    mov     [b_rdx], rdx
    mov     [b_rax], rax
    inc     qword [basic_count]
    mov     eax, SYS_RT_SIGPROCMASK
    xor     edi, edi
    xor     esi, esi
    lea     rdx, [b_inmask]
    mov     r10d, 8
    syscall
    mov     eax, SYS_KILL
    mov     rdi, [pid_slot]                ; own pid in the child? this is the parent's
    mov     esi, 10
    syscall
    mov     [b_kill_result], rax
    ret

; A fault signal's handler: checks the siginfo it was handed and exits 77 (or 78).
handler_segv:
    cmp     rdi, 11
    jne     .bad
    test    rsi, rsi
    jz      .bad
    mov     eax, [rsi]                     ; si_signo
    cmp     eax, 11
    jne     .bad
    mov     rax, [rsi + 16]                ; si_addr
    mov     rcx, 0x12345000
    cmp     rax, rcx
    jne     .bad
    exit_now 77
.bad:
    exit_now 78

restorer:
    mov     eax, SYS_RT_SIGRETURN
    syscall
    ud2

bad_restorer:
    add     rsp, 8                         ; shift the frame: rt_sigreturn must refuse it
    mov     eax, SYS_RT_SIGRETURN
    syscall
    ud2

section .rodata
path_motd:      db "/motd", 0
path_hello:     db "/hello.txt", 0
path_missing:   db "/nothing-here", 0
text_a:         db "linux"
text_b:         db " abi", 0x0A
text_x:         db "X"

section .bss
align 8
pid_slot:       resq 1
fd_motd:        resq 1
fd_dup:         resq 1
fd_fdup:        resq 1
fd_hello:       resq 1
brk_base:       resq 1
map_base:       resq 1
fork_pid:       resq 1
sigset:         resq 1
oldset:         resq 1
siginfo_count:  resq 1
basic_count:    resq 1
h_rax:          resq 1
h_rbx:          resq 1
h_r12:          resq 1
h_rdi:          resq 1
h_rsi:          resq 1
h_rdx:          resq 1
h_si_signo:     resq 1
h_si_code:      resq 1
h_si_addr:      resq 1
h_oldmask:      resq 1
h_inmask:       resq 1
b_rdi:          resq 1
b_rsi:          resq 1
b_rdx:          resq 1
b_rax:          resq 1
b_inmask:       resq 1
b_kill_result:  resq 1
wait_status:    resd 2
timespec:       resq 2
timeval:        resq 2
timezone:       resq 1
stat_buf:       resb 144
uts:            resb 392
io_buf:         resb 128
iov:            resb 32
sigact:         resb 32
sigold:         resb 32
