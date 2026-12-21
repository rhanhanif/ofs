; user/vm.asm — the memory a program asks for, and the memory it gives back.
;
; Before this slice the kernel decided what a process's low half contained: three
; fixed slots, chosen by the loader. This program is the other half of that
; promise -- it asks for pages it was never offered, takes a range away, and
; checks that what is left is exactly what it mapped. `specs/vma.md` §5 names every
; marker this prints, and the kernel asserts the counters the program cannot see:
; how many mappings were made, how many were removed, how many pages were filled,
; and that the frame count came back where it started.
;
; The one thing this program cannot check by itself is that a mapping costs
; nothing until it is touched: a lazy `mmap` and an eager one look identical from
; inside, unless the eager one runs out of memory. Step 4 asks for half a gigabyte
; on a machine with 128 MiB, which an eager kernel can only refuse.

BITS 64
default rel

%define SYS_PROC_EXIT   0x0001
%define SYS_PROC_FORK   0x0002
%define SYS_PROC_EXEC   0x0003
%define SYS_PROC_WAIT   0x0004
%define SYS_MEM_MAP     0x0010
%define SYS_MEM_UNMAP   0x0011
%define SYS_LOG_WRITE   0x0900

%define PROT_WRITE      2
%define MAP_FIXED       0x10
%define MAP_ANONYMOUS   0x20

%define ENOMEM          -5
%define EINVAL          -11
%define ENOSYS          -16

; A killed child's status is the vector with the high bit set, which is what lets a
; reader tell "the program said 14" from "the CPU stopped it at vector 14"
; (`specs/process-lifecycle.md` §5).
%define KILLED_BASE     0x80000000
%define KILLED_PAGE_FAULT (KILLED_BASE | 14)

; The covered gigabyte ends at 1 GiB and the stack ends at 10 MiB, so a mapping
; the kernel places must lie between them (`specs/vma.md` §3.4).
%define MMAP_TOP        0x40000000
%define WINDOW_END      0x00A00000

; An address the program names itself, so a child that inherits the region list
; and a child that does not can both be asked about the same number.
%define FIX_ADDR        0x30000000

; Half a gigabyte: more than this machine has frames for, so an `mmap` that
; allocated its pages up front could not succeed (`specs/vma.md` V5).
%define BIG_LEN         0x20000000

; What two pages hold, so a shared frame that silently changed under a process
; would be seen as a wrong value rather than as a missing one.
%define MAGIC_ZERO      0x600D0A01
%define MAGIC_TWO       0x600D0A02
%define MAGIC_FIXED     0x600D0A03

%define STATUS_MAP      0xD1
%define STATUS_ALIGN    0xD2
%define STATUS_BELOW    0xD3
%define STATUS_FIXED    0xD4
%define STATUS_BIG      0xD5
%define STATUS_ERRNO    0xD6
%define STATUS_NOCLOBBER 0xD7
%define STATUS_KEPT     0xD8
%define STATUS_FRESH    0xD9
%define STATUS_SPLIT    0xDA
%define STATUS_FORK     0xDB
%define STATUS_WAIT     0xDC
%define STATUS_HOLE     0xDD
%define STATUS_EXEC     0xDE
%define STATUS_SURVIVED 0xDF
%define STATUS_UNMAP    0xE0

; Prints one of the messages in `.rodata`. Inline, so nothing pushes a byte onto
; the stack: a mapping test that used the stack would fill a page it is not
; counting.
%macro say 1
    mov     rax, SYS_LOG_WRITE
    xor     edi, edi
    lea     rsi, [%1]
    mov     rdx, %1 %+ _len
    syscall
%endmacro

section .text
global _start
_start:
; --- 1. a mapping the kernel places -------------------------------------------
    mov     edi, 0
    mov     esi, 0x3000                ; three pages
    mov     edx, PROT_WRITE
    mov     r10d, MAP_ANONYMOUS
    xor     r8d, r8d
    xor     r9d, r9d
    mov     rax, SYS_MEM_MAP
    syscall
    test    rax, rax
    js      fail_map
    mov     r12, rax                    ; the base of the first mapping
; Page-aligned, and in the gigabyte the tables cover, above the stack.
    mov     rcx, rax
    and     rcx, 0xFFF
    jnz     fail_align
    cmp     r12, WINDOW_END
    jb      fail_align
    cmp     r12, MMAP_TOP
    jae     fail_align
    say     message_area

