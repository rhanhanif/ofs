; ---------------------------------------------------------------------------
; OFS boot — stage 2 (legacy BIOS, real mode)
;
; Loaded by stage 1 at 0000:8000 and entered at 0000:8008 (the first eight bytes
; are a header stage 1 checks). Everything the BIOS path needs happens here:
;
;   1. A20, then "unreal mode": FS gets a flat 4 GiB descriptor so 32-bit
;      offsets can address the whole first 4 GiB while still in real mode. That
;      is what makes it possible to load the kernel at its physical 1 MiB link
;      address using nothing but int 13h reads into a low bounce buffer.
;   2. E820 memory map, VBE framebuffer, ACPI RSDP scan.
;   3. ELF64 kernel loading: the same PT_LOAD walk the UEFI loader does.
;   4. Boot info block construction, including the memory map translation and
;      the CRC-32C, matching specs/boot-protocol.md.
;   5. 4-level page tables with a 4 GiB identity map, then PAE + LME + paging,
;      then a jump to the kernel in long mode.
;
; Low memory layout (physical; 0x1000..0x80000 is free conventional memory that
; no BIOS service uses):
;
;   0x01000  E820 raw entries      128 * 24 = 0x0C00  -> 0x01C00
;   0x02000  OFS mmap entries      128 * 48 = 0x1800  -> 0x03800
;   0x04000  boot info block       0xC0
;   0x05000  VBE controller info   0x200
;   0x05200  VBE mode info         0x100
;   0x05400  VBE mode list copy    0x100
;   0x06000  read bounce buffer    4 KiB               -> 0x07000
;   0x07C00  real-mode stack top (grows down, never below 0x07000)
;   0x08000  this stage            16 KiB              -> 0x0C000
;   0x20000  kernel ELF header page 4 KiB
;   0x70000  page tables          24 KiB              -> 0x76000
;   0x7C000  kernel stack          16 KiB              -> 0x80000
;   0x100000 kernel image (its own link address)
;
; Disk layout: stage 2 occupies LBA 2..33, the kernel starts at LBA 34 and is
; contiguous. The kernel must fit in the reserved area before the partition at
; LBA 4096; scripts/build-bios-image.sh enforces that and fails loudly.
; ---------------------------------------------------------------------------

BITS 16
ORG 0x8000

; Two builds share this file. On a disk, int 13h reads 512-byte sectors and the
; kernel sits at a fixed LBA chosen by scripts/build-bios-image.sh. On an El
; Torito CD the sectors are 2048 bytes and the kernel follows this stage inside
; the boot image, so stage 1 passes that image's start LBA in EDI.
%ifdef CDBOOT
  %define SECTOR_SHIFT  11
  %define SECTOR_BYTES  2048
  %define BOUNCE_SECTORS 2
%else
  %define SECTOR_SHIFT  9
  %define SECTOR_BYTES  512
  %define BOUNCE_SECTORS 8
%endif

KERNEL_LBA      equ 34
E820_BUF        equ 0x1000
E820_MAX        equ 128
MMAP_BUF        equ 0x2000
MMAP_MAX        equ 128
BOOT_INFO       equ 0x4000
VBE_CTRL        equ 0x5000
VBE_MODE        equ 0x5200
VBE_MODES       equ 0x5400
BOUNCE          equ 0x6000
ELF_HDR         equ 0x20000
PML4            equ 0x70000
PDPT            equ 0x71000
PDS             equ 0x72000
KSTACK_TOP      equ 0x80000
LOW_RESERVED    equ 0x100000          ; below 1 MiB stays bootloader-owned

; ---------------------------------------------------------------------------
; Header and entry
; ---------------------------------------------------------------------------

stage2_hdr:
    dd 0x3246534F                    ; "OFS2", checked by stage 1
    dd stage2_end - stage2_hdr

entry:
    cli
    xor ax, ax
    mov ds, ax
    mov es, ax
    mov ss, ax
    mov sp, 0x7C00
    sti

    ; Stage 1 passes the boot drive in DL; keep it before any int that may
    ; clobber the register.
    mov [boot_drive], dl

%ifdef CDBOOT
    ; Boot image sector 0 is stage 1, sectors 1-2 are this stage, and the kernel
    ; starts at sector 3 of the same file. EDI holds the image start LBA.
    mov eax, edi
    add eax, 3
    mov [kernel_lba0], eax
%else
    mov dword [kernel_lba0], KERNEL_LBA
%endif

    call serial_init
    mov si, msg_entry
    call puts

    call a20_enable
    call unreal_enter
    mov si, msg_unreal
    call puts

    call e820_scan
    mov si, msg_e820
    call puts
    movzx eax, word [e820_count]
    call putdec32
    call crlf

    call vbe_init

    call rsdp_find

    call elf_load

    call build_mmap
    mov si, msg_mmap
    call puts
    mov eax, [mmap_count]
    call putdec32
    call crlf

    call build_boot_info

    call build_pages
    mov si, msg_pages
    call puts

    mov si, msg_long
    call puts
    jmp enter_long

; ---------------------------------------------------------------------------
; A20
; ---------------------------------------------------------------------------

a20_enable:
    ; Fast A20 through port 0x92 is present on everything this targets.
    in al, 0x92
    test al, 2
    jnz .verify
    or al, 2
    and al, 0xFE                      ; bit 0 set would reset the machine
    out 0x92, al

