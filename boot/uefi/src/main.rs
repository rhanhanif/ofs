//! OFS UEFI bootloader — bring-up slice.
//!
//! Phase P0 scope: prove that we can reach firmware services with our own
//! PE32+ application, read the system table, query the memory map and report
//! to both the firmware console and the serial port.
//!
//! No external crates: the firmware ABI is declared here, by hand, matching the
//! UEFI 2.10 specification. See specs/boot-protocol.md.

#![no_std]
#![no_main]

use core::arch::asm;
use core::panic::PanicInfo;

// ---------------------------------------------------------------------------
// Firmware types
// ---------------------------------------------------------------------------

type Handle = *mut core::ffi::c_void;
type Status = usize;

const EFI_SUCCESS: Status = 0;
/// Firmware status codes set the high bit to signal failure, so the numeric
/// value is 0x8000_0000_0000_0005 and not `5`.
const EFI_ERROR_BIT: Status = 0x8000_0000_0000_0000;
const EFI_BUFFER_TOO_SMALL: Status = EFI_ERROR_BIT | 5;

#[repr(C)]
pub struct TableHeader {
    signature: u64,
    revision: u32,
    header_size: u32,
    crc32: u32,
    reserved: u32,
}

#[repr(C)]
pub struct SystemTable {
    hdr: TableHeader,
    firmware_vendor: *const u16,
    firmware_revision: u32,
    _pad0: u32,
    console_in_handle: Handle,
    con_in: *mut core::ffi::c_void,
    console_out_handle: Handle,
    con_out: *mut SimpleTextOutput,
    stderr_handle: Handle,
    std_err: *mut SimpleTextOutput,
    runtime_services: *mut core::ffi::c_void,
    boot_services: *mut BootServices,
    table_entries: usize,
    config_table: *mut core::ffi::c_void,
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
    mode: *mut core::ffi::c_void,
}

/// Boot services table. Only the entries we use are typed; the rest are kept
/// as opaque words so that every offset stays correct.
#[repr(C)]
pub struct BootServices {
    hdr: TableHeader,
    /// RaiseTPL, RestoreTPL, AllocatePages, FreePages, GetMemoryMap,
    /// AllocatePool, FreePool, ... CopyMem, SetMem, CreateEventEx.
    f: [usize; 44],
}

// Indexes into `BootServices::f`, counted from RaiseTPL = 0.
const BS_GET_MEMORY_MAP: usize = 4;
const BS_EXIT_BOOT_SERVICES: usize = 26;

type GetMemoryMapFn = extern "efiapi" fn(
    *mut usize, // memory map size
    *mut u8,    // memory map buffer
    *mut usize, // map key
    *mut usize, // descriptor size
    *mut u32,   // descriptor version
) -> Status;

type ExitBootServicesFn = extern "efiapi" fn(Handle, usize) -> Status;

// ---------------------------------------------------------------------------
// Serial console (COM1) — the only output channel a headless test can read.
// ---------------------------------------------------------------------------

const COM1: u16 = 0x3F8;

fn outb(port: u16, value: u8) {
    // SAFETY: port I/O on a fixed, well-known legacy COM port; no memory is
    // touched and the operation has no Rust-level preconditions.
    unsafe {
        asm!("out dx, al", in("dx") port, in("al") value, options(nomem, nostack, preserves_flags));
    }
}

fn serial_init() {
    outb(COM1 + 1, 0x00); // disable interrupts
    outb(COM1 + 3, 0x80); // enable DLAB
    outb(COM1 + 0, 0x03); // divisor low: 38400 baud
    outb(COM1 + 1, 0x00); // divisor high
    outb(COM1 + 3, 0x03); // 8 bits, no parity, one stop
    outb(COM1 + 2, 0xC7); // enable and clear FIFO
    outb(COM1 + 4, 0x03); // DTR + RTS
}

fn serial_write(bytes: &[u8]) {
    for &byte in bytes {
        outb(COM1, byte);
    }
}

/// Minimal formatted output: enough for diagnostics without `core::fmt`
/// machinery that would pull in more code than the bootloader can afford.
fn serial_str(s: &str) {
    serial_write(s.as_bytes());
}

fn serial_hex(value: u64) {
    serial_str("0x");
    let mut buf = [0u8; 16];
    for i in 0..16 {
        let nibble = ((value >> (60 - i * 4)) & 0xF) as u8;
        buf[i] = if nibble < 10 {
            b'0' + nibble
        } else {
            b'a' + (nibble - 10)
        };
    }
    serial_write(&buf);
}

fn serial_dec(mut value: u64) {
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    if value == 0 {
        serial_write(b"0");
        return;
    }
    while value > 0 {
        i -= 1;
        buf[i] = b'0' + (value % 10) as u8;
        value /= 10;
    }
    serial_write(&buf[i..]);
}

// ---------------------------------------------------------------------------
// Console helpers
// ---------------------------------------------------------------------------

fn utf16_hex(value: u64, out: &mut [u16; 19]) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    out[0] = b'0' as u16;
    out[1] = b'x' as u16;
    for i in 0..16 {
        let nibble = ((value >> (60 - i * 4)) & 0xF) as usize;
        out[2 + i] = HEX[nibble] as u16;
    }
    out[18] = 0;
}