; --- 2. the next mapping goes below the first --------------------------------
; Successive placings grow downwards, so the second mapping is adjacent to the
; first and lower. A kernel that picked a fixed address for every mapping would
; hand back the same range twice and the second call would have to fail.
    mov     edi, 0
    mov     esi, 0x1000
    mov     edx, PROT_WRITE
    mov     r10d, MAP_ANONYMOUS
    xor     r8d, r8d
    xor     r9d, r9d
    mov     rax, SYS_MEM_MAP
    syscall
    test    rax, rax
    js      fail_map
    mov     r13, rax
    mov     rcx, r12
    sub     rcx, 0x1000
    cmp     r13, rcx
    jne     fail_below
    say     message_below

; --- 3. an address the program names -----------------------------------------
    mov     edi, FIX_ADDR
    mov     esi, 0x1000
    mov     edx, PROT_WRITE
    mov     r10d, MAP_ANONYMOUS | MAP_FIXED
    xor     r8d, r8d
    xor     r9d, r9d
    mov     rax, SYS_MEM_MAP
    syscall
    cmp     rax, FIX_ADDR
    jne     fail_fixed
    mov     dword [FIX_ADDR], MAGIC_FIXED
    say     message_fixed

; --- 4. half a gigabyte of promise -------------------------------------------
; This is the frame that could not be allocated: 131 072 pages is more than the
; machine has, so a `mmap` that filled its pages here would answer `-ENOMEM`.
    mov     edi, 0
    mov     esi, BIG_LEN
    mov     edx, PROT_WRITE
    mov     r10d, MAP_ANONYMOUS
    xor     r8d, r8d
    xor     r9d, r9d
    mov     rax, SYS_MEM_MAP
    syscall
    test    rax, rax
    js      fail_big
    mov     r15, rax                    ; the base of the big mapping
    say     message_big

; --- 5. a mapping that cannot be placed is refused, not attempted ------------
    mov     edi, 0
    mov     esi, BIG_LEN
    mov     edx, PROT_WRITE
    mov     r10d, MAP_ANONYMOUS
    xor     r8d, r8d
    xor     r9d, r9d
    mov     rax, SYS_MEM_MAP
    syscall
    cmp     rax, ENOMEM
    jne     fail_errno
    say     message_enomem

; --- 6. `MAP_FIXED` over a mapping is refused, and the mapping survives ------
; The caller named an address that is taken. The honest answer is "no": quietly
; unmapping what was there would be a range the program never asked to lose.
    mov     edi, FIX_ADDR
    mov     esi, 0x1000
    mov     edx, PROT_WRITE
    mov     r10d, MAP_ANONYMOUS | MAP_FIXED
    xor     r8d, r8d
    xor     r9d, r9d
    mov     rax, SYS_MEM_MAP
    syscall
    cmp     rax, ENOMEM
    jne     fail_errno
    cmp     dword [FIX_ADDR], MAGIC_FIXED
    jne     fail_noclobber
    say     message_noclobber

; --- 7. the arguments the kernel refuses -------------------------------------
; Every one of these is a call a real program makes by mistake, and every one has
; an answer rather than a panic.
    mov     edi, 0x5000000             ; a hint, without MAP_FIXED
    mov     esi, 0x1000
    mov     edx, PROT_WRITE
    mov     r10d, MAP_ANONYMOUS
    xor     r8d, r8d
    xor     r9d, r9d
    mov     rax, SYS_MEM_MAP
    syscall
    cmp     rax, EINVAL
    jne     fail_errno

    mov     edi, 0
    xor     esi, esi                   ; a length of zero
    mov     edx, PROT_WRITE
    mov     r10d, MAP_ANONYMOUS
    xor     r8d, r8d
    xor     r9d, r9d
    mov     rax, SYS_MEM_MAP
    syscall
    cmp     rax, EINVAL
    jne     fail_errno

    mov     edi, 0
    mov     esi, 0x1000
    mov     edx, PROT_WRITE
    xor     r10d, r10d                   ; no MAP_ANONYMOUS: a file behind the pages
    xor     r8d, r8d
    xor     r9d, r9d
    mov     rax, SYS_MEM_MAP
    syscall
    cmp     rax, ENOSYS
    jne     fail_errno

    mov     edi, 0
    mov     esi, 0x1000
    xor     edx, edx                   ; PROT_NONE
    mov     r10d, MAP_ANONYMOUS
    xor     r8d, r8d
    xor     r9d, r9d
    mov     rax, SYS_MEM_MAP
    syscall
    cmp     rax, EINVAL
    jne     fail_errno

    mov     edi, 0
    mov     esi, 0x1000
    mov     edx, PROT_WRITE
    mov     r10d, MAP_ANONYMOUS | 0x1   ; MAP_SHARED, which v0.1 does not have
    xor     r8d, r8d
    xor     r9d, r9d
    mov     rax, SYS_MEM_MAP
    syscall
    cmp     rax, EINVAL
    jne     fail_errno
    say     message_errno

