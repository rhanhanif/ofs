//! OFS UEFI bootloader — phase P0.
//!
//! Responsibilities of this slice:
//!   1. reach firmware services from our own PE32+ image (no external crates),
//!   2. read the kernel ELF from the ESP,
//!   3. build the boot info block defined in specs/boot-protocol.md,
//!   4. call `ExitBootServices` and hand control to the kernel.
//!
//! Everything that talks to firmware stops at `ExitBootServices`; after that
//! point only CPU instructions and memory we own are used.

#![no_std]
#![no_main]

use core::arch::asm;
use core::ffi::c_void;
use core::panic::PanicInfo;

// ---------------------------------------------------------------------------
// Firmware types and status codes
// ---------------------------------------------------------------------------

type Handle = *mut c_void;
type Status = usize;

/// Firmware status codes set the high bit to signal failure.
const EFI_ERROR_BIT: Status = 0x8000_0000_0000_0000;

const EFI_ALLOCATE_ANY_PAGES: u32 = 0;
const EFI_LOADER_DATA: u32 = 2;

const EFI_FILE_MODE_READ: u64 = 0x0000_0000_0000_0001;

fn is_error(status: Status) -> bool {
    status & EFI_ERROR_BIT != 0
}

#[repr(C)]
pub struct Guid {
    d1: u32,
    d2: u16,
    d3: u16,
    d4: [u8; 8],
}

const GUID_LOADED_IMAGE: Guid = Guid {
    d1: 0x5B1B_31A1,
    d2: 0x9562,
    d3: 0x11D2,
    d4: [0x8E, 0x3F, 0x00, 0xA0, 0xC9, 0x69, 0x72, 0x3B],
};

const GUID_SIMPLE_FILE_SYSTEM: Guid = Guid {
    d1: 0x964E_5B22,
    d2: 0x6459,
    d3: 0x11D2,
    d4: [0x8E, 0x39, 0x00, 0xA0, 0xC9, 0x69, 0x72, 0x3B],
};

const GUID_FILE_INFO: Guid = Guid {
    d1: 0x0957_6E92,
    d2: 0x6D3F,
    d3: 0x11D2,
    d4: [0x8E, 0x39, 0x00, 0xA0, 0xC9, 0x69, 0x72, 0x3B],
};

const GUID_GRAPHICS_OUTPUT: Guid = Guid {
    d1: 0x9042_A9DE,
    d2: 0x23DC,
    d3: 0x4A38,
    d4: [0x96, 0xFB, 0x7A, 0xDE, 0xD0, 0x80, 0x51, 0x6A],
};

const GUID_ACPI_20_TABLE: Guid = Guid {
    d1: 0x8868_E871,
    d2: 0xE4F1,
    d3: 0x11D3,
    d4: [0xBC, 0x22, 0x00, 0x80, 0xC7, 0x3C, 0x88, 0x81],
};

#[repr(C)]
pub struct TableHeader {
    signature: u64,
    revision: u32,
    header_size: u32,
    crc32: u32,
    reserved: u32,
}

#[repr(C)]
pub struct ConfigurationTable {
    vendor_guid: Guid,
    vendor_table: *mut c_void,
}

#[repr(C)]
pub struct SimpleTextOutput {
    reset: usize,
    output_string: extern "efiapi" fn(*mut SimpleTextOutput, *const u16) -> Status,
    test_string: usize,
    query_mode: usize,
    set_mode: usize,
    set_attribute: usize,
    clear_screen: usize,
    set_cursor_position: usize,
    enable_cursor: usize,
    mode: *mut c_void,
}

/// UEFI boot services table. Entries we do not use are opaque words so that
/// every offset stays correct (UEFI 2.10 §4.4).
#[repr(C)]
pub struct BootServices {
    hdr: TableHeader,
    f: [usize; 44],
}

const BS_ALLOCATE_PAGES: usize = 2;
const BS_GET_MEMORY_MAP: usize = 4;
const BS_ALLOCATE_POOL: usize = 5;
const BS_HANDLE_PROTOCOL: usize = 16;
const BS_EXIT_BOOT_SERVICES: usize = 26;
const BS_LOCATE_PROTOCOL: usize = 37;

#[repr(C)]
pub struct SystemTable {
    hdr: TableHeader,
    firmware_vendor: *const u16,
    firmware_revision: u32,
    _pad0: u32,
    console_in_handle: Handle,
    con_in: *mut c_void,
    console_out_handle: Handle,
    con_out: *mut SimpleTextOutput,
    stderr_handle: Handle,
    std_err: *mut SimpleTextOutput,
    runtime_services: *mut c_void,
    boot_services: *mut BootServices,
    table_entries: usize,
    config_table: *mut ConfigurationTable,
}