.verify:
    push ds
    push es
    push si
    push ax
    push bx

    xor ax, ax
    mov ds, ax
    mov si, 0x0500
    mov ax, [si]                      ; save the word we are about to trash
    push ax

    mov word [si], 0x1234
    mov ax, 0xFFFF
    mov es, ax
    mov bx, 0x0010                    ; FFFF:0010 == linear 0x100000
    cmp word [es:bx], 0x1234
    pop ax
    mov [si], ax                      ; restore
    je .off

    mov si, msg_a20_ok
    call puts
    jmp .done
.off:
    mov si, msg_a20_fail
    call puts
    cli
.halt:
    hlt
    jmp .halt
.done:
    pop bx
    pop ax
    pop si
    pop es
    pop ds
    ret

; ---------------------------------------------------------------------------
; Unreal mode: load FS with a flat 4 GiB data descriptor, then drop back to
; real mode. FS keeps the cached descriptor, so [fs:edi] addresses the whole
; first 4 GiB from 16-bit code.
; ---------------------------------------------------------------------------

unreal_enter:
    push eax
    cli

    ; Keep the firmware's descriptor table: the BIOS still services interrupts
    ; and int 10h/int 13h calls after this point, and those services expect the
    ; GDTR they installed. The flat FS descriptor stays in the segment cache even
    ; after GDTR is restored, which is the whole trick.
    sgdt [bios_gdtr]

    lgdt [gdt_desc]
    mov eax, cr0
    or al, 1
    mov cr0, eax

    mov ax, 0x10
    mov fs, ax

    mov eax, cr0
    and al, 0xFE
    mov cr0, eax
    jmp 0x0000:.back

.back:
    lgdt [bios_gdtr]
    xor ax, ax
    mov ds, ax
    mov es, ax
    mov gs, ax
    sti

    pop eax
    ret

; ---------------------------------------------------------------------------
; E820: ask the BIOS for physical memory ranges, 24 bytes each.
; ---------------------------------------------------------------------------

e820_scan:
    pusha
    push ds
    push es

    xor ax, ax
    mov ds, ax
    mov es, ax
    mov di, E820_BUF
    xor ebx, ebx
    xor bp, bp                        ; entry count
.next:
    mov eax, 0xE820
    mov edx, 0x534D4150               ; "SMAP"
    mov ecx, 24
    mov dword [es:di + 20], 1         ; request the ACPI attribute field
    int 0x15
    jc .done
    cmp eax, 0x534D4150
    jne .done
    cmp bp, E820_MAX
    jae .done
    test ebx, ebx
    jz .last
    add di, 24
    inc bp
    jmp .next
.last:
    inc bp
.done:
    mov [e820_count], bp

    pop es
    pop ds
    popa
    ret

; ---------------------------------------------------------------------------
; VBE: find a linear framebuffer mode we like and set it.
; ---------------------------------------------------------------------------

vbe_init:
    pusha
    push es

    xor ax, ax
    mov es, ax

    ; --- controller info --------------------------------------------------
    mov dword [VBE_CTRL], 0x32454256  ; "VBE2": ask for VBE 2.0+ fields
    mov ax, 0x4F00
    mov di, VBE_CTRL
    int 0x10

    ; VBE calls are allowed to return results in ES:DI and may disturb the
    ; segment registers, so re-establish the flat zero segments before touching
    ; our own data through DS or ES.
    xor bx, bx
    mov ds, bx
    mov es, bx

    cmp ax, 0x004F
    jne .fail
    cmp dword [VBE_CTRL], 0x41534556  ; "VESA"
    jne .fail

    ; --- copy the mode list somewhere with DS = 0 -------------------------
    mov si, [VBE_CTRL + 0x0E]         ; mode list offset
    mov ax, [VBE_CTRL + 0x10]         ; mode list segment
    push ds
    mov ds, ax
    mov di, VBE_MODES
    mov cx, 0
.copy:
    mov ax, [si]
    mov [es:di], ax
    cmp ax, 0xFFFF
    je .copied
    add si, 2
    add di, 2
    inc cx
    cmp cx, 127                       ; never trust the firmware's list length
    jb .copy
    mov word [es:di], 0xFFFF          ; keep the list terminated if truncated
.copied:
    pop ds
    mov [vbe_mode_count], cx

    mov si, msg_vbe_modes
    call puts
    movzx eax, word [vbe_mode_count]
    call putdec32
    call crlf

    ; --- walk the preference list -----------------------------------------
    mov si, vbe_preferred
.pref:
    mov dx, [si]                      ; width
    test dx, dx
    jz .fail                          ; end of list, nothing matched
    mov cx, [si + 2]                  ; height
    push si
    mov bx, VBE_MODES
.mode:
    mov ax, [bx]
    cmp ax, 0xFFFF
    je .next_pref
    push bx
    push dx
    push cx
    call vbe_test_mode                ; in: AX mode, DX width, CX height
    test ax, ax
    jz .no_match
    mov [vbe_mode], ax
    call vbe_set_mode                 ; in: AX mode
    test ax, ax
    jz .no_match
    pop cx
    pop dx
    pop bx
    pop si
    jmp .ok
.no_match:
    pop cx
    pop dx
    pop bx
    add bx, 2
    jmp .mode
