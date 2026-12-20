//! Hardware interrupt dispatch.
//!
//! Vectors `0x40..0x4F` are the APIC's interrupt slots (`specs/interrupts.md` §4).
//! Each one has its own assembly stub so the real vector reaches the dispatcher,
//! and a slot in a table so a handler can be registered without touching the IDT
//! again.
//!
//! The dispatcher acknowledges the APIC after the handler returns: the local APIC
//! delivers no further interrupts of the same class until it sees an end of
//! interrupt, so acknowledging first would allow a nested arrival in the middle of
//! the handler.

use core::sync::atomic::{AtomicUsize, Ordering};

use crate::console;
use crate::cpu::apic;

/// First vector reserved for APIC interrupts.
pub const IRQ_BASE: u8 = 0x40;
/// Number of slots. 16 vectors is what the 8259 pair would have given us; the
/// APIC allows more, and this can grow when device drivers need it.
pub const IRQ_SLOTS: usize = 16;

pub type Handler = fn();

static HANDLERS: [AtomicUsize; IRQ_SLOTS] = [const { AtomicUsize::new(0) }; IRQ_SLOTS];

/// Registers `handler` for the vector `IRQ_BASE + index`.
pub fn register(index: usize, handler: Handler) {
    assert!(index < IRQ_SLOTS, "irq index out of range");
    HANDLERS[index].store(handler as usize, Ordering::Release);
}

/// Vector the APIC timer raises, as configured by the caller.
pub const TIMER_VECTOR: u8 = IRQ_BASE;

/// Called from the assembly stub for `vector`.
#[no_mangle]
pub extern "C" fn ofs_irq_dispatch(vector: u64) {
    let vector = vector as u8;
    if vector < IRQ_BASE || vector >= IRQ_BASE + IRQ_SLOTS as u8 {
        // Should be impossible: only those vectors have stubs. Report instead of
        // taking an end-of-interrupt for a line that is not ours.
        console::print("[ofs-kernel] irq: dispatch for out-of-range vector ");
        console::print_dec(vector as u64);
        console::println("");
        return;
    }

    let index = (vector - IRQ_BASE) as usize;
    let handler = HANDLERS[index].load(Ordering::Acquire);

    if handler == 0 {
        // An interrupt on a vector with no handler means something is enabled that
        // the kernel does not know about. Acknowledge it so the machine keeps
        // running, but say so: silence here would hide a misprogrammed APIC.
        console::print("[ofs-kernel] irq: unhandled vector ");
        console::print_hex(vector as u64);
        console::println("");
    } else {
        // SAFETY: `register` only accepts `fn()` pointers, which is the type
        // stored here, and the slot was non-zero.
        let handler: Handler = unsafe { core::mem::transmute(handler) };
        handler();
    }

    apic::end_of_interrupt();
}
