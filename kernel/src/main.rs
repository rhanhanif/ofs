//! OFS kernel — bring-up slice (phase P0).
//!
//! Scope of this slice: prove that `ofs-boot` can hand control to our own code
//! in long mode, that the boot info block validates, and that we can talk to
//! the serial port and power the machine off. Memory management, interrupts and
//! the scheduler arrive in P1.
//!
//! Specs: specs/boot-protocol.md, specs/syscall-ofs.md

#![no_std]
#![no_main]

use core::arch::{asm, global_asm};
use core::panic::PanicInfo;

// ---------------------------------------------------------------------------
// Entry
// ---------------------------------------------------------------------------

global_asm!(
    r#"
    .section .text.entry, "ax", @progbits
    .global _start
    .globl _start
_start:
    cli
    xor ebp, ebp
    /* The bootloader sets %rsp and passes the boot info pointer in %rdi. */
    test rdi, rdi
    jz 2f
    call kmain
2:
    /* No boot info: report and stop rather than executing garbage. */
    call kmain_no_boot_info
1:
    hlt
    jmp 1b
"#
);

// ---------------------------------------------------------------------------
// Boot info (mirrors specs/boot-protocol.md §2)
// ---------------------------------------------------------------------------

pub const BOOT_MAGIC: u32 = 0x4F46_5342; // "OFSB"
pub const BOOT_VERSION: u16 = 0x0001;
pub const BOOT_INFO_SIZE: usize = 0xC0;

#[repr(C)]
pub struct BootInfo {
    pub magic: u32,
    pub version: u16,
    pub flags: u16,
    pub size: u32,
    pub checksum: u32,
    pub mmap_ptr: u64,
    pub mmap_count: u32,
    pub mmap_entry_size: u32,
    pub fb_ptr: u64,
    pub fb_width: u32,
    pub fb_height: u32,
    pub fb_pitch: u32,
    pub fb_bpp: u32,
    pub fb_format: u32,
    pub fb_flags: u32,
    pub acpi_rsdp: u64,
    pub smbios_ptr: u64,
    pub cmdline_ptr: u64,
    pub cmdline_len: u32,
    pub boot_drive: u32,
    pub initrd_ptr: u64,
    pub initrd_len: u64,
    pub kernel_phys_base: u64,
    pub kernel_phys_end: u64,
    pub reserved: [u8; 64],
}

// The layout is normative: a mismatch here silently corrupts every field.
const _: () = assert!(core::mem::size_of::<BootInfo>() == BOOT_INFO_SIZE);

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

fn outw(port: u16, value: u16) {
    // SAFETY: as above, 16-bit port write.
    unsafe {
        asm!("out dx, ax", in("dx") port, in("ax") value, options(nomem, nostack, preserves_flags));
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

// ---------------------------------------------------------------------------
// CRC-32C (Castagnoli) — bitwise implementation, small enough for a boot slice.
// ---------------------------------------------------------------------------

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
// Machine control
// ---------------------------------------------------------------------------

fn shutdown(exit_code: u8) -> ! {
    print("[ofs-kernel] powering off\r\n");
    // 1. QEMU isa-debug-exit device, present in the test configuration.
    outb(0x501, exit_code);
    // 2. ACPI PM1a control on q35/chipset: SLP_TYP = 5 (soft off) | SLP_EN.
    outw(0x604, 0x2000);
    // 3. ACPI PM1a control on older i440fx machines.
    outw(0xB004, 0x2000);
    loop {
        // SAFETY: halting is always safe; interrupts are disabled.
        unsafe { asm!("hlt") };
    }
}

// ---------------------------------------------------------------------------
// Kernel entry
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn kmain_no_boot_info() -> ! {
    serial_init();
    print("\r\n[ofs-kernel] FATAL: bootloader passed no boot info\r\n");
    shutdown(0x11)
}

#[no_mangle]
pub extern "C" fn kmain(boot_info: *const BootInfo) -> ! {
    serial_init();
    print("\r\n[ofs-kernel] entry reached in long mode\r\n");
    print("[ofs-kernel] build: P0 boot slice\r\n");

    // SAFETY: the bootloader guarantees a readable block at this address and
    // we validate magic, version, size and checksum before using any field.
    let bi = unsafe { &*boot_info };

    print("[ofs-kernel] boot info at ");
    print_hex(boot_info as u64);
    print("\r\n");

    if bi.magic != BOOT_MAGIC {
        print("[ofs-kernel] FATAL: bad boot info magic ");
        print_hex(bi.magic as u64);
        print("\r\n");
        shutdown(0x12);
    }
    if bi.version > BOOT_VERSION {
        print("[ofs-kernel] FATAL: boot info version too new ");
        print_dec(bi.version as u64);
        print("\r\n");
        shutdown(0x13);
    }
    if (bi.size as usize) < BOOT_INFO_SIZE {
        print("[ofs-kernel] FATAL: boot info too small\r\n");
        shutdown(0x14);
    }

    // Verify the checksum over the declared block with the checksum field zeroed.
    let mut bytes = [0u8; BOOT_INFO_SIZE];
    // SAFETY: `bi` is valid for BOOT_INFO_SIZE bytes as enforced above.
    unsafe {
        core::ptr::copy_nonoverlapping(boot_info as *const u8, bytes.as_mut_ptr(), BOOT_INFO_SIZE);
    }
    let expected = bi.checksum;
    bytes[0x0C..0x10].fill(0);
    let actual = crc32c(&bytes);
    if expected != actual {
        print("[ofs-kernel] FATAL: boot info checksum mismatch\r\n");
        shutdown(0x15);
    }
    print("[ofs-kernel] boot info checksum ok\r\n");

    // Report what the firmware told us.
    print("[ofs-kernel] kernel image ");
    print_hex(bi.kernel_phys_base);
    print(" .. ");
    print_hex(bi.kernel_phys_end);
    print("\r\n");

    print("[ofs-kernel] memory map entries ");
    print_dec(bi.mmap_count as u64);
    print(" entry_size ");
    print_dec(bi.mmap_entry_size as u64);
    print("\r\n");

    if bi.fb_ptr != 0 {
        print("[ofs-kernel] framebuffer ");
        print_dec(bi.fb_width as u64);
        print("x");
        print_dec(bi.fb_height as u64);
        print(" pitch ");
        print_dec(bi.fb_pitch as u64);
        print(" bpp ");
        print_dec(bi.fb_bpp as u64);
        print("\r\n");
    } else {
        print("[ofs-kernel] no framebuffer reported\r\n");
    }

    if bi.acpi_rsdp != 0 {
        print("[ofs-kernel] ACPI RSDP ");
        print_hex(bi.acpi_rsdp);
        print("\r\n");
    }

    print("[ofs-kernel] P0 boot slice complete\r\n");
    shutdown(0x10)
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    print("\r\n[ofs-kernel] PANIC: ");
    if let Some(message) = info.message().as_str() {
        print(message);
    } else {
        print("<non-static message>");
    }
    print("\r\n");
    shutdown(0x1F)
}