.next_pref:
    pop si
    add si, 4
    jmp .pref

.ok:
    xor ax, ax
    mov ds, ax
    mov es, ax
    mov si, msg_vbe_ok
    call puts
    mov eax, [fb_width]
    call putdec32
    mov al, 'x'
    call putc
    mov eax, [fb_height]
    call putdec32
    mov al, 'x'
    call putc
    mov eax, [fb_bpp]
    call putdec32
    call crlf
    pop es
    popa
    ret

.fail:
    xor ax, ax
    mov ds, ax
    mov es, ax
    mov dword [fb_ptr], 0
    mov si, msg_vbe_none
    call puts
    pop es
    popa
    ret

; in: AX = mode number, DX = wanted width, CX = wanted height
; out: AX = mode number on success, 0 on failure
vbe_test_mode:
    pusha
    push es
    mov [vbe_want_w], dx
    mov [vbe_want_h], cx
    mov [vbe_try_mode], ax

    ; VBE 4F01 reads the mode from CX (4F02 takes it in BX, which is why the
    ; two calls do not share a register).
    mov cx, ax
    mov ax, 0x4F01
    xor dx, dx
    mov es, dx
    mov di, VBE_MODE
    int 0x10
    cmp ax, 0x004F
    jne .no

    mov ax, [VBE_MODE + 0x00]         ; attributes
    test ax, 1                        ; supported
    jz .no
    test ax, 0x80                     ; linear framebuffer available
    jz .no
    cmp byte [VBE_MODE + 0x19], 32    ; bits per pixel
    jne .no
    cmp byte [VBE_MODE + 0x1B], 6     ; memory model: direct colour
    jne .no
    mov ax, [VBE_MODE + 0x12]
    cmp ax, [vbe_want_w]
    jne .no
    mov ax, [VBE_MODE + 0x14]
    cmp ax, [vbe_want_h]
    jne .no

    mov ax, [vbe_try_mode]
    mov [vbe_test_ok], ax
    jmp .out
.no:
    mov word [vbe_test_ok], 0
.out:
    pop es
    popa
    mov ax, [vbe_test_ok]
    test ax, ax
    jz .zero
    ret
.zero:
    xor ax, ax
    ret

; in: AX = mode number
; out: AX = nonzero on success; fills the fb_* variables
vbe_set_mode:
    pusha
    push es
    mov [vbe_try_mode], ax

    mov bx, ax
    or bx, 0x4000                     ; request the linear framebuffer
    mov ax, 0x4F02
    xor dx, dx
    mov es, dx
    int 0x10
    cmp ax, 0x004F
    jne .fail

    ; Read the mode info again: the layout fields are authoritative after set.
    mov cx, [vbe_try_mode]
    mov ax, 0x4F01
    mov di, VBE_MODE
    int 0x10
    cmp ax, 0x004F
    jne .fail

    movzx eax, word [VBE_MODE + 0x12]
    mov [fb_width], eax
    movzx eax, word [VBE_MODE + 0x14]
    mov [fb_height], eax
    movzx eax, word [VBE_MODE + 0x10]  ; bytes per scan line
    mov [fb_pitch], eax
    movzx eax, byte [VBE_MODE + 0x19]
    mov [fb_bpp], eax
    mov eax, [VBE_MODE + 0x28]         ; PhysBasePtr
    mov [fb_ptr], eax

    ; Pixel format: the boot info distinguishes "byte 0 is red" (0) from
    ; "byte 0 is blue" (1). With 8-bit components the red field position tells
    ; which one this is: red at bit 16 means blue sits in byte 0.
    xor eax, eax
    cmp byte [VBE_MODE + 0x1F], 8      ; red mask size
    jne .format_done
    cmp byte [VBE_MODE + 0x20], 16     ; red field position
    jne .format_done
    mov eax, 1
.format_done:
    mov [fb_format], eax

    ; The screen is a linear framebuffer now, so BIOS teletype no longer applies.
    mov byte [teletype], 0

    pop es
    popa
    mov ax, 1
    ret
.fail:
    pop es
    popa
    xor ax, ax
    ret

; ---------------------------------------------------------------------------
; ACPI RSDP: scan the BIOS area for the "RSD PTR " signature.
; ---------------------------------------------------------------------------

rsdp_find:
    pusha
    push ds
    push es

    xor ax, ax
    mov ds, ax
    mov es, ax
    mov eax, 0x000E0000
.scan:
    mov edi, eax
    cmp dword [es:edi], 0x20445352    ; "RSD " in little-endian byte order
    jne .next
    cmp dword [es:edi + 4], 0x20525450 ; "PTR "
    jne .next
    mov [rsdp], eax
    jmp .done
.next:
    add eax, 16
    cmp eax, 0x00100000
    jb .scan
.done:
    pop es
    pop ds
    popa
    ret

; ---------------------------------------------------------------------------
; ELF loading
; ---------------------------------------------------------------------------

