; user/fs.asm — the file calls, from ring 3.
;
; Every check here is something a program can see and the kernel cannot prove on its
; own: that a name selects a file, that the bytes come back, that a handle owns its
; offset, that a read-only entry refuses to change, and that the limits are refusals
; rather than truncations.
;
; Layout comes from user/linker.ld: code at 0x400000, data at 0x600000.
;
; One convention keeps this readable: after every read the byte past the last one is
; set to zero, so a text comparison is `streq` and not a length-and-bytes loop.

BITS 64
default rel

%define SYS_PROC_EXIT    0x0001
%define SYS_PROC_FORK    0x0002
%define SYS_PROC_EXEC    0x0003
%define SYS_PROC_WAIT    0x0004
%define SYS_PROC_GETPID  0x0005
%define SYS_PROC_LIST    0x0007
%define SYS_FILE_OPEN    0x0100
%define SYS_FILE_CLOSE   0x0101
%define SYS_FILE_READ    0x0102
%define SYS_FILE_WRITE   0x0103
%define SYS_FILE_SEEK    0x0104
%define SYS_FILE_STAT    0x0105
%define SYS_FILE_READDIR 0x0107
%define SYS_LOG_WRITE    0x0900

%define O_RDONLY 0
%define O_RDWR   2
%define O_CREAT  0x40
%define O_TRUNC  0x200

%define EBADF    -3
%define EACCES   -6
%define ENOTDIR  -9
%define EISDIR   -10
%define EINVAL   -11
%define ENOENT   -2
%define EFAULT   -7
%define ENOSPC   -12

%define UNMAPPED 0x00C00000             ; inside the user limit, below nothing

; One status per check, so a failure names itself in the log.
%define STATUS_OPEN_MOTD     0x81
%define STATUS_READ_MOTD     0x82
%define STATUS_TEXT_MOTD     0x83
%define STATUS_STAT_MOTD     0x84
%define STATUS_SEEK          0x85
%define STATUS_REREAD        0x86
%define STATUS_CLOSED        0x87
%define STATUS_OPEN_HELLO    0x88
%define STATUS_WRITE_HELLO   0x89
%define STATUS_READ_HELLO    0x8A
%define STATUS_READONLY      0x8B
%define STATUS_MOTD_CHANGED  0x8C
%define STATUS_NOENT         0x8D
%define STATUS_DIR_COUNT     0x8E
%define STATUS_DIR_NAMES     0x8F
%define STATUS_EISDIR        0x90
%define STATUS_ENOTDIR       0x91
%define STATUS_EFAULT        0x92
%define STATUS_LONG_NAME     0x93
%define STATUS_FORK          0x94
%define STATUS_SHARED_BODY   0x95
%define STATUS_SHARED_OFFSET 0x96
%define STATUS_FULL          0x97
%define STATUS_INODE_COUNT   0x98
%define STATUS_WAIT          0x99
%define STATUS_SHORT_DIR     0x9A
%define STATUS_EXEC_NOT_IMAGE 0x9B
%define STATUS_HANDLE_FULL   0x9C
%define STATUS_LIST          0x9D

section .text
global _start
_start:
; --- the seeded file ---------------------------------------------------------
    mov     rax, SYS_FILE_OPEN
    lea     rdi, [motd]
    mov     esi, O_RDONLY
    xor     edx, edx
    syscall
    test    rax, rax
    jle     .fail_open_motd
    mov     r12, rax                    ; the motd handle

    mov     rax, SYS_FILE_READ
    mov     rdi, r12
    lea     rsi, [buffer]
    mov     edx, 64
    syscall
    test    rax, rax
    jle     .fail_read_motd
    mov     rbx, rax                    ; bytes read
    mov     byte [buffer + rbx], 0
    cmp     rax, motd_text_len
    jne     .fail_read_motd

    lea     rdi, [buffer]
    lea     rsi, [motd_text]
    call    streq
    test    rax, rax
    jz      .fail_text_motd

; F16: the entry, not the handle, is what a stat describes.
    mov     rax, SYS_FILE_STAT
    mov     rdi, r12
    lea     rsi, [stat]
    syscall
    test    rax, rax
    jne     .fail_stat_motd
    cmp     qword [stat], motd_text_len
    jne     .fail_stat_motd
    cmp     dword [stat + 8], 1         ; 1 = file
    jne     .fail_stat_motd
    cmp     dword [stat + 12], 1        ; bit 0 = read-only
    jne     .fail_stat_motd

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [message_read]
    mov     rdx, message_read_len
    syscall

