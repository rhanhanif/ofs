//! The legacy 8259 interrupt controllers.
//!
//! On every modern machine the local APIC and the IO APIC replace them, but the
//! 8259 pair still exists and firmware may have left it programmed from an
//! earlier boot. Its default vector base is `0x08`, which overlaps the CPU
//! exception vectors: a single unmasked line arriving there looks exactly like a
//! double fault, and the kernel panics for no reason.
//!
//! So this module takes them over in the documented order and then masks
//! everything. Requirements: `specs/interrupts.md` R1–R4.

use core::arch::asm;

use crate::console;

const PIC1_COMMAND: u16 = 0x20;
const PIC1_DATA: u16 = 0x21;
const PIC2_COMMAND: u16 = 0xA0;
const PIC2_DATA: u16 = 0xA1;

/// Vector base for the master and slave. `0x20` is the conventional choice and is
/// reserved for this purpose by `specs/interrupts.md` R2; the APIC vectors start
/// at `0x40` so the two can never meet.
const PIC1_VECTOR_BASE: u8 = 0x20;
const PIC2_VECTOR_BASE: u8 = 0x28;

const ICW1_INIT: u8 = 0x11; // edge triggered, cascade, needs ICW4
const ICW4_8086: u8 = 0x01; // 8086/88 mode

fn outb(port: u16, value: u8) {
    // SAFETY: fixed legacy port; writes no memory.
    unsafe {
        asm!("out dx, al", in("dx") port, in("al") value, options(nomem, nostack, preserves_flags));
    }
}

fn inb(port: u16) -> u8 {
    let value: u8;
    // SAFETY: fixed legacy port; reads no memory.
    unsafe {
        asm!("in al, dx", out("al") value, in("dx") port, options(nomem, nostack, preserves_flags));
    }
    value
}

fn io_wait() {
    // Port 0x80 is the historical POST diagnostic port: writing to it costs one
    // bus cycle, which is the delay the 8259 needs between init commands. Reading
    // it is slower, so the compiler cannot drop the access.
    outb(0x80, 0);
}

/// Masks every line on both controllers.
///
/// Called both before and after the remap: masking first means no IRQ can arrive
/// while the controllers are in an undefined state.
pub fn mask_all() {
    outb(PIC1_DATA, 0xFF);
    outb(PIC2_DATA, 0xFF);
}

/// Remaps and masks the 8259 pair.
pub fn init() {
    // --- mask everything before touching anything else --------------------
    mask_all();

    // --- canonical ICW1..ICW4 sequence for both, then ICW3 ----------------
    outb(PIC1_COMMAND, ICW1_INIT);
    io_wait();
    outb(PIC2_COMMAND, ICW1_INIT);
    io_wait();

    // ICW2: vector base.
    outb(PIC1_DATA, PIC1_VECTOR_BASE);
    io_wait();
    outb(PIC2_DATA, PIC2_VECTOR_BASE);
    io_wait();

    // ICW3: the slave is wired to the master's line 2.
    outb(PIC1_DATA, 0x04);
    io_wait();
    outb(PIC2_DATA, 0x02);
    io_wait();

    // ICW4: 8086 mode, normal (non-automatic) end of interrupt.
    outb(PIC1_DATA, ICW4_8086);
    io_wait();
    outb(PIC2_DATA, ICW4_8086);
    io_wait();

    // --- and leave them masked -------------------------------------------
    mask_all();

    // The masks are register state, so read them back rather than assuming the
    // writes landed. A firmware that intercepts these ports is a real thing.
    let master = inb(PIC1_DATA);
    let slave = inb(PIC2_DATA);

    console::print("[ofs-kernel] pic: remapped and masked (vectors ");
    console::print_hex(PIC1_VECTOR_BASE as u64);
    console::print("..");
    console::print_hex((PIC2_VECTOR_BASE + 7) as u64);
    console::print(", masks ");
    console::print_hex(master as u64);
    console::print(" ");
    console::print_hex(slave as u64);
    console::println(")");

    if master != 0xFF || slave != 0xFF {
        // Not fatal: it means a line is unmasked, and any arrival now lands on a
        // reserved vector where it is reported instead of being dispatched.
        console::println("[ofs-kernel] warning: the 8259s did not stay masked");
    }
}
