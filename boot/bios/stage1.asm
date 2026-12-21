; ---------------------------------------------------------------------------
; OFS boot — stage 1 (MBR)
;
; The BIOS loads this sector to 0000:7C00 and jumps to it with the boot drive in
; DL. Its only job is to load stage 2 and jump to it: everything interesting
; (E820, VBE, ELF loading, long mode) lives there, because 446 bytes of code is
; not enough room for any of it.
;
; Disk layout assumed by both stages (see scripts/build-image.sh):
;
;   LBA 0                     this MBR, with a FAT32 partition entry at LBA 4096
;   LBA 1                     unused (room for the partition table / future use)
;   LBA 2 .. 2+N-1            stage 2, contiguous, N sectors (max 32)
;   LBA 34 ..                 kernel ELF, contiguous (see stage2.asm)
;
; Only int 13h extensions (EDD, AH=42h) are used. Every BIOS this targets
; supports them; the CHS fallback was deliberately dropped rather than shipped
; untested, and a BIOS without EDD reports a clear message instead of hanging.
; ---------------------------------------------------------------------------

BITS 16
ORG 0x7C00

STAGE2_LBA      equ 2
STAGE2_SECTORS  equ 32                  ; 16 KiB, asserted by the build
STAGE2_SEG      equ 0x0800              ; 0000:8000, just past the MBR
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

    ; Serial diagnostics first: if the rest fails, there is still a log.
    call serial_init
    mov si, msg_stage1
    call puts

    ; --- EDD present? ------------------------------------------------------
    mov ah, 0x41
    mov bx, 0x55AA
    mov dl, [boot_drive]
    int 0x13
    jc .no_edd
    cmp bx, 0xAA55
    jne .no_edd

    ; --- load stage 2 ------------------------------------------------------
    mov word [dap + 2], STAGE2_SECTORS
    mov word [dap + 4], STAGE2_SEG * 16   ; offset
    mov word [dap + 6], 0                 ; segment
    mov dword [dap + 8], STAGE2_LBA

    mov si, dap
    mov ah, 0x42
    mov dl, [boot_drive]
    int 0x13
    jc .read_fail

    ; --- verify it is ours and hand over -----------------------------------
    ; Stage 2 starts with an 8-byte header (magic, size), so the entry point is
    ; header + 8. The boot drive is passed on in DL, as the BIOS did for us.
    cmp dword [STAGE2_SEG * 16], STAGE2_MAGIC
    jne .bad_magic

    mov si, msg_handoff
    call puts
    mov dl, [boot_drive]
    jmp 0x0000:STAGE2_SEG * 16 + 8

.no_edd:
    mov si, msg_no_edd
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
; Serial helpers (COM1, 38400 8N1). Also mirrored to the BIOS teletype so the
; failure is visible on screen; int 10h needs a booted video mode, which the
; BIOS guarantees at this point.
; ---------------------------------------------------------------------------

serial_init:
    mov dx, 0x3F9
    xor al, al
    out dx, al                  ; no interrupts
    mov dx, 0x3FB
    mov al, 0x80
    out dx, al                  ; DLAB on
    mov dx, 0x3F8
    mov al, 0x03
    out dx, al                  ; 38400 baud
    mov dx, 0x3F9
    xor al, al
    out dx, al
    mov dx, 0x3FB
    mov al, 0x03
    out dx, al                  ; 8N1
    mov dx, 0x3FA
    mov al, 0xC7
    out dx, al                  ; FIFO on
    mov dx, 0x3FC
    mov al, 0x03
    out dx, al                  ; DTR + RTS
    ret

putc:
    push ax
    push dx
    mov ah, 0x0E
    mov bx, 0x0007
    int 0x10                    ; teletype, also advances the cursor
    pop dx
    pop ax
    push ax
    push dx
    mov dx, 0x3F8
    out dx, al
    pop dx
    pop ax
    ret

puts:
    push si
    push ax
.next:
    lodsb
    test al, al
    jz .done
    call putc
    jmp .next
.done:
    pop ax
    pop si
    ret

; ---------------------------------------------------------------------------
; Data
; ---------------------------------------------------------------------------

boot_drive: db 0

dap:
    db 0x10, 0
    dw 0                        ; sector count, filled in above
    dw 0                        ; offset
    dw 0                        ; segment
    dq 0                        ; LBA

msg_stage1:     db "[ofs-bios] stage 1 (mbr) entered", 13, 10, 0
msg_handoff:    db "[ofs-bios] stage 2 loaded, jumping", 13, 10, 0
msg_no_edd:     db "[ofs-bios] FATAL: bios has no int13h extensions", 13, 10, 0
msg_read_fail:  db "[ofs-bios] FATAL: cannot read stage 2", 13, 10, 0
msg_bad_magic:  db "[ofs-bios] FATAL: stage 2 magic mismatch", 13, 10, 0

; ---------------------------------------------------------------------------
; Partition table and boot signature
; ---------------------------------------------------------------------------

times 446 - ($ - $$) db 0

; Partition 1: FAT32 LBA, active, starts at LBA 4096. Type 0x0C is understood by
; every firmware and by every tool that writes USB sticks. The start is 2 MiB in,
; which leaves the contiguous kernel area before it room to grow.
partition_table:
    db 0x80                     ; bootable
    db 0x00, 0x02, 0x00         ; start CHS (placeholder, LBA is authoritative)
    db 0x0C                     ; type: FAT32 LBA
    db 0xFE, 0xFF, 0xFF         ; end CHS (placeholder)
    dd 4096                     ; start LBA
    dd 0                        ; sector count, patched by the image builder

times 510 - ($ - $$) db 0
dw 0xAA55