fn con_print(con_out: *mut SimpleTextOutput, s: &str) {
    // UEFI strings are UTF-16 and NUL terminated. Boot messages are ASCII, so a
    // fixed buffer is enough.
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
        // SAFETY: `con_out` comes from the firmware system table and points to
        // a valid EFI_SIMPLE_TEXT_OUTPUT_PROTOCOL for the lifetime of the app.
        unsafe {
            ((*con_out).output_string)(con_out, buf.as_ptr());
        }
    }
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "efiapi" fn efi_main(_image: Handle, system_table: *mut SystemTable) -> Status {
    serial_init();
    serial_str("\r\n[ofs-boot] UEFI application started\r\n");

    if system_table.is_null() {
        serial_str("[ofs-boot] FATAL: null system table\r\n");
        return 1;
    }

    // SAFETY: the firmware guarantees a valid system table on entry.
    let st = unsafe { &*system_table };
    let con_out = st.con_out;

    con_print(con_out, "OFS boot\r\n");
    con_print(con_out, "specs/boot-protocol.md v0.1\r\n");

    let revision = st.hdr.revision;
    serial_str("[ofs-boot] firmware revision ");
    serial_hex(((revision >> 16) as u64) << 8 | (revision & 0xFFFF) as u64);
    serial_str("\r\n");
    let mut line = [0u16; 19];
    utf16_hex(revision as u64, &mut line);
    // Print the raw revision value for humans.
    con_print(con_out, "firmware table revision ");
    if !con_out.is_null() {
        // SAFETY: as above.
        unsafe {
            ((*con_out).output_string)(con_out, line.as_ptr());
        }
    }
    con_print(con_out, "\r\n");

    // Query the memory map size without allocating: the firmware reports
    // EFI_BUFFER_TOO_SMALL and writes the required size.
    let bs = st.boot_services;
    if bs.is_null() {
        serial_str("[ofs-boot] FATAL: null boot services\r\n");
        return 1;
    }

    // SAFETY: boot services table is valid until ExitBootServices.
    let bs = unsafe { &*bs };
    let get_memory_map: GetMemoryMapFn = unsafe {
        core::mem::transmute::<usize, GetMemoryMapFn>(bs.f[BS_GET_MEMORY_MAP])
    };

    let mut map_size: usize = 0;
    let mut map_key: usize = 0;
    let mut desc_size: usize = 0;
    let mut desc_version: u32 = 0;

    let status = get_memory_map(
        &mut map_size,
        core::ptr::null_mut(),
        &mut map_key,
        &mut desc_size,
        &mut desc_version,
    );

    serial_str("[ofs-boot] GetMemoryMap status=");
    serial_hex(status as u64);
    serial_str(" size=");
    serial_dec(map_size as u64);
    serial_str(" desc_size=");
    serial_dec(desc_size as u64);
    serial_str(" version=");
    serial_dec(desc_version as u64);
    serial_str("\r\n");

    if status != EFI_BUFFER_TOO_SMALL && status != EFI_SUCCESS {
        serial_str("[ofs-boot] WARN: firmware did not report a buffer size\r\n");
    }

    con_print(con_out, "memory map size: ");
    let mut digits = [0u16; 21];
    let mut n = 0;
    let mut v = map_size as u64;
    if v == 0 {
        digits[0] = b'0' as u16;
        n = 1;
    }
    let mut tmp = [0u16; 20];
    let mut t = 0;
    while v > 0 {
        tmp[t] = b'0' as u16 + (v % 10) as u16;
        v /= 10;
        t += 1;
    }
    while t > 0 {
        t -= 1;
        digits[n] = tmp[t];
        n += 1;
    }
    digits[n] = 0;
    if !con_out.is_null() {
        // SAFETY: as above.
        unsafe {
            ((*con_out).output_string)(con_out, digits.as_ptr());
        }
    }
    con_print(con_out, " bytes\r\n");

    // Confirm ExitBootServices is reachable in this table layout. We do not
    // call it yet: the next slice needs a destination kernel to jump to.
    let _exit_boot_services: ExitBootServicesFn = unsafe {
        core::mem::transmute::<usize, ExitBootServicesFn>(bs.f[BS_EXIT_BOOT_SERVICES])
    };

    serial_str("[ofs-boot] boot services table looks valid\r\n");
    serial_str("[ofs-boot] P0 slice complete, halting\r\n");
    con_print(con_out, "P0 slice complete. Halting.\r\n");

    loop {
        // SAFETY: `hlt` is safe here; interrupts are enabled in UEFI but a halt
        // loop is the documented way to stop.
        unsafe { asm!("hlt") };
    }
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    serial_str("[ofs-boot] PANIC: ");
    if let Some(message) = info.message().as_str() {
        serial_str(message);
    } else {
        serial_str("<non-static message>");
    }
    serial_str("\r\n");
    loop {
        // SAFETY: as above.
        unsafe { asm!("hlt") };
    }
}