#[repr(C)]
pub struct LoadedImage {
    revision: u32,
    _pad: u32,
    parent_handle: Handle,
    system_table: *mut c_void,
    device_handle: Handle,
    file_path: *mut c_void,
    reserved: *mut c_void,
    load_options_size: u32,
    _pad2: u32,
    load_options: *mut c_void,
    image_base: *mut c_void,
    image_size: u64,
    image_code_type: u32,
    image_data_type: u32,
    unload: usize,
}

#[repr(C)]
pub struct FileProtocol {
    revision: u64,
    open: extern "efiapi" fn(*mut FileProtocol, *mut *mut FileProtocol, *const u16, u64, u64) -> Status,
    close: extern "efiapi" fn(*mut FileProtocol) -> Status,
    delete: usize,
    read: extern "efiapi" fn(*mut FileProtocol, *mut usize, *mut u8) -> Status,
    write: usize,
    get_position: usize,
    set_position: usize,
    get_info: extern "efiapi" fn(*mut FileProtocol, *const Guid, *mut usize, *mut u8) -> Status,
    set_info: usize,
    flush: usize,
}

#[repr(C)]
pub struct SimpleFileSystem {
    revision: u64,
    open_volume: extern "efiapi" fn(*mut SimpleFileSystem, *mut *mut FileProtocol) -> Status,
}

/// EFI_GRAPHICS_OUTPUT_MODE_INFORMATION.
///
/// `pixel_information` is an EFI_PIXEL_BITMASK: four u32 masks, 16 bytes in
/// total. Treating it as a single u32 shifts `pixels_per_scan_line` by 12 bytes
/// and silently reports a zero scanline pitch.
#[repr(C)]
pub struct GopModeInfo {
    version: u32,
    horizontal_resolution: u32,
    vertical_resolution: u32,
    pixel_format: u32,
    pixel_information: [u32; 4],
    pixels_per_scan_line: u32,
}

#[repr(C)]
pub struct GopMode {
    max_mode: u32,
    mode: u32,
    info: *mut GopModeInfo,
    size_of_info: usize,
    frame_buffer_base: u64,
    frame_buffer_size: usize,
}

#[repr(C)]
pub struct GraphicsOutput {
    query_mode: usize,
    set_mode: usize,
    blt: usize,
    mode: *mut GopMode,
}

fn as_fn<T: Copy>(slot: usize) -> T {
    // SAFETY: the firmware fills every slot with a valid function pointer of the
    // declared prototype; the caller guarantees the index matches that type.
    unsafe { core::mem::transmute_copy(&slot) }
}

// ---------------------------------------------------------------------------
// Serial console (COM1)
// ---------------------------------------------------------------------------

const COM1: u16 = 0x3F8;

fn outb(port: u16, value: u8) {
    // SAFETY: fixed legacy COM port, no memory touched.
    unsafe {
        asm!("out dx, al", in("dx") port, in("al") value, options(nomem, nostack, preserves_flags));
    }
}

fn serial_init() {
    outb(COM1 + 1, 0x00);
    outb(COM1 + 3, 0x80);
    outb(COM1 + 0, 0x03);
    outb(COM1 + 1, 0x00);
    outb(COM1 + 3, 0x03);
    outb(COM1 + 2, 0xC7);
    outb(COM1 + 4, 0x03);
}

fn print(s: &str) {
    for &byte in s.as_bytes() {
        outb(COM1, byte);
    }
}

fn print_hex(value: u64) {
    print("0x");
    let mut buf = [0u8; 16];
    for i in 0..16 {
        let nibble = ((value >> (60 - i * 4)) & 0xF) as u8;
        buf[i] = if nibble < 10 { b'0' + nibble } else { b'a' + (nibble - 10) };
    }
    for &b in buf.iter() {
        outb(COM1, b);
    }
}

fn print_dec(mut value: u64) {
    if value == 0 {
        outb(COM1, b'0');
        return;
    }
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    while value > 0 {
        i -= 1;
        buf[i] = b'0' + (value % 10) as u8;
        value /= 10;
    }
    for &b in buf[i..].iter() {
        outb(COM1, b);
    }
}