elf_load:
    pusha

    ; Header plus program headers: 4 KiB covers 8 phdrs with room to spare.
    mov eax, [kernel_lba0]
    mov ecx, ELF_HDR
    mov edx, BOUNCE_SECTORS
    call read_lba

    ; The header sits at 0x20000, which a 16-bit displacement cannot reach, so
    ; address it through EBX: a register forces 32-bit addressing.
    mov ebx, ELF_HDR
    cmp dword [ebx], 0x464C457F        ; 0x7F 'E' 'L' 'F'
    jne .bad_elf
    cmp byte [ebx + 4], 2              ; ELFCLASS64
    jne .bad_elf
    cmp byte [ebx + 5], 1              ; little endian
    jne .bad_elf
    cmp word [ebx + 0x10], 2           ; ET_EXEC
    jne .bad_elf
    cmp word [ebx + 0x12], 0x3E        ; EM_X86_64
    jne .bad_elf

    mov eax, [ebx + 0x18]              ; e_entry (below 4 GiB)
    mov [kernel_entry], eax

    movzx ecx, word [ebx + 0x38]       ; e_phnum
    mov [ph_left], ecx
    movzx eax, word [ebx + 0x36]       ; e_phentsize
    mov [ph_stride], eax
    mov eax, [ebx + 0x20]              ; e_phoff
    add eax, ELF_HDR
    mov [ph_ptr], eax

    mov dword [kernel_base], 0xFFFFFFFF
    mov dword [kernel_end], 0

.one_phdr:
    cmp dword [ph_left], 0
    je .loaded

    mov ebx, [ph_ptr]
    cmp dword [ebx], 1                 ; PT_LOAD
    jne .skip

    ; p_paddr must stay below 4 GiB: the identity map covers exactly that.
    mov eax, [ebx + 0x1C]              ; p_paddr high dword
    test eax, eax
    jnz .bad_elf

    mov edi, [ebx + 0x18]              ; p_paddr
    mov esi, [ebx + 0x20]              ; p_filesz
    add esi, edi
    cmp esi, [kernel_end]
    jbe .no_file_end
    mov [kernel_end], esi
.no_file_end:
    mov eax, [ebx + 0x28]              ; p_memsz
    add eax, edi
    cmp eax, [kernel_end]
    jbe .no_mem_end
    mov [kernel_end], eax
.no_mem_end:
    cmp edi, [kernel_base]
    jae .no_base
    mov [kernel_base], edi
.no_base:

    ; Copy the file contents to p_paddr, then zero the .bss tail.
    mov eax, [ebx + 0x08]              ; p_offset
    mov ecx, [ebx + 0x20]              ; p_filesz
    mov edi, [ebx + 0x18]              ; p_paddr
    test ecx, ecx
    jz .zero_tail
    call load_range

.zero_tail:
    mov ebx, [ph_ptr]
    mov edi, [ebx + 0x18]
    add edi, [ebx + 0x20]
    mov ecx, [ebx + 0x28]
    sub ecx, [ebx + 0x20]
    test ecx, ecx
    jz .skip
    call zero_range

.skip:
    mov eax, [ph_stride]
    add [ph_ptr], eax
    dec dword [ph_left]
    jmp .one_phdr

.loaded:
    mov si, msg_elf_ok
    call puts
    mov eax, [kernel_base]
    call puthex32
    mov si, msg_dots
    call puts
    mov eax, [kernel_end]
    call puthex32
    call crlf
    popa
    ret

.bad_elf:
    mov si, msg_elf_bad
    call puts
    cli
.halt:
    hlt
    jmp .halt

; in: EAX = file offset, ECX = byte count, EDI = destination (32-bit physical)
load_range:
    push eax
    push ebx
    push ecx
    push edi

.next:
    test ecx, ecx
    jz .done

    mov ebx, eax
    and ebx, SECTOR_BYTES - 1         ; offset inside the current sector
    jnz .single
    cmp ecx, 4096
    jb .single

    ; Whole 4 KiB: one full-buffer read into the bounce buffer.
    mov edx, eax
    shr edx, SECTOR_SHIFT
    add edx, [kernel_lba0]
    push eax
    push ecx
    push edi
    mov eax, edx
    mov ecx, BOUNCE
    mov edx, BOUNCE_SECTORS
    call read_lba
    pop edi
    pop ecx
    pop eax

    push eax
    push ecx
    push edi
    mov esi, BOUNCE
    mov ecx, 4096
    call copy_flat
    pop edi
    pop ecx
    pop eax

    add eax, 4096
    add edi, 4096
    sub ecx, 4096
    jmp .next

.single:
    mov edx, eax
    shr edx, SECTOR_SHIFT
    add edx, [kernel_lba0]
    push eax
    push ecx
    push edi
    mov eax, edx
    mov ecx, BOUNCE
    mov edx, 1
    call read_lba
    pop edi
    pop ecx
    pop eax

    ; n = min(bytes left in this sector, remaining)
    mov ebx, eax
    and ebx, SECTOR_BYTES - 1
    mov esi, SECTOR_BYTES
    sub esi, ebx
    cmp esi, ecx
    jbe .have_count
    mov esi, ecx
.have_count:
    push eax
    push ecx
    push edi
    add ebx, BOUNCE
    mov ecx, esi
    push esi
    mov esi, ebx
    call copy_flat
    pop esi
    pop edi
    pop ecx
    pop eax

    add eax, esi
    add edi, esi
    sub ecx, esi
    jmp .next

.done:
    pop edi
    pop ecx
    pop ebx
    pop eax
    ret

; in: EDI = destination, ECX = byte count
zero_range:
    push eax
    push ecx
    push edi
    mov edx, ecx
    shr ecx, 2
    xor eax, eax
