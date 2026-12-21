; ---------------------------------------------------------------------------
; OFS AP trampoline
;
; The first code an application processor runs. The BIOS starts every CPU other
; than the boot one in real mode at CS:IP = (vector << 8):0, so this whole file is
; position independent, fits one 4 KiB page and is copied to low memory by the
; boot CPU before it sends the SIPI.
;
; It does the architectural minimum and nothing else:
;
;   1. build addresses from the segment the CPU was started at (no absolute
;      low-memory constant), load a GDT of flat descriptors;
;   2. enable protected mode;
;   3. enable PAE, load the kernel's CR3, set EFER.LME, enable paging;
;   4. load the 64-bit code selector and jump to the kernel entry the boot CPU
;      wrote into this page.
;
; The boot CPU writes three words into the parameter block at offset 0xF00 before
; sending SIPI. The offsets are a contract with kernel/src/cpu/smp.rs and are
; repeated there; a page that is too small to hold them is a build error below.
;
; Why the far jumps are written as raw `0x66 0xEA` / `0xEA` plus a `dd`: the
; target is a *linear* address that is not known until the page is copied, and
; the offset is wider than 16 bits. The four bytes after the opcode are patched
; at run time from the page's own address, which keeps the file free of any
; absolute constant.
;
; The identity map that keeps this code alive across `CR0.PG` is installed by
; `paging::map_low` and removed once every AP has left this page.
; ---------------------------------------------------------------------------

%define PARAM_CR3    0xF00          ; u32, physical CR3
%define PARAM_CPU    0xF04          ; u32, this CPU's dense 0-based number
%define PARAM_STACK  0xF08          ; u64, kernel stack top (virtual)
%define PARAM_ENTRY  0xF10          ; u64, kernel entry (virtual)
%define PARAM_PAGE   0xF18          ; u32, this page's physical address
%define PARAM_GDTR   0xF20          ; u16 limit, u32 base

BITS 16
org 0

trampoline_start:
    cli

    ; DS = ES = SS = CS, so a label here is an offset into this page.
    mov ax, cs
    mov ds, ax
    mov es, ax
    mov ss, ax
    mov sp, 0x0EE0                  ; scratch, below the parameter block

    ; EBX = this page's physical address, from the segment it was started at.
    movzx eax, ax
    shl eax, 4
    mov ebx, eax
    mov [PARAM_PAGE], ebx

    ; GDTR.base = page + gdt
    mov edx, gdt - trampoline_start
    add edx, eax
    mov [PARAM_GDTR + 2], edx
    mov word [PARAM_GDTR], (gdt_end - gdt - 1)
    lgdt [PARAM_GDTR]

    ; The 16 -> 32 far jump target, patched here.
    mov edx, pm32 - trampoline_start
    add edx, eax
    mov dword [far1_ptr], edx

    mov eax, cr0
    or eax, 1
    mov cr0, eax

    ; 0x66 makes the far jump use a 32-bit offset.
    db 0x66, 0xEA
far1_ptr:
    dd 0
    dw 0x08                         ; 32-bit code selector

BITS 32
pm32:
    mov ax, 0x10
    mov ds, ax
    mov es, ax
    mov ss, ax

    ; PAE first: CR3 points at a table the CPU would otherwise read with the
    ; wrong entry format.
    mov eax, cr4
    or eax, 0x20
    mov cr4, eax

    mov eax, [ebx + PARAM_CR3]
    mov cr3, eax

    ; EFER.LME and EFER.NXE. NXE is per CPU, and the kernel's tables set the
    ; no-execute bit on every page that is not code: without it here, the first
    ; fetch after paging is a reserved-bit violation on an AP.
    mov ecx, 0xC0000080
    rdmsr
    or eax, 0x900
    wrmsr

    mov eax, cr0
    or eax, 0x80000000
    mov cr0, eax

    ; The 32 -> 64 far jump target is a *linear* address even though the target
    ; descriptor's base is zero: in long mode the base is ignored, so the offset
    ; has to be the full address.
    mov edx, pm64 - trampoline_start
    add edx, ebx
    mov dword [ebx + far2_ptr - trampoline_start], edx

    db 0xEA
far2_ptr:
    dd 0
    dw 0x18                         ; 64-bit code selector

BITS 64
pm64:
    mov ax, 0x20
    mov ds, ax
    mov es, ax
    mov ss, ax

    mov rsp, [rel param_stack]
    mov edi, [rel param_cpu]        ; a u32: a 64-bit load would pick up the stack
    mov rax, [rel param_entry]
    ; `call`, not `jmp`: a function entered without a return address on the stack
    ; sees the wrong alignment for its first SSE spill. The entry never returns,
    ; but the pushed slot is what makes the ABI hold.
    call rax
    cli
.hang:
    hlt
    jmp .hang

; ---------------------------------------------------------------------------
; Descriptors: flat 4 GiB segments, present, ring 0.
; ---------------------------------------------------------------------------
align 8
gdt:
    dq 0x0000000000000000           ; 0x00 null
    dq 0x00CF9A000000FFFF           ; 0x08 32-bit code, readable
    dq 0x00CF92000000FFFF           ; 0x10 32-bit data
    dq 0x00AF9A000000FFFF           ; 0x18 64-bit code
    dq 0x00CF92000000FFFF           ; 0x20 data
gdt_end:

%if ($ - $$) > PARAM_CR3
    %error "trampoline code runs into its parameter block"
%endif

; The parameter block, at the fixed offsets the boot CPU writes to.
times PARAM_CR3 - ($ - $$) db 0
param_cr3:  dd 0                    ; physical CR3
param_cpu:  dd 0                    ; this CPU's number
param_stack: dq 0                   ; kernel stack top
param_entry: dq 0                   ; kernel entry
param_page: dd 0                    ; written by this code
param_gdtr: dw 0                    ; limit
            dd 0                    ; base
trampoline_end:

%if (trampoline_end - trampoline_start) > 0xF30
    %error "trampoline page too small"
%endif
