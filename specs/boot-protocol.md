# Boot Protocol

**Version:** 0.1 · **Status:** draft · **Applies to:** `ofs-boot` (UEFI and
BIOS), `ofs-kernel`

## 1. Scope

Defines how `ofs-boot` transfers control to the kernel, and the read-only data
the kernel receives. Anything not listed here is undefined and MUST NOT be
relied upon.

## 2. Boot info block

The bootloader allocates the block below page-aligned, outside any region the
kernel will use for its own allocator, and passes its physical address in
`%rdi` at kernel entry.

All integers are little-endian. `reserved` fields MUST be zero.

```c
#define OFS_BOOT_MAGIC   0x4F465342u  /* "OFSB" */
#define OFS_BOOT_VERSION 0x0001u

struct ofs_boot_info {
    u32 magic;            /* 0x00  MUST equal OFS_BOOT_MAGIC */
    u16 version;          /* 0x04  MUST be <= OFS_BOOT_VERSION supported by kernel */
    u16 flags;            /* 0x06  bit0: developer mode, bit1: secure boot enabled */
    u32 size;             /* 0x08  total size of this block in bytes */
    u32 checksum;         /* 0x0C  CRC-32C over the whole block with this field zeroed */

    u64 mmap_ptr;         /* 0x10  physical address of memory map array */
    u32 mmap_count;       /* 0x18  number of entries */
    u32 mmap_entry_size;  /* 0x1C  bytes per entry (48) */

    u64 fb_ptr;           /* 0x20  physical address of linear framebuffer, 0 if none */
    u32 fb_width;         /* 0x28  pixels */
    u32 fb_height;        /* 0x2C  pixels */
    u32 fb_pitch;         /* 0x30  bytes per scanline */
    u32 fb_bpp;           /* 0x34  bits per pixel (32 typical) */
    u32 fb_format;        /* 0x38  0=RGBX8888 1=BGRX8888 2=RGB565 3=other */
    u32 fb_flags;         /* 0x3C  bit0: pitch may be changed by kernel */

    u64 acpi_rsdp;        /* 0x40  physical address of RSDP, 0 if absent */
    u64 smbios_ptr;       /* 0x48  physical address of SMBIOS entry point */
    u64 cmdline_ptr;      /* 0x50  physical address of NUL-terminated UTF-8 string */
    u32 cmdline_len;      /* 0x58  length excluding NUL */
    u32 boot_drive;       /* 0x5C  0=none, 1=BIOS drive, 2=EFI handle-based */

    u64 initrd_ptr;       /* 0x60  optional initial filesystem image */
    u64 initrd_len;       /* 0x68  bytes */
    u64 kernel_phys_base; /* 0x70  where the kernel image was loaded */
    u64 kernel_phys_end;  /* 0x78  end of the loaded image */
    u8  reserved[64];     /* 0x80  must be zero */
} __attribute__((packed));   /* size 0xC0 */
```

## 3. Memory map entries

Every entry is **48 bytes**, matching the firmware descriptor stride so the
loader does not have to reallocate. The layout is OFS-defined, not firmware
defined: the loader translates `EFI_MEMORY_DESCRIPTOR` (and E820) into this
form.

```c
struct ofs_mmap_entry {
    u64 base;          /* 0x00  physical start, 4 KiB aligned */
    u64 length;        /* 0x08  bytes, 4 KiB aligned, non-zero */
    u32 type;          /* 0x10  see below */
    u32 attr;          /* 0x14  bit0: cacheable, bit1: writable, bit2: executable */
    u8  reserved[24];  /* 0x18  must be zero */
};                     /* size 0x30 (48) */
```

Firmware translation performed by the loader:

| Firmware | OFS `type` |
|---|---|
| `EfiConventionalMemory`, `EfiLoaderCode/Data`, `EfiBootServicesCode/Data` | 1 |
| `EfiReservedMemoryType`, `EfiMemoryMappedIO`, `EfiMemoryMappedIOPortSpace`, `EfiPalCode`, `EfiPersistentMemory` | 2 |
| `EfiACPIReclaimMemory` | 3 |
| `EfiACPIMemoryNVS` | 4 |
| `EfiUnusableMemory` | 5 |

The loader MUST additionally mark every region it still needs after
`ExitBootServices` as type 6: the boot info block, the memory map itself, the
kernel stack, and any buffer the kernel will read. Regions overlapping the
kernel image are marked type 7, and the firmware framebuffer is marked type 8.

| type | Meaning |
|---|---|
| 1 | Usable RAM |
| 2 | Reserved (firmware) |
| 3 | ACPI reclaimable |
| 4 | ACPI NVS |
| 5 | Unusable / bad memory |
| 6 | Bootloader-owned (boot info, memory map, initrd) |
| 7 | Kernel image (must not be overwritten) |
| 8 | Framebuffer region |

Requirements:

- The map MUST cover the full physical address space up to the highest reported
  address, without gaps that the kernel could mistakenly treat as usable.
- `mmap_ptr` itself MUST be inside a type 6 region.
- The UEFI loader MUST NOT include `EfiLoaderCode`/`EfiBootServicesData` regions
  as type 1 until after `ExitBootServices`.
- The translated map MUST contain at least one type 1 entry on any machine with
  usable RAM. A handoff whose map has no type 1 entry is a loader bug, not an
  empty machine, and the kernel treats it as fatal.

### 3.1 When the loader may translate

The firmware's descriptors are only final once `ExitBootServices` has returned
success. `ExitBootServices` commonly fails the first time because anything that
allocated after `GetMemoryMap` (the boot info block, the kernel stack, a console
print) invalidates the map key; the loader then refreshes the map into the same
buffer and retries.

A translation performed before that point is therefore lost: the refresh
overwrites the buffer with raw firmware records, and the kernel receives
descriptors whose `base` field holds the firmware's *type* number. This is not
hypothetical — it was observed as a kernel reporting zero usable memory.

Therefore:

- The loader MUST translate the descriptors **after** the last successful
  `GetMemoryMap` whose key `ExitBootServices` accepted, that is, after the final
  retry loop, not before it.
- The loader SHOULD report the number of usable entries and the total usable
  size on the serial log after translation, so a bad translation is visible
  without a kernel.
- Fields of the boot info block that describe the map (`mmap_ptr`,
  `mmap_count`, `mmap_entry_size`) and the block checksum MUST be written after
  that translation, and the checksum MUST be the last field written.

## 4. Kernel entry state

| Register | Value |
|---|---|
| `%rdi` | physical address of `ofs_boot_info` |
| `%rsp` | 16 KiB stack, 16-byte aligned, writable, inside type 6 |
| `%cr0` | `PE=1`, `PG=0`, `WP=1` |
| `%cr4` | `PAE=1`, `PGE=1` |
| `%eflags` | `IF=0` (interrupts disabled) |
| long mode | identity mapping of the first 4 GiB, 2 MiB pages |
| other GPRs | 0 |

The kernel MUST replace the identity mapping with its own page tables before
enabling interrupts.

## 5. Firmware specifics

### 5.1 UEFI

- The loader MUST call `ExitBootServices` before jumping. If it fails, retry
  once after re-fetching `GetMemoryMap` (the map key changes when allocations
  happen).
- Runtime services are not available afterwards. The kernel reads ACPI and
  SMBIOS directly from the physical addresses in the boot info.
- The framebuffer from `EFI_GRAPHICS_OUTPUT_PROTOCOL` MUST be left in the mode
  the loader set. A GOP mode change after `ExitBootServices` is impossible.

### 5.2 BIOS

- The loader MUST provide an E820-derived memory map (types mapped to the table
  above), set a VBE linear framebuffer if available, and fall back to VGA text
  mode with `fb_ptr = 0`.
