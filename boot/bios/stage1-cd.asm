; ---------------------------------------------------------------------------
; OFS boot — stage 1 for El Torito CDs
;
; A CD is not a disk: int 13h reads 2048-byte sectors from it, and there is no
; MBR to fix a layout in. So this stage asks the ISO 9660 boot record where its
; own boot image starts, then loads stage 2 from the sectors right after it.
;
; Layout of the El Torito boot image file, built by scripts/build-iso.sh:
;
;   sector 0        this stage, loaded by the BIOS at 0x7C00
;   sector 1..2     stage 2 (CD build), loaded here at 0000:8000
;   sector 3..      the kernel ELF, loaded by stage 2
;
; 512 bytes is the whole budget, so this is serial-only and does no chunking:
; every read is one int 13h call for at most two sectors.
; ---------------------------------------------------------------------------

BITS 16
ORG 0x7C00

ISO_LBA         equ 17                  ; Boot Record Volume Descriptor
BRVD            equ 0x5000
CATALOG         equ 0x5200
STAGE2_SEG      equ 0x0800              ; 0000:8000
STAGE2_SECTORS  equ 2                   ; 4096 bytes, asserted by the build
STAGE2_MAGIC    equ 0x3246534F          ; "OFS2"

start:
    cli
    xor ax, ax
    mov ds, ax
    mov es, ax
    mov ss, ax
    mov sp, 0x7C00
    sti

    mov [boot_drive], dl

    call serial_init
    mov si, msg_entry
    call puts

    ; --- Boot Record Volume Descriptor ------------------------------------
    mov eax, ISO_LBA
    mov ecx, BRVD
    mov edx, 1
    call read_cd
    jz .no_catalog
    cmp dword [BRVD + 1], 0x30304443    ; "CD00"
    jne .not_iso

    ; --- boot catalog, then the default entry ------------------------------
    mov eax, [BRVD + 0x47]
    mov ecx, CATALOG
    mov edx, 1
    call read_cd
    jz .no_catalog
    cmp byte [CATALOG + 0x20], 0x88     ; bootable, valid entry
    jne .no_catalog

    ; Stage 2 needs to know where this boot image starts, because the kernel
    ; follows inside it. A register is cleaner than a magic memory address:
    ; stage 2 is entered by a far jump, which does not touch the GPRs.
    mov edi, [CATALOG + 0x28]           ; boot image start LBA

    ; --- stage 2 ----------------------------------------------------------
    lea eax, [edi + 1]                  ; the sector after this boot sector
    mov ecx, STAGE2_SEG * 16
    mov edx, STAGE2_SECTORS
    call read_cd
    jz .read_fail

    cmp dword [STAGE2_SEG * 16], STAGE2_MAGIC
    jne .bad_magic

    mov si, msg_handoff
    call puts
    mov dl, [boot_drive]                ; boot drive in DL, image LBA in EDI
    jmp 0x0000:STAGE2_SEG * 16 + 8

.no_catalog:
    mov si, msg_no_catalog
    jmp fail
.not_iso:
    mov si, msg_not_iso
    jmp fail
.read_fail:
    mov si, msg_read_fail
    jmp fail
.bad_magic:
    mov si, msg_bad_magic
fail:
    call puts
    cli
.halt:
    hlt
    jmp .halt

; ---------------------------------------------------------------------------
; EAX = LBA (2048-byte sectors), ECX = destination, EDX = count (<= 2).
; ZF = 0 on success, ZF = 1 on failure.
; ---------------------------------------------------------------------------

read_cd:
    push ebx
    push edx

    mov bx, dx
    mov [cd_dap + 2], bx

    mov ebx, ecx
    and ecx, 0xF
    mov [cd_dap + 4], cx
    shr ebx, 4
    mov [cd_dap + 6], bx

    mov [cd_dap + 8], eax
    mov dword [cd_dap + 12], 0

    mov si, cd_dap
    mov dl, [boot_drive]
    mov ah, 0x42
    int 0x13

    ; The BIOS may disturb DS; everything after this reads through DS.
    pushf
    xor bx, bx
    mov ds, bx
    mov es, bx
    pop bx
    mov ax, bx
    and ax, 1                           ; CF from the call
    xor ax, 1                           ; ZF = 1 means "failed"

    pop edx
    pop ebx
    test ax, ax
    ret

; ---------------------------------------------------------------------------
; Serial helpers
; ---------------------------------------------------------------------------

serial_init:
    mov dx, 0x3F9
    xor al, al
    out dx, al
    mov dx, 0x3FB
    mov al, 0x80
    out dx, al
    mov dx, 0x3F8
    mov al, 0x03
    out dx, al
    mov dx, 0x3F9
    xor al, al
    out dx, al
    mov dx, 0x3FB
    mov al, 0x03
    out dx, al
    mov dx, 0x3FA
    mov al, 0xC7
    out dx, al
    mov dx, 0x3FC
    mov al, 0x03
    out dx, al
    ret

puts:
    push si
    push ax
    push dx
.next:
    lodsb
    test al, al
    jz .done
    mov dx, 0x3F8
    out dx, al
    jmp .next
.done:
    pop dx
    pop ax
    pop si
    ret

; ---------------------------------------------------------------------------
; Data
; ---------------------------------------------------------------------------

boot_drive: db 0

cd_dap:
    db 0x10, 0
    dw 0
    dw 0
    dw 0
    dq 0

msg_entry:      db "[ofs-cd] stage 1 (el torito)", 13, 10, 0
msg_handoff:    db "[ofs-cd] stage 2 loaded", 13, 10, 0
msg_not_iso:    db "[ofs-cd] FATAL: no iso9660", 13, 10, 0
msg_no_catalog: db "[ofs-cd] FATAL: no catalog", 13, 10, 0
msg_read_fail:  db "[ofs-cd] FATAL: read", 13, 10, 0
msg_bad_magic:  db "[ofs-cd] FATAL: magic", 13, 10, 0

times 510 - ($ - $$) db 0
dw 0xAA55