; --- 8. two pages written, both read back ------------------------------------
    mov     dword [r12], MAGIC_ZERO
    mov     dword [r12 + 0x2000], MAGIC_TWO
    cmp     dword [r12], MAGIC_ZERO
    jne     fail_kept
    cmp     dword [r12 + 0x2000], MAGIC_TWO
    jne     fail_kept
    say     message_kept

; --- 9. the page between them is fresh ---------------------------------------
; Nothing has been written to it, so the fill the fault handler does is the first
; thing that ever puts a byte there, and a fresh frame is zeroes.
    cmp     dword [r12 + 0x1000], 0
    jne     fail_fresh
    say     message_fresh

; --- 10. take the middle page away -------------------------------------------
; The mapping becomes two regions. Both halves stay usable, and the hole is what
; the first child is about to prove by dying in it.
    mov     rdi, r12
    add     rdi, 0x1000
    mov     esi, 0x1000
    mov     rax, SYS_MEM_UNMAP
    syscall
    test    rax, rax
    jnz     fail_split
    say     message_split

; --- 11. a child that reads the hole -----------------------------------------
    mov     rax, SYS_PROC_FORK
    syscall
    test    rax, rax
    js      fail_fork
    jz      child_hole
    mov     rbx, rax                    ; the hole child's pid

; --- 12. a child that becomes a program which never had the mapping ----------
    mov     rax, SYS_PROC_FORK
    syscall
    test    rax, rax
    js      fail_fork
    jz      child_exec
    mov     rbp, rax                    ; the exec child's pid

; --- parent: both children must be killed by a page fault --------------------
    mov     rdi, rbx
    lea     rsi, [status]
    xor     edx, edx
    mov     rax, SYS_PROC_WAIT
    syscall
    cmp     rax, rbx
    jne     fail_wait
; Vector 14 is the page fault: the address had no region, so the fault handler
; had nothing to fill and ended the process (`specs/vma.md` V9).
    cmp     dword [status], KILLED_PAGE_FAULT
    jne     fail_hole
    say     message_hole

    mov     rdi, rbp
    lea     rsi, [status]
    xor     edx, edx
    mov     rax, SYS_PROC_WAIT
    syscall
    cmp     rax, rbp
    jne     fail_wait
    cmp     dword [status], KILLED_PAGE_FAULT
    jne     fail_exec
    say     message_exec

; --- 13. our own mappings survived both children ----------------------------
; The forks shared these frames read-only; nothing either child did may have
; changed what the parent reads back.
    cmp     dword [r12], MAGIC_ZERO
    jne     fail_survived
    cmp     dword [r12 + 0x2000], MAGIC_TWO
    jne     fail_survived
    cmp     dword [FIX_ADDR], MAGIC_FIXED
    jne     fail_survived
    say     message_survived

; --- 14. give every range back ----------------------------------------------
    mov     rdi, r12
    mov     esi, 0x1000
    mov     rax, SYS_MEM_UNMAP
    syscall
    test    rax, rax
    jnz     fail_unmap

    mov     rdi, r12
    add     rdi, 0x2000
    mov     esi, 0x1000
    mov     rax, SYS_MEM_UNMAP
    syscall
    test    rax, rax
    jnz     fail_unmap

    mov     rdi, r13
    mov     esi, 0x1000
    mov     rax, SYS_MEM_UNMAP
    syscall
    test    rax, rax
    jnz     fail_unmap

    mov     rdi, FIX_ADDR
    mov     esi, 0x1000
    mov     rax, SYS_MEM_UNMAP
    syscall
    test    rax, rax
    jnz     fail_unmap

    mov     rdi, r15
    mov     rsi, BIG_LEN
    mov     rax, SYS_MEM_UNMAP
    syscall
    test    rax, rax
    jnz     fail_unmap