- `boot_drive` carries the BIOS drive number used to load the kernel.
- A20 MUST be enabled and verified before entering protected mode.
- The kernel MUST be loadable with all `p_paddr` values below 4 GiB. The BIOS
  loader reaches physical memory through unreal mode over the first 4 GiB, so a
  segment above that is a hard error, not a silent truncation.
- The BIOS loader MUST leave the firmware descriptor table installed when it
  returns to real mode. Firmware services (`int 10h`, `int 13h`) are called
  after the unreal-mode setup and expect their own `GDTR`; a loader that
  replaces it and does not restore it gets `int 10h` results that look valid but
  describe the wrong mode.
- The BIOS loader MUST NOT call `int 10h` teletype output after setting a VBE
  graphics mode: VBE modes do not support it. Serial output stays valid.
- Any buffer written by a disk read MUST NOT overlap the real-mode stack. A
  4 KiB bounce buffer plus a stack at `0x7C00` is a bug that presents as a hang
  in the middle of loading, after several successful reads.
- The boot info block MUST be byte-for-byte the same shape as in the UEFI path,
  including the CRC-32C, so that the kernel has one code path.

### 5.3 Optical media (El Torito)

A BIOS boot from CD cannot use the disk layout: `int 13h` reads 2048-byte
sectors on optical media, and there is no MBR in which to place a fixed
layout. The distribution image therefore carries two El Torito entries and one
kernel.

- The BIOS boot image MUST discover its own start LBA from the firmware, not
  from a constant: read the ISO 9660 Boot Record Volume Descriptor (sector 17,
  `"CD001"` at offset 1, boot record indicator at offset 6), take the catalog
  LBA from offset `0x47`, and read the boot image start LBA from the default
  entry at offset `0x28`. A hard-coded LBA works only for one exact image.
- Everything the BIOS path reads from the boot image MUST be addressed relative
  to that start LBA, and every sector arithmetic step MUST use the medium's
  sector size. A loader that mixes 512-byte and 2048-byte arithmetic reads the
  wrong sector; a loader that keeps a fixed 8-sector bounce read overruns a
  4 KiB buffer by 12 KiB.
- The boot image MUST place stage 2 contiguously after stage 1 so that stage 1
  can read it with one call, and the kernel after that. Stage 1's load size is
  the size of stage 1 only.
- The UEFI El Torito entry MUST be a FAT image containing
  `\EFI\BOOT\BOOTX64.EFI`, identified as the platform's default boot entry, so
  the firmware reaches the same loader it reaches on an ESP.
- Both entries MUST load the same kernel binary and MUST produce the same boot
  info block.
- The two El Torito entries are what gives the image its two boot paths. The
  image MUST NOT be presented as bootable from a USB stick under BIOS unless an
  isohybrid MBR is installed: a legacy BIOS boots removable media through the
  MBR, not through El Torito, and the sectors are 512 bytes there, while the
  optical path counts in 2048-byte sectors. A distribution that ships only this
  image MUST document that a BIOS USB stick comes from the disk image instead.

## 6. Verification rules (kernel side)

The kernel MUST, in order:

1. Check `magic`, `version <= supported`, `size >= 0xC0`, and CRC-32C.
2. Reject the boot if the memory map does not contain the kernel image region
   or the boot info region.
3. Reject the boot if no usable RAM region exists below 4 GiB.
4. Continue with reduced functionality (serial-only console) if `fb_ptr == 0`.

A failed check MUST print a diagnostic to serial port `0x3F8` if available, then
halt with `hlt` in a loop. It MUST NOT triple-fault silently.

## 7. Compliance tests

| ID | Test |
|---|---|
| `[boot/2.1]` | magic, version and checksum validated; corrupted block rejected |
| `[boot/3.2]` | memory map covers all usable RAM below 4 GiB in QEMU (`-m 2G`) |
| `[boot/4.1]` | entry state matches (register dump on first instruction) |
| `[boot/5.1]` | UEFI boot succeeds after `ExitBootServices` retry path is forced |
| `[boot/5.2]` | BIOS boot works with and without VBE |