; --- the offset belongs to the handle ---------------------------------------
; The read above left the offset at the end of the file. Seeking to 0 and reading
; eight bytes has to give the first eight, or the offset never moved with the read.
    mov     rax, SYS_FILE_SEEK
    mov     rdi, r12
    xor     esi, esi
    xor     edx, edx
    syscall
    test    rax, rax
    jne     .fail_seek

    mov     rax, SYS_FILE_READ
    mov     rdi, r12
    lea     rsi, [buffer]
    mov     edx, 8
    syscall
    cmp     rax, 8
    jne     .fail_reread
    mov     byte [buffer + 8], 0
    lea     rdi, [buffer]
    lea     rsi, [motd_head]
    call    streq
    test    rax, rax
    jz      .fail_reread

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [message_seek]
    mov     rdx, message_seek_len
    syscall

; --- a closed handle is not a handle ----------------------------------------
    mov     rax, SYS_FILE_CLOSE
    mov     rdi, r12
    syscall
    test    rax, rax
    jne     .fail_closed

    mov     rax, SYS_FILE_READ
    mov     rdi, r12
    lea     rsi, [buffer]
    mov     edx, 4
    syscall
    cmp     rax, EBADF
    jne     .fail_closed

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [message_closed]
    mov     rdx, message_closed_len
    syscall

; --- a file the program writes itself ---------------------------------------
    mov     rax, SYS_FILE_OPEN
    lea     rdi, [hello]
    mov     esi, O_RDWR | O_TRUNC
    xor     edx, edx
    syscall
    test    rax, rax
    jle     .fail_open_hello
    mov     r13, rax

    mov     rax, SYS_FILE_WRITE
    mov     rdi, r13
    lea     rsi, [hello_text]
    mov     rdx, hello_text_len
    syscall
    cmp     rax, hello_text_len
    jne     .fail_write_hello

    mov     rax, SYS_FILE_SEEK
    mov     rdi, r13
    xor     esi, esi
    xor     edx, edx
    syscall
    test    rax, rax
    jne     .fail_write_hello

    mov     rax, SYS_FILE_READ
    mov     rdi, r13
    lea     rsi, [buffer]
    mov     edx, 64
    syscall
    cmp     rax, hello_text_len
    jne     .fail_read_hello
    mov     byte [buffer + rax], 0
    lea     rdi, [buffer]
    lea     rsi, [hello_text]
    call    streq
    test    rax, rax
    jz      .fail_read_hello

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [message_hello]
    mov     rdx, message_hello_len
    syscall

; --- a read-only entry keeps its bytes --------------------------------------
    mov     rax, SYS_FILE_OPEN
    lea     rdi, [motd]
    mov     esi, O_RDWR
    xor     edx, edx
    syscall
    cmp     rax, EACCES
    jne     .fail_readonly

; And it is still what it was: a refusal that half-wrote would be worse than one
; that failed.
    mov     rax, SYS_FILE_OPEN
    lea     rdi, [motd]
    mov     esi, O_RDONLY
    xor     edx, edx
    syscall
    test    rax, rax
    jle     .fail_readonly
    mov     r12, rax
    mov     rax, SYS_FILE_READ
    mov     rdi, r12
    lea     rsi, [buffer]
    mov     edx, 64
    syscall
    test    rax, rax
    jle     .fail_motd_changed
    mov     byte [buffer + rax], 0
    lea     rdi, [buffer]
    lea     rsi, [motd_text]
    call    streq
    test    rax, rax
    jz      .fail_motd_changed
    mov     rax, SYS_FILE_CLOSE
    mov     rdi, r12
    syscall

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [message_readonly]
    mov     rdx, message_readonly_len
    syscall

; --- a name that is not there ----------------------------------------------
    mov     rax, SYS_FILE_OPEN
    lea     rdi, [missing]
    mov     esi, O_RDONLY
    xor     edx, edx
    syscall
    cmp     rax, ENOENT
    jne     .fail_noent

; --- the namespace lists what it has ---------------------------------------
; Record by record, in creation order, compared against the names the kernel seeds.
    mov     rax, SYS_FILE_OPEN
    lea     rdi, [root]
    mov     esi, O_RDONLY
    xor     edx, edx
    syscall
    test    rax, rax
    jle     .fail_dir_count
    mov     r14, rax                    ; the root's handle