; And the range that is already gone is refused rather than half-removed.
    mov     rdi, r12
    mov     esi, 0x1000
    mov     rax, SYS_MEM_UNMAP
    syscall
    cmp     rax, EINVAL
    jne     fail_errno
    say     message_unmap

    xor     edi, edi
    mov     rax, SYS_PROC_EXIT
    syscall
    hlt

; --- the two children --------------------------------------------------------
; The hole: `r12 + 0x1000` was unmapped above, so this load has no region behind
; it. The kernel must end this process; a load that succeeded would reach the
; exit below and the parent would read a status that is not the vector.
child_hole:
    mov     eax, dword [r12 + 0x1000]
    mov     edi, STATUS_HOLE
    jmp     die

; The exec: this process becomes `vmchild`, whose address space is built from
; that image alone. The mapping the parent made is not part of it.
child_exec:
    lea     rdi, [path_child]
    xor     esi, esi
    xor     edx, edx
    mov     rax, SYS_PROC_EXEC
    syscall
    mov     edi, STATUS_EXEC
    jmp     die

; --- failures ----------------------------------------------------------------
fail_map:
    mov     edi, STATUS_MAP
    jmp     die
fail_align:
    mov     edi, STATUS_ALIGN
    jmp     die
fail_below:
    mov     edi, STATUS_BELOW
    jmp     die
fail_fixed:
    mov     edi, STATUS_FIXED
    jmp     die
fail_big:
    mov     edi, STATUS_BIG
    jmp     die
fail_errno:
    mov     edi, STATUS_ERRNO
    jmp     die
fail_noclobber:
    mov     edi, STATUS_NOCLOBBER
    jmp     die
fail_kept:
    mov     edi, STATUS_KEPT
    jmp     die
fail_fresh:
    mov     edi, STATUS_FRESH
    jmp     die
fail_split:
    mov     edi, STATUS_SPLIT
    jmp     die
fail_fork:
    mov     edi, STATUS_FORK
    jmp     die
fail_wait:
    mov     edi, STATUS_WAIT
    jmp     die
fail_hole:
    mov     edi, STATUS_HOLE
    jmp     die
fail_exec:
    mov     edi, STATUS_EXEC
    jmp     die
fail_survived:
    mov     edi, STATUS_SURVIVED
    jmp     die
fail_unmap:
    mov     edi, STATUS_UNMAP

die:
    mov     rax, SYS_PROC_EXIT
    syscall
    hlt

section .rodata
message_area:
    db "vm: mmap returned a page-aligned address in the mmap area"
    db 0x0A
message_area_len equ $ - message_area

message_below:
    db "vm: the next mapping went below the first one"
    db 0x0A
message_below_len equ $ - message_below

message_fixed:
    db "vm: MAP_FIXED mapped the address it was given"
    db 0x0A
message_fixed_len equ $ - message_fixed

message_big:
    db "vm: half a gigabyte of promise cost no frame"
    db 0x0A
message_big_len equ $ - message_big

message_enomem:
    db "vm: a mapping that cannot be placed answered ENOMEM"
    db 0x0A
message_enomem_len equ $ - message_enomem

message_noclobber:
    db "vm: MAP_FIXED over a mapping was refused and the mapping survived"
    db 0x0A
message_noclobber_len equ $ - message_noclobber

message_errno:
    db "vm: every argument the kernel cannot honour was refused"
    db 0x0A
message_errno_len equ $ - message_errno

message_kept:
    db "vm: two written pages kept what was written"
    db 0x0A
message_kept_len equ $ - message_kept

message_fresh:
    db "vm: an untouched page read as zero"
    db 0x0A
message_fresh_len equ $ - message_fresh

message_split:
    db "vm: munmap split a mapping in the middle"
    db 0x0A
message_split_len equ $ - message_split

message_hole:
    db "vm: a read of the hole killed the child with a page fault"
    db 0x0A
message_hole_len equ $ - message_hole

message_exec:
    db "vm: exec did not carry the old program's mapping over"
    db 0x0A
message_exec_len equ $ - message_exec

message_survived:
    db "vm: the image still maps its own regions after the child ran"
    db 0x0A
message_survived_len equ $ - message_survived

message_unmap:
    db "vm: munmap returned every frame it took"
    db 0x0A
message_unmap_len equ $ - message_unmap

path_child:
    db "/vmchild", 0

section .bss
status:
    resd 1