.z4:
    test ecx, ecx
    jz .ztail
    mov [fs:edi], eax
    add edi, 4
    dec ecx
    jmp .z4
.ztail:
    and edx, 3
    jz .zdone
.zb:
    mov byte [fs:edi], 0
    inc edi
    dec edx
    jnz .zb
.zdone:
    pop edi
    pop ecx
    pop eax
    ret

; in: ESI = source (below 1 MiB), EDI = destination (anywhere below 4 GiB),
;     ECX = bytes. Reads and writes go through FS so both can be 32-bit.
copy_flat:
    push eax
    push ecx
    push edx
    push esi
    push edi
    mov edx, ecx
    shr ecx, 2
.c4:
    test ecx, ecx
    jz .ctail
    mov eax, [fs:esi]
    mov [fs:edi], eax
    add esi, 4
    add edi, 4
    dec ecx
    jmp .c4
.ctail:
    and edx, 3
    jz .cdone
.cb:
    mov al, [fs:esi]
    mov [fs:edi], al
    inc esi
    inc edi
    dec edx
    jnz .cb
.cdone:
    pop edi
    pop esi
    pop edx
    pop ecx
    pop eax
    ret

; in: EAX = LBA, ECX = destination (below 1 MiB), EDX = sector count
read_lba:
    pusha
    mov [dap_dest], ecx
    mov [dap_lba], eax
    mov [dap_count], dx
.loop:
    cmp word [dap_count], 0
    je .done
    mov ax, [dap_count]
    cmp ax, BOUNCE_SECTORS            ; never read past the 4 KiB bounce buffer
    jbe .chunk
    mov ax, BOUNCE_SECTORS
.chunk:
    mov [dap_chunk], ax
    mov [dap + 2], ax

    ; DAP wants a real-mode segment:offset pair. Split the linear destination
    ; into "paragraph << 4" plus the leftover low four bits; using the full low
    ; 16 bits as the offset would add the address twice.
    mov eax, [dap_dest]
    mov edx, eax
    and eax, 0xF
    mov [dap + 4], ax
    shr edx, 4
    mov [dap + 6], dx

    mov eax, [dap_lba]
    mov [dap + 8], eax
    mov dword [dap + 12], 0

    mov si, dap
    mov dl, [boot_drive]
    mov ah, 0x42
    int 0x13
    jc .fail

    xor ax, ax
    mov ds, ax
    mov es, ax

    movzx eax, word [dap_chunk]
    add [dap_lba], eax
    shl eax, SECTOR_SHIFT             ; bytes
    add [dap_dest], eax
    mov ax, [dap_chunk]
    sub [dap_count], ax
    jmp .loop
.fail:
    mov si, msg_disk_fail
    call puts
    cli
.halt:
    hlt
    jmp .halt
.done:
    popa
    ret

; ---------------------------------------------------------------------------
; Memory map translation (specs/boot-protocol.md §3)
; ---------------------------------------------------------------------------

build_mmap:
    pusha
    push es

    xor ax, ax
    mov es, ax
    mov dword [mmap_count], 0

    ; The kernel window is [1 MiB, align_up(kernel_end, 2 MiB)). Splitting on
    ; those two boundaries keeps the kernel's own image from being reported as
    ; usable RAM, which would let the frame allocator hand out the running
    ; kernel; everything below 1 MiB is bootloader-owned and never allocated.
    mov eax, [kernel_end]
    add eax, 0x1FFFFF
    and eax, 0xFFE00000
    mov [kernel_win_end], eax

    mov si, E820_BUF
    mov cx, [e820_count]
.entry:
    test cx, cx
    jz .done
    push cx

    cmp dword [si + 4], 0             ; base above 4 GiB: no split needed
    jne .copy_through

    mov eax, [si + 16]                ; E820 type
    call map_type                     ; -> EBX = OFS type
    mov eax, [si + 0]                 ; base
    mov ecx, [si + 8]                 ; length
    call emit_split
    jmp .next
.copy_through:
    mov eax, [si + 16]
    call map_type
    mov eax, [si + 0]
    mov ecx, [si + 8]
    call emit_entry64

.next:
    add si, 24
    pop cx
    dec cx
    jmp .entry

.done:
    ; The framebuffer is MMIO: give it its own type so nothing mistakes it for
    ; allocatable RAM, even if the firmware called the range usable.
    mov eax, [fb_ptr]
    test eax, eax
    jz .finish
    mov ecx, [fb_pitch]
    imul ecx, [fb_height]
    call mark_type_range
.finish:
    pop es
    popa
    ret

; in: EAX = E820 type -> EBX = OFS type (EAX preserved)
map_type:
    mov ebx, 2
    cmp eax, 1
    jne .not_usable
    mov ebx, 1
    ret
.not_usable:
    cmp eax, 3
    jne .not_reclaim
    mov ebx, 3
    ret
.not_reclaim:
    cmp eax, 4
    jne .done
    mov ebx, 4
    ret
.done:
    ret

; in: EAX = base, ECX = length, EBX = OFS type (entry entirely below 4 GiB)
emit_split:
    pusha
    mov [emit_base], eax
    mov [emit_len], ecx
    mov [emit_type], ebx
    test ecx, ecx
    jz .done

    mov edx, eax
    add edx, ecx                      ; EDX = end
    jnc .end_ok
    ; A region crossing 4 GiB cannot be described with 32-bit pieces; clamping at
    ; the top of the identity map is safer than wrapping around to a low address.
    mov edx, 0xFFFFF000