fn con_print(con_out: *mut SimpleTextOutput, s: &str) {
    let mut buf = [0u16; 128];
    let mut len = 0;
    for (i, byte) in s.as_bytes().iter().enumerate() {
        if i >= buf.len() - 1 {
            break;
        }
        buf[i] = *byte as u16;
        len = i + 1;
    }
    buf[len] = 0;
    if !con_out.is_null() {
        // SAFETY: `con_out` is a valid EFI_SIMPLE_TEXT_OUTPUT_PROTOCOL.
        unsafe {
            ((*con_out).output_string)(con_out, buf.as_ptr());
        }
    }
}

// ---------------------------------------------------------------------------
// Boot info block (specs/boot-protocol.md §2)
// ---------------------------------------------------------------------------

const BOOT_MAGIC: u32 = 0x4F46_5342;
const BOOT_VERSION: u16 = 0x0001;
const BOOT_INFO_SIZE: usize = 0xC0;

#[repr(C)]
pub struct BootInfo {
    magic: u32,
    version: u16,
    flags: u16,
    size: u32,
    checksum: u32,
    mmap_ptr: u64,
    mmap_count: u32,
    mmap_entry_size: u32,
    fb_ptr: u64,
    fb_width: u32,
    fb_height: u32,
    fb_pitch: u32,
    fb_bpp: u32,
    fb_format: u32,
    fb_flags: u32,
    acpi_rsdp: u64,
    smbios_ptr: u64,
    cmdline_ptr: u64,
    cmdline_len: u32,
    boot_drive: u32,
    initrd_ptr: u64,
    initrd_len: u64,
    kernel_phys_base: u64,
    kernel_phys_end: u64,
    reserved: [u8; 64],
}

const _: () = assert!(core::mem::size_of::<BootInfo>() == BOOT_INFO_SIZE);

fn crc32c(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0x82F6_3B78 & mask);
        }
    }
    !crc
}

// ---------------------------------------------------------------------------
// ELF64 loading
// ---------------------------------------------------------------------------

#[repr(C)]
struct Elf64Ehdr {
    ident: [u8; 16],
    e_type: u16,
    e_machine: u16,
    e_version: u32,
    e_entry: u64,
    e_phoff: u64,
    e_shoff: u64,
    e_flags: u32,
    e_ehsize: u16,
    e_phentsize: u16,
    e_phnum: u16,
    e_shentsize: u16,
    e_shnum: u16,
    e_shstrndx: u16,
}

#[repr(C)]
struct Elf64Phdr {
    p_type: u32,
    p_flags: u32,
    p_offset: u64,
    p_vaddr: u64,
    p_paddr: u64,
    p_filesz: u64,
    p_memsz: u64,
    p_align: u64,
}

const PT_LOAD: u32 = 1;
const EM_X86_64: u16 = 62;
const ET_EXEC: u16 = 2;

struct LoadedKernel {
    entry: u64,
    base: u64,
    end: u64,
}

fn load_kernel(image: &[u8]) -> Option<LoadedKernel> {
    if image.len() < core::mem::size_of::<Elf64Ehdr>() {
        print("[ofs-boot] ELF: image too small\r\n");
        return None;
    }
    let ehdr = unsafe { &*(image.as_ptr() as *const Elf64Ehdr) };
    if &ehdr.ident[0..4] != b"\x7FELF" || ehdr.ident[4] != 2 || ehdr.ident[5] != 1 {
        print("[ofs-boot] ELF: not a 64-bit little-endian ELF\r\n");
        return None;
    }
    if ehdr.e_type != ET_EXEC || ehdr.e_machine != EM_X86_64 {
        print("[ofs-boot] ELF: expected a static x86_64 executable\r\n");
        return None;
    }

    let mut base = u64::MAX;
    let mut end = 0u64;

    for i in 0..ehdr.e_phnum as usize {
        let off = ehdr.e_phoff as usize + i * ehdr.e_phentsize as usize;
        if off + core::mem::size_of::<Elf64Phdr>() > image.len() {
            print("[ofs-boot] ELF: program header out of bounds\r\n");
            return None;
        }
        let ph = unsafe { &*(image.as_ptr().add(off) as *const Elf64Phdr) };
        if ph.p_type != PT_LOAD {
            continue;
        }
        if ph.p_memsz == 0 {
            continue;
        }
        let dst = ph.p_paddr as *mut u8;
        if ph.p_filesz > 0 {
            if ph.p_offset as usize + ph.p_filesz as usize > image.len() {
                print("[ofs-boot] ELF: segment data out of bounds\r\n");
                return None;
            }
            // SAFETY: the kernel is linked to be identity mapped; the segment
            // destination is plain physical memory below 4 GiB.
            unsafe {
                core::ptr::copy_nonoverlapping(image.as_ptr().add(ph.p_offset as usize), dst, ph.p_filesz as usize);
                if ph.p_memsz > ph.p_filesz {
                    core::ptr::write_bytes(dst.add(ph.p_filesz as usize), 0, (ph.p_memsz - ph.p_filesz) as usize);
                }
            }
        }
        base = base.min(ph.p_paddr);
        end = end.max(ph.p_paddr + ph.p_memsz);
    }

    if base == u64::MAX || end <= base {
        print("[ofs-boot] ELF: no loadable segments\r\n");
        return None;
    }
    if end > 0x1_0000_0000 {
        print("[ofs-boot] ELF: image above 4 GiB is not supported yet\r\n");
        return None;
    }

    Some(LoadedKernel { entry: ehdr.e_entry, base, end })
}

