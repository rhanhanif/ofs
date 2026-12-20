//! The IO APIC: which line reaches which vector.
//!
//! The 8259 pair delivers one interrupt at a time through a daisy chain and a
//! fixed priority; the IO APIC delivers any line to any vector, and each line has
//! its own redirection entry. That entry is the whole interface —
//!
//! ```text
//!   bits  0..7   vector
//!   bits  8..10  delivery mode (0 = fixed)
//!   bit  11      destination mode (0 = physical)
//!   bit  13      polarity (0 = active high)
//!   bit  15      trigger mode (0 = edge)
//!   bit  16      mask (1 = masked)
//!   bits 56..63  destination APIC id
//! ```
//!
//! — and the registers are reached two at a time: write the register index to
//! `0x00`, then the value appears at `0x10`. The window is MMIO, so every access
//! is volatile and every register write takes two transactions.
//!
//! Requirements: `specs/interrupts.md` R20–R27.

use crate::console;
use crate::cpu::{apic, irq};
use crate::mem::paging;

// --- The indirect register window -------------------------------------------

const REG_SELECT: u64 = 0x00;
const REG_WINDOW: u64 = 0x10;

const REG_ID: u32 = 0x00;
const REG_VERSION: u32 = 0x01;
/// First redirection entry; entry `n` is the pair `0x10 + 2n`, `0x11 + 2n`.
const REDIRECTION_BASE: u32 = 0x10;

/// Bits 16..23 of the version register: the highest entry index, not the count.
const VERSION_MAX_ENTRY_SHIFT: u32 = 16;
const VERSION_MAX_ENTRY_MASK: u32 = 0xFF;

// --- Redirection entry bits -------------------------------------------------

const ENTRY_MASK: u32 = 1 << 16;
const ENTRY_LEVEL: u32 = 1 << 15;
const ENTRY_ACTIVE_LOW: u32 = 1 << 13;

/// MMIO window of the IO APIC, as an address the kernel can use.
static mut IOAPIC: u64 = 0;
/// Entries the part implements.
static mut ENTRIES: u32 = 0;
/// Global system interrupt number of the first entry.
static mut GSI_BASE: u32 = 0;

fn outl(address: u64, value: u32) {
    // SAFETY: the window is mapped by `init` before anything here runs, and the
    // address is `IOAPIC + offset` for a documented offset.
    unsafe {
        core::ptr::write_volatile(address as *mut u32, value);
    }
}

fn inl(address: u64) -> u32 {
    // SAFETY: as `outl`.
    unsafe { core::ptr::read_volatile(address as *const u32) }
}

fn window() -> u64 {
    // SAFETY: written once by `init`, read-only afterwards.
    unsafe { IOAPIC }
}

/// Reads one indirect register (R21). The select and the read are two
/// transactions, so this cannot be a plain memory read: the window holds whichever
/// register was selected last, and one access is one register.
fn read_reg(register: u32) -> u32 {
    outl(window() + REG_SELECT, register);
    inl(window() + REG_WINDOW)
}

fn write_reg(register: u32, value: u32) {
    outl(window() + REG_SELECT, register);
    outl(window() + REG_WINDOW, value);
}

/// Enables the IO APIC at `base` and reports what it found.
///
/// `gsi_base` is the global system interrupt number the part's entry 0 carries,
/// from the MADT. It is not zero on every machine, which is why a line number and a
/// GSI are different numbers.
pub fn init(base: u64, gsi_base: u32) {
    if base == 0 {
        // R27: programming address zero would fault at the first access and say
        // nothing about why.
        crate::panic::panic_now("the MADT describes no IO APIC, and device interrupts need one");
    }

    // R20: the window is not guaranteed to be inside the direct map's floor.
    paging::map_mmio(base, 4096);
    // SAFETY: single-threaded bring-up, before any other accessor runs.
    unsafe {
        IOAPIC = paging::phys_to_virt(base);
        GSI_BASE = gsi_base;
    }

    let id = read_reg(REG_ID) >> 24;
    let version = read_reg(REG_VERSION);
    let entries = ((version >> VERSION_MAX_ENTRY_SHIFT) & VERSION_MAX_ENTRY_MASK) + 1;
    // SAFETY: as above; `ENTRIES` is read by `route`.
    unsafe {
        ENTRIES = entries;
    }

    console::print("[ofs-kernel] ioapic: id ");
    console::print_dec(id as u64);
    console::print(" at ");
    console::print_hex(base);
    console::print(" version ");
    console::print_hex(version as u64);
    console::print(", ");
    console::print_dec(entries as u64);
    console::print(" redirection entries, gsi base ");
    console::print_dec(gsi_base as u64);
    console::println("");

    // R22: the entry count comes from the version register, and a count outside
    // what the field can hold means the window is not the part or the vendor broke
    // the field. Either way, an entry index into it is not to be trusted.
    if entries == 0 || entries > 240 {
        crate::panic::panic_now("the IO APIC reports an impossible entry count");
    }
}

/// The entry index a global system interrupt lands on.
fn entry_of(gsi: u32) -> Option<u32> {
    // SAFETY: single-threaded; both were written by `init`.
    let (base, entries) = unsafe { (GSI_BASE, ENTRIES) };
    let index = gsi.checked_sub(base)?;
    if index >= entries {
        return None;
    }
    Some(index)
}

/// Ordering and trigger mode of a line, as the MADT's override asked for.
#[derive(Clone, Copy)]
pub struct Trigger {
    /// Level triggered rather than edge. A level line stays asserted until the
    /// device is serviced, so a handler that returns without clearing it is
    /// entered again immediately.
    pub level: bool,
    /// Active low rather than active high. ISA is active high; PCI's legacy
    /// interrupts are not.
    pub active_low: bool,
}

/// Routes `gsi` to `vector`, masked, and returns whether the part accepted it.
///
/// Masked first, on purpose: the caller writes the entry, registers a handler, and
/// only then calls [`unmask`] (`specs/interrupts.md` R25). Programming an unmasked
/// entry and registering the handler afterwards leaves a window in which the
/// machine interrupts about something nobody can serve.
pub fn route(gsi: u32, vector: u8, trigger: Trigger) -> bool {
    let Some(index) = entry_of(gsi) else {
        return false;
    };

    let register = REDIRECTION_BASE + index * 2;
    let mut low = vector as u32 | ENTRY_MASK;
    if trigger.level {
        low |= ENTRY_LEVEL;
    }
    if trigger.active_low {
        low |= ENTRY_ACTIVE_LOW;
    }
    // R24: physical destination, fixed delivery, addressed to the boot processor.
    // The high half is written first so that the low half's vector is never live
    // against a destination that is still zero.
    let destination = (apic::local_id() as u32) << 24;
    write_reg(register + 1, destination);
    write_reg(register, low);
    true
}

/// Clears the mask bit of the entry `route` programmed.
pub fn unmask(gsi: u32) -> bool {
    let Some(index) = entry_of(gsi) else {
        return false;
    };
    let register = REDIRECTION_BASE + index * 2;
    let low = read_reg(register);
    write_reg(register, low & !ENTRY_MASK);
    true
}

/// True when the entry is unmasked, for the self test to assert against.
pub fn is_unmasked(gsi: u32) -> bool {
    match entry_of(gsi) {
        Some(index) => read_reg(REDIRECTION_BASE + index * 2) & ENTRY_MASK == 0,
        None => false,
    }
}

/// The vector `route` would use for an ISA IRQ, so a caller cannot disagree with
/// the dispatcher about which slot a line lands in.
pub const fn vector_for(irq: u8) -> u8 {
    irq::IRQ_BASE + irq
}

impl Trigger {
    /// The trigger mode a MADT interrupt-source-override flag word asks for.
    ///
    /// Bits 0..1 are polarity (`3` is active low) and bits 2..3 are trigger mode
    /// (`3` is level). Zero means "conforming to the bus", which for an ISA line is
    /// edge, active high — so a zero flag word and a 0xF one agree on nothing but
    /// their answer here, and that is on purpose: both are common.
    pub fn from_madt(flags: u16) -> Self {
        Self {
            level: flags & 0x0C == 0x0C,
            active_low: flags & 0x03 == 0x03,
        }
    }
}