.end_ok:
    mov [emit_end], edx

    ; --- piece 1: [base, min(end, 1 MiB)) as bootloader memory
    mov eax, [emit_base]
    cmp eax, LOW_RESERVED
    jae .piece2
    mov ecx, [emit_end]
    cmp ecx, LOW_RESERVED
    jbe .p1_len
    mov ecx, LOW_RESERVED
.p1_len:
    sub ecx, eax
    jbe .piece2
    mov ebx, 6
    call emit_piece

.piece2:
    ; --- piece 2: [max(base, 1 MiB), min(end, win_end)) as the kernel image
    mov eax, [emit_base]
    cmp eax, LOW_RESERVED
    jae .p2_start
    mov eax, LOW_RESERVED
.p2_start:
    mov ecx, [emit_end]
    cmp ecx, [kernel_win_end]
    jbe .p2_end
    mov ecx, [kernel_win_end]
.p2_end:
    sub ecx, eax
    jbe .piece3
    mov ebx, 7
    call emit_piece

.piece3:
    ; --- piece 3: [max(base, win_end), end) with the original type
    mov eax, [emit_base]
    mov ecx, [emit_end]
    mov edx, [kernel_win_end]
    cmp eax, edx
    jae .p3_start
    mov eax, edx
.p3_start:
    sub ecx, eax
    jbe .done
    mov ebx, [emit_type]
    call emit_piece
.done:
    popa
    ret

; in: EAX = base, ECX = length, EBX = OFS type. Writes one 48-byte entry.
emit_piece:
    pusha
    test ecx, ecx
    jz .done
    cmp dword [mmap_count], MMAP_MAX
    jae .done

    mov edi, MMAP_BUF
    mov edx, [mmap_count]
    imul edx, 48
    add edi, edx

    mov [fs:edi + 0], eax
    mov dword [fs:edi + 4], 0
    mov [fs:edi + 8], ecx
    mov dword [fs:edi + 12], 0
    mov [fs:edi + 16], ebx
    mov dword [fs:edi + 20], 0

    push edi
    add edi, 24
    mov ecx, 6
.zero:
    mov dword [fs:edi], 0
    add edi, 4
    dec ecx
    jnz .zero
    pop edi

    cmp ebx, 1                        ; usable RAM: cacheable, writable, executable
    jne .no_attr
    mov dword [fs:edi + 20], 7
.no_attr:
    inc dword [mmap_count]
.done:
    popa
    ret

; in: EAX = base low, ECX = length low, EBX = OFS type. High halves come from
; the E820 entry at DS:SI, which the caller has not advanced yet.
emit_entry64:
    pusha
    cmp dword [mmap_count], MMAP_MAX
    jae .done

    mov edi, MMAP_BUF
    mov edx, [mmap_count]
    imul edx, 48
    add edi, edx

    mov [fs:edi + 0], eax
    mov eax, [si + 4]
    mov [fs:edi + 4], eax
    mov [fs:edi + 8], ecx
    mov eax, [si + 12]
    mov [fs:edi + 12], eax
    mov [fs:edi + 16], ebx
    mov dword [fs:edi + 20], 0

    push edi
    add edi, 24
    mov ecx, 6
.zero:
    mov dword [fs:edi], 0
    add edi, 4
    dec ecx
    jnz .zero
    pop edi

    cmp ebx, 1
    jne .no_attr
    mov dword [fs:edi + 20], 7
.no_attr:
    inc dword [mmap_count]
.done:
    popa
    ret

; in: EAX = start, ECX = length -> mark every overlapping entry as type 8
mark_type_range:
    pusha
    mov [mark_start], eax
    add eax, ecx
    mov [mark_end], eax

    mov edi, MMAP_BUF
    mov cx, word [mmap_count]
.loop:
    test cx, cx
    jz .done
    mov eax, [fs:edi + 0]
    mov edx, [fs:edi + 8]
    add edx, eax
    cmp eax, [mark_end]
    jae .next
    cmp edx, [mark_start]
    jbe .next
    mov dword [fs:edi + 16], 8
.next:
    add edi, 48
    dec cx
    jmp .loop
.done:
    popa
    ret

; ---------------------------------------------------------------------------
; Boot info block
; ---------------------------------------------------------------------------

build_boot_info:
    pusha

    mov edi, BOOT_INFO
    mov ecx, 0xC0 / 4
    xor eax, eax