; F17: a buffer that cannot hold a whole record is refused, not half-filled.
; Doing it here also puts the next requirement to work: a call that failed must
; not have moved the handle, so the listing below has to start at record 0.
    mov     rax, SYS_FILE_READDIR
    mov     rdi, r14
    lea     rsi, [dirent]
    mov     edx, 16
    syscall
    cmp     rax, EINVAL
    jne     .fail_short_dir
    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [message_short]
    mov     rdx, message_short_len
    syscall

    xor     r15, r15                    ; records seen
.dirents:
    mov     rax, SYS_FILE_READDIR
    mov     rdi, r14
    lea     rsi, [dirent]
    mov     edx, 32
    syscall
    test    rax, rax
    jz      .dirents_done
    cmp     rax, 32
    jne     .fail_dir_count
    cmp     r15, 10
    jae     .fail_dir_count             ; more records than the seed set
    lea     rdi, [dirent + 8]
    lea     rsi, [expected_names]
    mov     rsi, [rsi + r15 * 8]
    call    streq
    test    rax, rax
    jz      .fail_dir_names
    inc     r15
    jmp     .dirents
.dirents_done:
    cmp     r15, 10
    jne     .fail_dir_count

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [message_dir]
    mov     rdx, message_dir_len
    syscall

; readdir on a regular file, and read on the directory: wrong kind of handle, both.
    mov     rax, SYS_FILE_READDIR
    mov     rdi, r13                    ; hello.txt
    lea     rsi, [dirent]
    mov     edx, 32
    syscall
    cmp     rax, ENOTDIR
    jne     .fail_enotdir

    mov     rax, SYS_FILE_READ
    mov     rdi, r14
    lea     rsi, [buffer]
    mov     edx, 8
    syscall
    cmp     rax, EISDIR
    jne     .fail_eisdir

    mov     rax, SYS_FILE_CLOSE
    mov     rdi, r14
    syscall
    test    rax, rax
    jne     .fail_eisdir

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [message_kind]
    mov     rdx, message_kind_len
    syscall

; --- a pointer that is not a buffer ----------------------------------------
; Back to the start first: a read at the end of a file copies nothing, and a copy
; that never happens cannot fault. The first version of this check read at the
; offset the previous check had left, so it proved only that end-of-file is not an
; error.
    mov     rax, SYS_FILE_SEEK
    mov     rdi, r13
    xor     esi, esi
    xor     edx, edx
    syscall
    test    rax, rax
    jne     .fail_efault

    mov     rax, SYS_FILE_READ
    mov     rdi, r13
    mov     rsi, UNMAPPED
    mov     edx, 8
    syscall
    cmp     rax, EFAULT
    jne     .fail_efault

    mov     rax, SYS_FILE_CLOSE
    mov     rdi, r13
    syscall
    test    rax, rax
    jne     .fail_efault

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [message_efault]
    mov     rdx, message_efault_len
    syscall

; --- the process table is a buffer like any other ---------------------------
; `proc_list(buf, n)` fills a caller's buffer, so it has the two refusals a read
; has and one of its own: a length that is not a whole record is refused rather
; than rounded, because a truncated record is a number the caller would have to
; guess about (`specs/shell.md` S11).
    mov     rax, SYS_PROC_LIST
    lea     rdi, [list_buffer]
    mov     esi, 24                     ; one and a half records
    syscall
    cmp     rax, EINVAL
    jne     .fail_list

    mov     rax, SYS_PROC_LIST
    mov     rdi, UNMAPPED
    mov     esi, 16
    syscall
    cmp     rax, EFAULT
    jne     .fail_list

; A whole table, and one check that proves the records are records: this process
; must be one of them, with its own pid in the first four bytes of its own record.
    mov     rax, SYS_PROC_LIST
    lea     rdi, [list_buffer]
    mov     esi, 256
    syscall
    test    rax, rax
    js      .fail_list
    jz      .fail_list
    test    al, 15                      ; whole records or nothing
    jnz     .fail_list
    mov     [list_bytes], rax

    mov     rax, SYS_PROC_GETPID
    syscall
    mov     [list_pid], eax
    xor     r10, r10
.scan_table:
    cmp     r10, [list_bytes]
    jae     .fail_list                  ; not in the table it was given
    mov     eax, [list_buffer + r10]
    cmp     eax, [list_pid]
    je      .found_self
    add     r10, 16
    jmp     .scan_table
.found_self:
; The state is a number the ABI names, and this process is running while it reads
; its own record (`specs/shell.md` S10).
    cmp     dword [list_buffer + r10 + 8], 2
    jne     .fail_list

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [message_list]
    mov     rdx, message_list_len
    syscall

; --- exec takes only an executable file ------------------------------------
; `motd` is a file, and exec must still refuse it: what a name selects is not what
; `exec` accepts (`specs/ramfs.md` F19).
    mov     rax, SYS_PROC_EXEC
    lea     rdi, [motd]
    lea     rsi, [exec_argv]
    lea     rdx, [exec_envp]
    syscall
    cmp     rax, EACCES
    jne     .fail_exec_not_image
    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [message_not_image]
    mov     rdx, message_not_image_len
    syscall

; --- a name longer than the namespace allows -------------------------------
    mov     rax, SYS_FILE_OPEN
    lea     rdi, [long_name]
    mov     esi, O_RDONLY
    xor     edx, edx
    syscall
    cmp     rax, EINVAL
    jne     .fail_long_name

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [message_long]
    mov     rdx, message_long_len
    syscall

; --- a forked child shares the body, not the offset ------------------------
; The parent writes three bytes through its handle, which leaves its offset at 3,
; and forks. The child writes through its copy at offset 3, so the body becomes six
; bytes. The parent's offset must still be 3, and reading there must give the
; child's three bytes.
    mov     rax, SYS_FILE_OPEN
    lea     rdi, [shared]
    mov     esi, O_RDWR | O_CREAT
    xor     edx, edx
    syscall
    test    rax, rax
    jle     .fail_fork
    mov     r13, rax

    mov     rax, SYS_FILE_WRITE
    mov     rdi, r13
    lea     rsi, [parent_bytes]
    mov     rdx, 3
    syscall
    cmp     rax, 3
    jne     .fail_fork

    mov     rax, SYS_PROC_FORK
    syscall
    test    rax, rax
    jz      .child
    mov     r12, rax                    ; the child's pid
    mov     rax, SYS_PROC_WAIT
    mov     rdi, r12
    lea     rsi, [status]
    xor     edx, edx
    syscall
    cmp     rax, r12
    jne     .fail_wait
    cmp     dword [status], 0
    jne     .fail_wait

; The parent's own offset: a read here must return the child's three bytes.
    mov     rax, SYS_FILE_READ
    mov     rdi, r13
    lea     rsi, [buffer]
    mov     edx, 16
    syscall
    cmp     rax, 3
    jne     .fail_shared_offset
    mov     byte [buffer + 3], 0
    lea     rdi, [buffer]
    lea     rsi, [child_bytes]
    call    streq
    test    rax, rax
    jz      .fail_shared_offset

; And the whole body is six bytes, so the child's write landed where it said.
    mov     rax, SYS_FILE_STAT
    mov     rdi, r13
    lea     rsi, [stat]
    syscall
    test    rax, rax
    jne     .fail_shared_body
    cmp     qword [stat], 6
    jne     .fail_shared_body

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [message_shared]
    mov     rdx, message_shared_len
    syscall

; --- the handle table is a limit too ---------------------------------------
; Eight handles: shared.txt is one, so seven more opens succeed and the eighth is
; refused (`specs/ramfs.md` F5, F20).
    lea     rbx, [handle_slots]
    xor     r15, r15
.handles:
    mov     rax, SYS_FILE_OPEN
    lea     rdi, [motd]
    mov     esi, O_RDONLY
    xor     edx, edx
    syscall
    test    rax, rax
    jle     .fail_handle_full
    mov     [rbx + r15 * 8], rax
    inc     r15
    cmp     r15, 7
    jb      .handles

    mov     rax, SYS_FILE_OPEN
    lea     rdi, [motd]
    mov     esi, O_RDONLY
    xor     edx, edx
    syscall
    cmp     rax, ENOSPC
    jne     .fail_handle_full

    xor     r15, r15
.closing:
    mov     rdi, [rbx + r15 * 8]
    mov     rax, SYS_FILE_CLOSE
    syscall
    test    rax, rax
    jne     .fail_handle_full
    inc     r15
    cmp     r15, 7
    jb      .closing

; --- the inode table is a limit, not a suggestion --------------------------
; Count what is there, then create until the table refuses, and require exactly
; fifteen minus the count: sixteen inodes, the root included.
    lea     r14, [name]
    mov     rax, SYS_FILE_OPEN
    lea     rdi, [root]
    mov     esi, O_RDONLY
    xor     edx, edx
    syscall
    test    rax, rax
    jle     .fail_full
    mov     r15, rax
    xor     r12, r12                    ; records
.count:
    mov     rax, SYS_FILE_READDIR
    mov     rdi, r15
    lea     rsi, [dirent]
    mov     edx, 32
    syscall
    test    rax, rax
    jz      .counted
    inc     r12
    jmp     .count
.counted:
    mov     rax, SYS_FILE_CLOSE
    mov     rdi, r15
    syscall
    cmp     r12, 11                     ; ten seeded files plus shared.txt
    jne     .fail_inode_count

    xor     r15, r15                    ; files created
.fill:
    mov     rax, r15
    lea     rdi, [name]
    call    dec_write
    lea     rdi, [name]
    mov     rax, SYS_FILE_OPEN
    mov     esi, O_RDWR | O_CREAT
    xor     edx, edx
    syscall
    cmp     rax, ENOSPC
    je      .filled
    test    rax, rax
    jle     .fail_full
    mov     rdi, rax                    ; closed again: the entry stays, the handle does not
    mov     rax, SYS_FILE_CLOSE
    syscall
    test    rax, rax
    jne     .fail_full
    inc     r15
    cmp     r15, 16                     ; more than the table can hold
    ja      .fail_full
    jmp     .fill
.filled:
; Four were free (sixteen minus the twelve in use), so five attempts and the fifth
; is the refusal. Anything else means the limit is not where it says it is. The
; counts follow the seed set, which grew by the vm test's child image; what the
; number pins is the table's size, not the seed set's.
    cmp     r15, 4
    jne     .fail_full

    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [message_full]
    mov     rdx, message_full_len
    syscall

    xor     edi, edi
    mov     rax, SYS_PROC_EXIT
    syscall
    hlt

; --- the child ---------------------------------------------------------------
.child:
    mov     rax, SYS_FILE_WRITE
    mov     rdi, r13
    lea     rsi, [child_bytes]
    mov     rdx, 3
    syscall
    cmp     rax, 3
    jne     .child_fail
    xor     edi, edi
    mov     rax, SYS_PROC_EXIT
    syscall
    hlt
.child_fail:
    mov     edi, STATUS_SHARED_BODY
    mov     rax, SYS_PROC_EXIT
    syscall
    hlt

.fail_open_motd:
    mov     edi, STATUS_OPEN_MOTD
    jmp     .die
.fail_read_motd:
    mov     edi, STATUS_READ_MOTD
    jmp     .die
.fail_text_motd:
    mov     edi, STATUS_TEXT_MOTD
    jmp     .die
.fail_stat_motd:
    mov     edi, STATUS_STAT_MOTD
    jmp     .die
.fail_seek:
    mov     edi, STATUS_SEEK
    jmp     .die
.fail_reread:
    mov     edi, STATUS_REREAD
    jmp     .die
.fail_closed:
    mov     edi, STATUS_CLOSED
    jmp     .die
.fail_open_hello:
    mov     edi, STATUS_OPEN_HELLO
    jmp     .die
.fail_write_hello:
    mov     edi, STATUS_WRITE_HELLO
    jmp     .die
.fail_read_hello:
    mov     edi, STATUS_READ_HELLO
    jmp     .die
.fail_readonly:
    mov     edi, STATUS_READONLY
    jmp     .die
.fail_motd_changed:
    mov     edi, STATUS_MOTD_CHANGED
    jmp     .die
.fail_noent:
    mov     edi, STATUS_NOENT
    jmp     .die
.fail_dir_count:
    mov     edi, STATUS_DIR_COUNT
    jmp     .die
.fail_dir_names:
    mov     edi, STATUS_DIR_NAMES
    jmp     .die
.fail_eisdir:
    mov     edi, STATUS_EISDIR
    jmp     .die
.fail_enotdir:
    mov     edi, STATUS_ENOTDIR
    jmp     .die
.fail_list:
    mov     edi, STATUS_LIST
    jmp     .die
.fail_efault:
    mov     edi, STATUS_EFAULT
    jmp     .die
.fail_long_name:
    mov     edi, STATUS_LONG_NAME
    jmp     .die
.fail_fork:
    mov     edi, STATUS_FORK
    jmp     .die
.fail_wait:
    mov     edi, STATUS_WAIT
    jmp     .die
.fail_shared_body:
    mov     edi, STATUS_SHARED_BODY
    jmp     .die
.fail_shared_offset:
    mov     edi, STATUS_SHARED_OFFSET
    jmp     .die
.fail_full:
    mov     edi, STATUS_FULL
    jmp     .die
.fail_short_dir:
    mov     edi, STATUS_SHORT_DIR
    jmp     .die
.fail_exec_not_image:
    mov     edi, STATUS_EXEC_NOT_IMAGE
    jmp     .die
.fail_handle_full:
    mov     edi, STATUS_HANDLE_FULL
    jmp     .die
.fail_inode_count:
    mov     edi, STATUS_INODE_COUNT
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

; dec_write(rdi = buffer, rax = value): the value in decimal, then a NUL.
dec_write:
    lea     rsi, [rdi + 16]
    mov     byte [rsi], 0
    mov     r8, 10
.digits:
    xor     edx, edx
    div     r8
    add     dl, '0'
    dec     rsi
    mov     [rsi], dl
    test    rax, rax
    jnz     .digits
.copy:
    mov     al, [rsi]
    mov     [rdi], al
    inc     rsi
    inc     rdi
    test    al, al
    jnz     .copy
    ret

section .rodata
motd:
    db "/motd", 0
hello:
    db "/hello.txt", 0
missing:
    db "/nothing-here", 0
root:
    db "/", 0
long_name:
    db "a-name-that-is-longer-than-the-namespace-allows", 0
shared:
    db "/shared.txt", 0

motd_text:
    db "OFS is a kernel, not a distribution.", 0x0A
motd_text_len equ $ - motd_text
; The terminator goes after the length, so the length stays the body's and the
; comparison below is a `streq` rather than a length-and-bytes loop.
    db 0
motd_head:
    db "OFS is a", 0
hello_text:
    db "hello from ring 3", 0x0A
hello_text_len equ $ - hello_text
    db 0
parent_bytes:
    db "AAA"
child_bytes:
    db "BBB", 0                         ; the read-back is compared as a C string

exec_argv:
    dq exec_arg
    dq 0
exec_envp:
    dq 0
exec_arg:
    db "motd", 0

expected_names:
    dq name_motd, name_hello, name_init, name_rogue, name_fork, name_exec
    dq name_exec_child, name_fs, name_stresschild, name_vmchild
name_motd:
    db "motd", 0
name_hello:
    db "hello.txt", 0
name_init:
    db "init", 0
name_rogue:
    db "rogue", 0
name_fork:
    db "fork", 0
name_exec:
    db "exec", 0
name_exec_child:
    db "exec-child", 0
name_fs:
    db "fs", 0
name_stresschild:
    db "stresschild", 0
name_vmchild:
    db "vmchild", 0

message_read:
    db "read the seeded file", 0x0A
message_read_len equ $ - message_read
message_seek:
    db "seek moved the offset", 0x0A
message_seek_len equ $ - message_seek
message_closed:
    db "a closed handle is not a handle", 0x0A
message_closed_len equ $ - message_closed
message_hello:
    db "wrote and read back its own file", 0x0A
message_hello_len equ $ - message_hello
message_readonly:
    db "a read-only entry kept its bytes", 0x0A
message_readonly_len equ $ - message_readonly
message_dir:
    db "the namespace lists what it has", 0x0A
message_dir_len equ $ - message_dir
message_kind:
    db "the wrong kind of handle is refused", 0x0A
message_kind_len equ $ - message_kind
message_short:
    db "a short buffer gets no half record", 0x0A
message_short_len equ $ - message_short
message_not_image:
    db "exec refuses what is not an image", 0x0A
message_not_image_len equ $ - message_not_image
message_efault:
    db "a bad pointer is not a buffer", 0x0A
message_efault_len equ $ - message_efault
message_list:
    db "the process table arrives in whole records", 0x0A
message_list_len equ $ - message_list
message_long:
    db "a long name is refused", 0x0A
message_long_len equ $ - message_long
message_shared:
    db "a forked child shares the body, not the offset", 0x0A
message_shared_len equ $ - message_shared
message_full:
    db "the tables fill and refuse", 0x0A
message_full_len equ $ - message_full

section .bss
status:
    resd 1
buffer:
    resb 256
dirent:
    resb 32
stat:
    resb 16
name:
    resb 32
list_buffer:
    resb 256
list_bytes:
    resb 8
list_pid:
    resb 4
handle_slots:
    resb 56
