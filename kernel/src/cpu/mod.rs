//! CPU setup: descriptor tables, interrupts and exception handling.

pub mod apic;
pub mod gdt;
pub mod idt;
pub mod ioapic;
pub mod irq;
pub mod percpu;
pub mod smp;
pub mod pic;