.clear:
    mov [fs:edi], eax
    add edi, 4
    dec ecx
    jnz .clear

    mov dword [BOOT_INFO + 0x00], 0x4F465342   ; "OFSB"
    mov word  [BOOT_INFO + 0x04], 1            ; version
    mov word  [BOOT_INFO + 0x06], 0            ; flags
    mov dword [BOOT_INFO + 0x08], 0xC0         ; size
    mov dword [BOOT_INFO + 0x0C], 0            ; checksum, filled last
    mov dword [BOOT_INFO + 0x10], MMAP_BUF
    mov dword [BOOT_INFO + 0x14], 0
    mov eax, [mmap_count]
    mov [BOOT_INFO + 0x18], eax
    mov dword [BOOT_INFO + 0x1C], 48

    mov eax, [fb_ptr]
    mov [BOOT_INFO + 0x20], eax
    mov dword [BOOT_INFO + 0x24], 0
    mov eax, [fb_width]
    mov [BOOT_INFO + 0x28], eax
    mov eax, [fb_height]
    mov [BOOT_INFO + 0x2C], eax
    mov eax, [fb_pitch]
    mov [BOOT_INFO + 0x30], eax
    mov eax, [fb_bpp]
    mov [BOOT_INFO + 0x34], eax
    mov eax, [fb_format]
    mov [BOOT_INFO + 0x38], eax
    mov dword [BOOT_INFO + 0x3C], 0

    mov eax, [rsdp]
    mov [BOOT_INFO + 0x40], eax
    mov dword [BOOT_INFO + 0x44], 0
    mov dword [BOOT_INFO + 0x48], 0            ; smbios: not scanned yet
    mov dword [BOOT_INFO + 0x4C], 0
    mov dword [BOOT_INFO + 0x50], 0            ; cmdline: none
    mov dword [BOOT_INFO + 0x54], 0
    mov dword [BOOT_INFO + 0x58], 0
    movzx eax, byte [boot_drive]
    mov [BOOT_INFO + 0x5C], eax

    mov dword [BOOT_INFO + 0x60], 0            ; initrd: none
    mov dword [BOOT_INFO + 0x64], 0
    mov dword [BOOT_INFO + 0x68], 0
    mov dword [BOOT_INFO + 0x6C], 0

    mov eax, [kernel_base]
    mov [BOOT_INFO + 0x70], eax
    mov dword [BOOT_INFO + 0x74], 0
    mov eax, [kernel_end]
    mov [BOOT_INFO + 0x78], eax
    mov dword [BOOT_INFO + 0x7C], 0

    mov esi, BOOT_INFO
    mov ecx, 0xC0
    call crc32c
    mov [BOOT_INFO + 0x0C], eax

    mov si, msg_info
    call puts
    mov si, msg_fb
    call puts
    mov eax, [fb_ptr]
    call puthex32
    mov si, msg_rsdp
    call puts
    mov eax, [rsdp]
    call puthex32
    call crlf

    popa
    ret

; in: ESI = data, ECX = length -> EAX = CRC-32C
crc32c:
    push ebx
    push edx
    push ecx
    push esi
    mov eax, 0xFFFFFFFF
.byte:
    test ecx, ecx
    jz .done
    movzx edx, byte [fs:esi]
    xor eax, edx
    mov ebx, 8
.bit:
    mov edx, eax
    and edx, 1
    shr eax, 1
    test edx, edx
    jz .no_xor
    xor eax, 0x82F63B78
.no_xor:
    dec ebx
    jnz .bit
    inc esi
    dec ecx
    jmp .byte
.done:
    not eax
    pop esi
    pop ecx
    pop edx
    pop ebx
    ret

; ---------------------------------------------------------------------------
; Page tables: identity map of the first 4 GiB with 2 MiB pages.
; ---------------------------------------------------------------------------

build_pages:
    pusha

    mov edi, PML4
    mov ecx, (PDS + 4 * 4096 - PML4) / 4
    xor eax, eax
.zero:
    mov [fs:edi], eax
    add edi, 4
    dec ecx
    jnz .zero

    mov edi, PML4
    mov eax, PDPT | 3
    mov [fs:edi], eax

    mov edi, PDPT
    mov eax, PDS | 3
    mov ecx, 4
.pdpt:
    mov [fs:edi], eax
    add eax, 4096
    add edi, 8
    dec ecx
    jnz .pdpt

    mov edi, PDS
    xor edx, edx
    mov ecx, 2048
.pd:
    mov eax, edx
    or eax, 0x83                      ; present | writable | 2 MiB page
    mov [fs:edi], eax
    mov dword [fs:edi + 4], 0
    add edx, 0x200000
    add edi, 8
    dec ecx
    jnz .pd

    popa
    ret

; ---------------------------------------------------------------------------
; Long mode
; ---------------------------------------------------------------------------

enter_long:
    cli
    lgdt [gdt_desc]

    mov eax, cr0
    or al, 1                          ; PE
    mov cr0, eax
    jmp 0x08:pm_start

BITS 32
pm_start:
    mov ax, 0x10
    mov ds, ax
    mov es, ax
    mov fs, ax
    mov gs, ax
    mov ss, ax
    mov esp, 0x7C00

    mov eax, cr4
    or eax, 0x20                      ; PAE is required for long mode paging
    mov cr4, eax

    mov ecx, 0xC0000080
    rdmsr
    or eax, 0x900                     ; LME (bit 8) and NXE (bit 11)
    wrmsr

    mov eax, PML4
    mov cr3, eax

    mov eax, cr0
    or eax, 0x80000001                ; PG | PE
    mov cr0, eax
    jmp 0x18:long_start

BITS 64
long_start:
    mov ax, 0x10
    mov ds, ax
    mov es, ax
    mov fs, ax
    mov gs, ax
    mov ss, ax
    mov rsp, KSTACK_TOP
    mov rdi, BOOT_INFO
    mov eax, [rel kernel_entry]
    jmp rax

; Back to real-mode assembly: BITS is an assembler directive, and everything
; below is reached only from 16-bit code.
BITS 16