// ---------------------------------------------------------------------------
// Memory map translation (specs/boot-protocol.md §3)
// ---------------------------------------------------------------------------

const MMAP_USABLE: u32 = 1;
const MMAP_RESERVED: u32 = 2;
const MMAP_ACPI_RECLAIM: u32 = 3;
const MMAP_ACPI_NVS: u32 = 4;
const MMAP_UNUSABLE: u32 = 5;
const MMAP_BOOTLOADER: u32 = 6;
const MMAP_KERNEL: u32 = 7;
const MMAP_FRAMEBUFFER: u32 = 8;

fn translate_type(firmware_type: u32) -> u32 {
    match firmware_type {
        1 | 2 | 3 | 4 | 7 => MMAP_USABLE,
        9 => MMAP_ACPI_RECLAIM,
        10 => MMAP_ACPI_NVS,
        8 => MMAP_UNUSABLE,
        _ => MMAP_RESERVED,
    }
}

fn read_u64(buf: *const u8, offset: usize) -> u64 {
    // SAFETY: callers pass a buffer of at least `offset + 8` bytes.
    unsafe { core::ptr::read_unaligned(buf.add(offset) as *const u64) }
}

fn write_u64(buf: *mut u8, offset: usize, value: u64) {
    // SAFETY: as above for writes.
    unsafe { core::ptr::write_unaligned(buf.add(offset) as *mut u64, value) }
}

fn write_u32(buf: *mut u8, offset: usize, value: u32) {
    // SAFETY: as above for writes.
    unsafe { core::ptr::write_unaligned(buf.add(offset) as *mut u32, value) }
}

/// Rewrites the firmware descriptors in place into OFS entries and forces the
/// regions the kernel still needs to their OFS types.
fn translate_memory_map(map: *mut u8, count: usize, stride: usize, reserved: &[(u64, u64)]) {
    for i in 0..count {
        let entry = unsafe { map.add(i * stride) };
        // Firmware descriptor: Type(0) pad, PhysicalStart(8), VirtualStart(16),
        // NumberOfPages(24), Attribute(32).
        let firmware_type = unsafe { core::ptr::read_unaligned(entry as *const u32) };
        let base = read_u64(entry, 8);
        let pages = read_u64(entry, 24);
        let length = pages.saturating_mul(4096);

        let mut ofs_type = translate_type(firmware_type);
        let mut attr = 0u32;
        if ofs_type == MMAP_USABLE {
            attr = 0b111;
        }

        // Force-reserve our own regions regardless of what firmware said.
        for &(rbase, rlen) in reserved.iter() {
            let rend = rbase.saturating_add(rlen);
            let eend = base.saturating_add(length);
            if base < rend && rbase < eend {
                match ofs_type {
                    MMAP_USABLE => ofs_type = MMAP_BOOTLOADER,
                    _ => {}
                }
                let _ = rend;
            }
        }

        // Zero the descriptor, then write the OFS layout.
        unsafe {
            core::ptr::write_bytes(entry, 0, stride);
        }
        write_u64(entry, 0x00, base);
        write_u64(entry, 0x08, length);
        write_u32(entry, 0x10, ofs_type);
        write_u32(entry, 0x14, attr);
    }
}

/// Counts usable entries and pages after translation: a translation bug must be
/// visible in the log, not hidden behind "the allocator found nothing".
fn usable_summary(map: *const u8, count: usize, stride: usize) -> (usize, u64) {
    let mut entries = 0usize;
    let mut pages = 0u64;
    for i in 0..count {
        let entry = unsafe { map.add(i * stride) };
        let kind = unsafe { core::ptr::read_unaligned(entry.add(0x10) as *const u32) };
        if kind == MMAP_USABLE {
            entries += 1;
            pages += read_u64(entry, 0x08) / 4096;
        }
    }
    (entries, pages)
}

/// Marks a byte range with a specific OFS type (used for the kernel and fb).
fn force_type(map: *mut u8, count: usize, stride: usize, range: (u64, u64), kind: u32) {
    for i in 0..count {
        let entry = unsafe { map.add(i * stride) };
        let base = read_u64(entry, 0);
        let length = read_u64(entry, 8);
        let rend = range.0.saturating_add(range.1);
        let eend = base.saturating_add(length);
        if base < rend && range.0 < eend {
            write_u32(entry, 0x10, kind);
        }
    }
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "efiapi" fn efi_main(image_handle: Handle, system_table: *mut SystemTable) -> Status {
    serial_init();
    print("\r\n[ofs-boot] UEFI application started\r\n");

    if system_table.is_null() {
        print("[ofs-boot] FATAL: null system table\r\n");
        return 1;
    }
    // SAFETY: the firmware guarantees a valid system table on entry.
    let st = unsafe { &*system_table };
    let con_out = st.con_out;

    con_print(con_out, "OFS - Operating System From Scratch\r\n");
    con_print(con_out, "boot protocol v0.1\r\n");

    let bs = st.boot_services;
    if bs.is_null() {
        print("[ofs-boot] FATAL: null boot services\r\n");
        return 1;
    }
    // SAFETY: boot services are valid until ExitBootServices.
    let bs = unsafe { &*bs };

    let handle_protocol: extern "efiapi" fn(Handle, *const Guid, *mut *mut c_void) -> Status =
        as_fn(bs.f[BS_HANDLE_PROTOCOL]);
    let locate_protocol: extern "efiapi" fn(*const Guid, *mut c_void, *mut *mut c_void) -> Status =
        as_fn(bs.f[BS_LOCATE_PROTOCOL]);
    let allocate_pool: extern "efiapi" fn(u32, usize, *mut *mut u8) -> Status =
        as_fn(bs.f[BS_ALLOCATE_POOL]);
    let allocate_pages: extern "efiapi" fn(u32, u32, usize, *mut u64) -> Status =
        as_fn(bs.f[BS_ALLOCATE_PAGES]);
    let get_memory_map: extern "efiapi" fn(*mut usize, *mut u8, *mut usize, *mut usize, *mut u32) -> Status =
        as_fn(bs.f[BS_GET_MEMORY_MAP]);
    let exit_boot_services: extern "efiapi" fn(Handle, usize) -> Status =
        as_fn(bs.f[BS_EXIT_BOOT_SERVICES]);

    // --- 1. Locate the ESP through the load image protocol -----------------
    let mut loaded_image_ptr: *mut c_void = core::ptr::null_mut();
    let status = handle_protocol(image_handle, &GUID_LOADED_IMAGE, &mut loaded_image_ptr);
    if is_error(status) || loaded_image_ptr.is_null() {
        print("[ofs-boot] FATAL: no loaded image protocol\r\n");
        return 1;
    }
    // SAFETY: the firmware returned a valid protocol interface.
    let loaded_image = unsafe { &*(loaded_image_ptr as *const LoadedImage) };

    let mut sfs_ptr: *mut c_void = core::ptr::null_mut();
    let status = handle_protocol(loaded_image.device_handle, &GUID_SIMPLE_FILE_SYSTEM, &mut sfs_ptr);
    if is_error(status) || sfs_ptr.is_null() {
        print("[ofs-boot] FATAL: firmware did not expose a filesystem on the boot device\r\n");
        return 1;
    }
    // SAFETY: as above.
    let sfs = unsafe { &*(sfs_ptr as *const SimpleFileSystem) };

    let mut root: *mut FileProtocol = core::ptr::null_mut();
    let status = (sfs.open_volume)(sfs_ptr as *mut SimpleFileSystem, &mut root);
    if is_error(status) || root.is_null() {
        print("[ofs-boot] FATAL: cannot open the volume\r\n");
        return 1;
    }

    // --- 2. Read the kernel image -----------------------------------------
    let kernel_path: [u16; 24] = [
        b'\\' as u16, b'E' as u16, b'F' as u16, b'I' as u16,
        b'\\' as u16, b'O' as u16, b'F' as u16, b'S' as u16,
        b'\\' as u16, b'K' as u16, b'E' as u16, b'R' as u16,
        b'N' as u16, b'E' as u16, b'L' as u16, b'.' as u16,
        b'E' as u16, b'L' as u16, b'F' as u16, 0,
        0, 0, 0, 0,
    ];

    let mut file: *mut FileProtocol = core::ptr::null_mut();
    // SAFETY: `root` is a valid, open directory handle from the firmware.
    let status = unsafe { ((*root).open)(root, &mut file, kernel_path.as_ptr(), EFI_FILE_MODE_READ, 0) };
    if is_error(status) || file.is_null() {
        print("[ofs-boot] FATAL: \\EFI\\OFS\\KERNEL.ELF not found (status ");
        print_hex(status as u64);
        print(")\r\n");
        return 1;
    }

    // Query the file size.
    let mut info_size = 128usize;
    let mut info_buf = [0u8; 128];
    // SAFETY: `file` is a valid handle opened above.
    let status = unsafe { ((*file).get_info)(file, &GUID_FILE_INFO, &mut info_size, info_buf.as_mut_ptr()) };
    if is_error(status) {
        print("[ofs-boot] FATAL: cannot query the kernel file size\r\n");
        return 1;
    }
    // EFI_FILE_INFO: Size (u64) then FileSize (u64).
    let file_size = u64::from_le_bytes([
        info_buf[8], info_buf[9], info_buf[10], info_buf[11],
        info_buf[12], info_buf[13], info_buf[14], info_buf[15],
    ]) as usize;
    if file_size == 0 || file_size > 32 * 1024 * 1024 {
        print("[ofs-boot] FATAL: implausible kernel size\r\n");
        return 1;
    }

    let mut kernel_buf: *mut u8 = core::ptr::null_mut();
    let status = allocate_pool(EFI_LOADER_DATA, file_size, &mut kernel_buf);
    if is_error(status) || kernel_buf.is_null() {
        print("[ofs-boot] FATAL: out of memory for the kernel image\r\n");
        return 1;
    }

    let mut read_size = file_size;
    // SAFETY: `file` is valid and `kernel_buf` holds `file_size` bytes.
    let status = unsafe { ((*file).read)(file, &mut read_size, kernel_buf) };
    if is_error(status) || read_size != file_size {
        print("[ofs-boot] FATAL: short read of the kernel image\r\n");
        return 1;
    }
    // SAFETY: closing a handle we own once is well defined.
    let _ = unsafe { ((*file).close)(file) };

    print("[ofs-boot] kernel image ");
    print_dec(file_size as u64);
    print(" bytes\r\n");

    // --- 3. Load segments --------------------------------------------------
    // SAFETY: buffer and length were produced by the firmware read above.
    let kernel_slice = unsafe { core::slice::from_raw_parts(kernel_buf, file_size) };
    let kernel = match load_kernel(kernel_slice) {
        Some(k) => k,
        None => {
            print("[ofs-boot] FATAL: kernel image rejected\r\n");
            return 1;
        }
    };
    print("[ofs-boot] kernel entry ");
    print_hex(kernel.entry);
    print(" base ");
    print_hex(kernel.base);
    print(" end ");
    print_hex(kernel.end);
    print("\r\n");

    // --- 4. Framebuffer and ACPI from the firmware ------------------------
    let mut gop_ptr: *mut c_void = core::ptr::null_mut();
    let gop_status = locate_protocol(&GUID_GRAPHICS_OUTPUT, core::ptr::null_mut(), &mut gop_ptr);

    let mut acpi_rsdp: u64 = 0;
    for i in 0..st.table_entries {
        // SAFETY: `table_entries` comes from the firmware and bounds the array.
        let entry = unsafe { &*st.config_table.add(i) };
        let g = &entry.vendor_guid;
        if g.d1 == GUID_ACPI_20_TABLE.d1
            && g.d2 == GUID_ACPI_20_TABLE.d2
            && g.d3 == GUID_ACPI_20_TABLE.d3
            && g.d4 == GUID_ACPI_20_TABLE.d4
        {
            acpi_rsdp = entry.vendor_table as u64;
            break;
        }
    }

    // --- 5. Memory map -----------------------------------------------------
    let mut map_size: usize = 0;
    let mut map_key: usize = 0;
    let mut desc_size: usize = 0;
    let mut desc_version: u32 = 0;
    let _ = get_memory_map(
        &mut map_size,
        core::ptr::null_mut(),
        &mut map_key,
        &mut desc_size,
        &mut desc_version,
    );
    if map_size == 0 || desc_size == 0 {
        print("[ofs-boot] FATAL: firmware reported an empty memory map\r\n");
        return 1;
    }
    // Add slack: the map can grow when we allocate for it.
    let map_alloc = map_size + 4 * desc_size + 4096;
    let mut map_buf: *mut u8 = core::ptr::null_mut();
    let status = allocate_pool(EFI_LOADER_DATA, map_alloc, &mut map_buf);
    if is_error(status) || map_buf.is_null() {
        print("[ofs-boot] FATAL: out of memory for the memory map\r\n");
        return 1;
    }

    let mut map_size_real = map_alloc;
    let status = get_memory_map(
        &mut map_size_real,
        map_buf,
        &mut map_key,
        &mut desc_size,
        &mut desc_version,
    );
    if is_error(status) {
        print("[ofs-boot] FATAL: GetMemoryMap failed\r\n");
        return 1;
    }
    let map_count = map_size_real / desc_size;
    print("[ofs-boot] memory map entries ");
    print_dec(map_count as u64);
    print("\r\n");

    // --- 6. Boot info block and kernel stack ------------------------------
    // Both must exist before ExitBootServices, because nothing may be allocated
    // afterwards. The memory map is translated after ExitBootServices instead of
    // here: a failed handover refreshes the firmware's descriptors in place, and
    // translating early would leave the kernel with firmware records (that bug
    // cost an evening, so it is spelled out).
    let mut boot_info_ptr: *mut u8 = core::ptr::null_mut();
    let status = allocate_pool(EFI_LOADER_DATA, BOOT_INFO_SIZE, &mut boot_info_ptr);
    if is_error(status) || boot_info_ptr.is_null() {
        print("[ofs-boot] FATAL: out of memory for the boot info block\r\n");
        return 1;
    }
    let info = boot_info_ptr as *mut BootInfo;

    const STACK_PAGES: usize = 4; // 16 KiB
    let mut stack_base: u64 = 0;
    let mut status = allocate_pages(EFI_ALLOCATE_ANY_PAGES, EFI_LOADER_DATA, STACK_PAGES, &mut stack_base);
    if is_error(status) || stack_base == 0 {
        print("[ofs-boot] FATAL: cannot allocate the kernel stack\r\n");
        return 1;
    }
    let stack_top = stack_base + (STACK_PAGES * 4096) as u64;
    print("[ofs-boot] kernel stack top ");
    print_hex(stack_top);
    print("\r\n");
    print("[ofs-boot] boot info ");
    print_hex(boot_info_ptr as u64);
    print("\r\n");

    // --- 7. Fill the boot info block --------------------------------------
    // Everything except the memory map description and the checksum, both of
    // which are only final after the firmware is gone.
    // SAFETY: freshly allocated BOOT_INFO_SIZE bytes, zeroed explicitly.
    unsafe {
        core::ptr::write_bytes(boot_info_ptr, 0, BOOT_INFO_SIZE);

        (*info).magic = BOOT_MAGIC;
        (*info).version = BOOT_VERSION;
        (*info).flags = 0;
        (*info).size = BOOT_INFO_SIZE as u32;
        (*info).checksum = 0;
        (*info).acpi_rsdp = acpi_rsdp;
        (*info).boot_drive = 2;
        (*info).kernel_phys_base = kernel.base;
        (*info).kernel_phys_end = kernel.end;

        if !is_error(gop_status) && !gop_ptr.is_null() {
            let gop = &*(gop_ptr as *const GraphicsOutput);
            if !gop.mode.is_null() {
                let mode = &*gop.mode;
                if !mode.info.is_null() {
                    let mi = &*mode.info;
                    print("[ofs-boot] gop ");
                    print_dec(mi.horizontal_resolution as u64);
                    print("x");
                    print_dec(mi.vertical_resolution as u64);
                    print(" ppsl=");
                    print_dec(mi.pixels_per_scan_line as u64);
                    print("\r\n");
                    (*info).fb_ptr = mode.frame_buffer_base;
                    (*info).fb_width = mi.horizontal_resolution;
                    (*info).fb_height = mi.vertical_resolution;
                    // Some firmware reports zero; fall back to width * bpp.
                    let ppsl = if mi.pixels_per_scan_line != 0 {
                        mi.pixels_per_scan_line
                    } else {
                        mi.horizontal_resolution
                    };
                    (*info).fb_pitch = ppsl * 4;
                    (*info).fb_bpp = 32;
                    (*info).fb_format = match mi.pixel_format {
                        0 => 0, // PixelRedGreenBlueReserved8BitPerColor
                        1 => 1, // PixelBlueGreenRedReserved8BitPerColor
                        _ => 3,
                    };
                }
            }
        }

    }

    // --- 8. ExitBootServices ----------------------------------------------
    // The map key changes whenever anything allocates between GetMemoryMap and
    // this call, so retry with a refreshed map instead of giving up.
    let mut attempts = 0;
    loop {
        status = exit_boot_services(image_handle, map_key);
        if !is_error(status) {
            break;
        }
        attempts += 1;
        if attempts >= 3 {
            print("[ofs-boot] FATAL: ExitBootServices kept failing\r\n");
            return 1;
        }
        map_size_real = map_alloc;
        let retry = get_memory_map(
            &mut map_size_real,
            map_buf,
            &mut map_key,
            &mut desc_size,
            &mut desc_version,
        );
        if is_error(retry) {
            print("[ofs-boot] FATAL: cannot refresh the memory map\r\n");
            return 1;
        }
        print("[ofs-boot] memory map refreshed after retry ");
        print_dec(attempts as u64);
        print("\r\n");
    }

    // --- 9. Memory map translation ----------------------------------------
    // From here on the firmware is gone: no printing through the console
    // protocol is possible, but writing to memory we own still is. The
    // descriptors in `map_buf` are the ones the map key that worked described.
    let map_count = map_size_real / desc_size;
    let reserved = [
        (boot_info_ptr as u64, BOOT_INFO_SIZE as u64),
        (map_buf as u64, map_alloc as u64),
        (stack_base, (STACK_PAGES * 4096) as u64),
    ];
    translate_memory_map(map_buf, map_count, desc_size, &reserved);
    force_type(map_buf, map_count, desc_size, (kernel.base, kernel.end - kernel.base), MMAP_KERNEL);

    // The framebuffer is MMIO, not RAM: label it so the kernel never mistakes it
    // for memory it may allocate (specs/boot-protocol.md §3).
    // SAFETY: the boot info block was filled in step 7 and is not read by the
    // firmware, so reading it back is safe.
    let (fb_base, fb_bytes) = unsafe { ((*info).fb_ptr, (*info).fb_pitch as u64 * (*info).fb_height as u64) };
    if fb_base != 0 {
        force_type(map_buf, map_count, desc_size, (fb_base, fb_bytes), MMAP_FRAMEBUFFER);
    }

    let (usable_entries, usable_pages) = usable_summary(map_buf, map_count, desc_size);

    // SAFETY: the block is ours, fully initialised, and the checksum is computed
    // last so that it covers every other field.
    unsafe {
        (*info).mmap_ptr = map_buf as u64;
        (*info).mmap_count = map_count as u32;
        (*info).mmap_entry_size = desc_size as u32;

        (*info).checksum = 0;
        let bytes = core::slice::from_raw_parts(boot_info_ptr, BOOT_INFO_SIZE);
        (*info).checksum = crc32c(bytes);
    }

    // Serial is a raw port write, so it still works after ExitBootServices; this
    // is the last line the loader can report.
    print("[ofs-boot] usable memory ");
    print_dec(usable_entries as u64);
    print(" entries ");
    print_dec(usable_pages * 4 / 1024);
    print(" MiB\r\n");
    print("[ofs-boot] handing over to the kernel\r\n");

    // SAFETY: the kernel is loaded at its link address, the stack is ours, and
    // the boot info block is complete and checksummed.
    unsafe { jump_to_kernel(kernel.entry, stack_top, boot_info_ptr as u64) }
}

/// Leaves firmware behind and enters the kernel.
///
/// # Safety
/// `entry` must point at executable code, `stack_top` at the top of a writable
/// stack, and `boot_info` at a valid boot info block.
unsafe fn jump_to_kernel(entry: u64, stack_top: u64, boot_info: u64) -> ! {
    asm!(
        "mov rsp, {stack}",
        "xor rbp, rbp",
        "mov rdi, {info}",
        "jmp {entry}",
        stack = in(reg) stack_top,
        info = in(reg) boot_info,
        entry = in(reg) entry,
        options(noreturn)
    );
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    print("\r\n[ofs-boot] PANIC: ");
    if let Some(message) = info.message().as_str() {
        print(message);
    } else {
        print("<non-static message>");
    }
    print("\r\n");
    loop {
        // SAFETY: halting is always safe.
        unsafe { asm!("hlt") };
    }
}