; ---------------------------------------------------------------------------
; Serial + formatting helpers
; ---------------------------------------------------------------------------

serial_init:
    pusha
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
    popa
    ret

; AL = character
putc:
    pusha
    mov [putc_char], al
    cmp byte [teletype], 0
    je .serial
    push ds                     ; int 10h is allowed to disturb DS
    mov ah, 0x0E
    mov bx, 0x0007
    int 0x10                    ; teletype: valid only while in text mode
    pop ds
.serial:
    mov al, [putc_char]
    mov dx, 0x3F8
    out dx, al
    popa
    ret

; DS:SI = NUL-terminated string
puts:
    pusha
.next:
    lodsb
    test al, al
    jz .done
    call putc
    jmp .next
.done:
    popa
    ret

crlf:
    mov si, msg_crlf
    call puts
    ret

; EAX as 0x + 8 hex digits
puthex32:
    pusha
    mov ebx, eax
    mov al, '0'
    call putc
    mov al, 'x'
    call putc
    mov ecx, 8
.digit:
    rol ebx, 4
    mov eax, ebx
    and eax, 0xF
    cmp eax, 10
    jb .num
    add eax, 'a' - 10
    jmp .out
.num:
    add eax, '0'
.out:
    call putc
    dec ecx
    jnz .digit
    popa
    ret

; EAX as unsigned decimal
putdec32:
    pusha
    mov ebx, 10
    xor ecx, ecx
    test eax, eax
    jnz .divide
    mov al, '0'
    call putc
    popa
    ret
.divide:
    xor edx, edx
    div ebx
    push edx
    inc ecx
    test eax, eax
    jnz .divide
.emit:
    pop eax
    add al, '0'
    call putc
    dec ecx
    jnz .emit
    popa
    ret

; ---------------------------------------------------------------------------
; Data
; ---------------------------------------------------------------------------

bios_gdtr:      times 6 db 0
boot_drive:     db 0
teletype:       db 1
putc_char:      db 0
e820_count:     dw 0
mmap_count:     dd 0
rsdp:           dd 0
fb_ptr:         dd 0
fb_width:       dd 0
fb_height:      dd 0
fb_pitch:       dd 0
fb_bpp:         dd 0
fb_format:      dd 0
vbe_mode:       dw 0
vbe_mode_count: dw 0
vbe_try_mode:   dw 0
vbe_test_ok:    dw 0
vbe_want_w:     dw 0
vbe_want_h:     dw 0
kernel_lba0:    dd 0
kernel_entry:   dd 0x100000
kernel_base:    dd 0
kernel_end:     dd 0
kernel_win_end: dd 0
ph_ptr:         dd 0
ph_left:        dd 0
ph_stride:      dd 0
emit_base:      dd 0
emit_len:       dd 0
emit_end:       dd 0
emit_type:      dd 0
mark_start:     dd 0
mark_end:       dd 0
dap_dest:       dd 0
dap_lba:        dd 0
dap_count:      dw 0
dap_chunk:      dw 0

dap:
    db 0x10, 0
    dw 0
    dw 0
    dw 0
    dq 0

; Mode preferences, best first. 1024x768 is the classic BIOS choice and keeps
; the console at 102x48 cells; the rest are fallbacks.
vbe_preferred:
    dw 1024, 768
    dw 1280, 800
    dw 800, 600
    dw 640, 480
    dw 0, 0

; GDT: null, flat 32-bit code, flat data, 64-bit code.
align 8, db 0
gdt:
    dq 0
    dw 0xFFFF, 0x0000
    db 0x00, 0x9A, 0xCF, 0x00
    dw 0xFFFF, 0x0000
    db 0x00, 0x92, 0xCF, 0x00
    dw 0x0000, 0x0000
    db 0x00, 0x9A, 0x20, 0x00
gdt_end:
gdt_desc:
    dw gdt_end - gdt - 1
    dd gdt

msg_entry:     db "[ofs-bios] stage 2 entered", 13, 10, 0
msg_unreal:    db "[ofs-bios] a20 + unreal mode ready", 13, 10, 0
msg_a20_ok:    db "[ofs-bios] a20 verified", 13, 10, 0
msg_a20_fail:  db "[ofs-bios] FATAL: a20 gate will not open", 13, 10, 0
msg_e820:      db "[ofs-bios] e820 entries ", 0
msg_vbe_ok:    db "[ofs-bios] vbe ", 0
msg_vbe_modes: db "[ofs-bios] vbe modes ", 0
msg_vbe_none:  db "[ofs-bios] vbe: no linear framebuffer, serial only", 13, 10, 0
msg_elf_ok:    db "[ofs-bios] kernel loaded ", 0
msg_elf_bad:   db "[ofs-bios] FATAL: kernel elf is not loadable here", 13, 10, 0
msg_dots:      db " .. ", 0
msg_disk_fail: db "[ofs-bios] FATAL: disk read failed", 13, 10, 0
msg_mmap:      db "[ofs-bios] memory map entries ", 0
msg_info:      db "[ofs-bios] boot info built, ", 0
msg_fb:        db "framebuffer ", 0
msg_rsdp:      db " rsdp ", 0
msg_pages:     db "[ofs-bios] page tables ready", 13, 10, 0
msg_long:      db "[ofs-bios] entering long mode", 13, 10, 0
msg_crlf:      db 13, 10, 0


stage2_end:
