//! Panic paths.
//!
//! A kernel panic has to leave usable evidence behind: the message, the CPU
//! state at the point of failure, and where the stack says we came from. Serial
//! output is the only channel guaranteed to survive, so everything is mirrored
//! there before the machine is powered off.

use core::arch::asm;
use core::panic::PanicInfo;

use crate::console;
use crate::cpu::idt::InterruptFrame;

/// Loaded kernel image range, filled in at boot so the stack walker can tell
/// code addresses from data and pointer values.
static mut KERNEL_START: u64 = 0;
static mut KERNEL_END: u64 = 0;

pub fn set_kernel_range(start: u64, end: u64) {
    // SAFETY: written once during bring-up, read-only afterwards.
    unsafe {
        KERNEL_START = start;
        KERNEL_END = end;
    }
}

fn in_kernel(addr: u64) -> bool {
    // SAFETY: plain reads of constants written at boot.
    unsafe { addr >= KERNEL_START && addr < KERNEL_END }
}

fn disable_interrupts() {
    // SAFETY: clearing IF cannot fail and is required before printing a panic
    // from an arbitrary context.
    unsafe {
        asm!("cli", options(nomem, nostack, preserves_flags));
    }
}

fn current_stack_pointer() -> u64 {
    let value: u64;
    // SAFETY: reading %rsp has no side effects.
    unsafe {
        asm!("mov {}, rsp", out(reg) value, options(nomem, nostack, preserves_flags));
    }
    value
}

/// Walks the stack looking for values that point into the kernel image.
///
/// This is a heuristic, not a real unwinder: without frame pointers or unwinding
/// tables any qword that looks like a code address is reported. It is still the
/// difference between "it crashed" and "it crashed in the frame allocator", so it
/// earns its keep until `specs/boot-protocol.md` grows a symbol table entry and
/// the kernel can print function names.
pub fn stack_trace(label: &str, stack_pointer: u64) {
    console::print("[ofs-kernel] stack trace from ");
    console::print_hex(stack_pointer);
    console::print(" (");
    console::print(label);
    console::println(")");

    let mut found = 0;
    let mut depth = 0;
    const MAX_DEPTH: usize = 512;
    const MAX_REPORTED: usize = 16;

    while depth < MAX_DEPTH && found < MAX_REPORTED {
        let addr = stack_pointer + (depth as u64) * 8;
        // SAFETY: the stack is mapped and 8-byte aligned; reads stay within it.
        let value = unsafe { core::ptr::read_volatile(addr as *const u64) };
        if in_kernel(value) {
            console::print("[ofs-kernel]   #");
            console::print_dec(found as u64);
            console::print("  ");
            console::print_hex(value);
            console::println("");
            found += 1;
        }
        depth += 1;
    }

    if found == 0 {
        console::println("[ofs-kernel]   (no kernel addresses on the stack)");
    }
}

pub fn dump_frame(frame: &InterruptFrame) {
    console::print("[ofs-kernel]   rip ");
    console::print_hex(frame.rip);
    console::print(" cs ");
    console::print_hex(frame.cs);
    console::print(" rflags ");
    console::print_hex(frame.rflags);
    console::println("");
    console::print("[ofs-kernel]   rsp ");
    console::print_hex(frame.rsp);
    console::print(" ss ");
    console::print_hex(frame.ss);
    console::print(" error ");
    console::print_hex(frame.error);
    console::println("");
    console::print("[ofs-kernel]   rax ");
    console::print_hex(frame.rax);
    console::print(" rbx ");
    console::print_hex(frame.rbx);
    console::print(" rcx ");
    console::print_hex(frame.rcx);
    console::print(" rdx ");
    console::print_hex(frame.rdx);
    console::println("");
    console::print("[ofs-kernel]   rsi ");
    console::print_hex(frame.rsi);
    console::print(" rdi ");
    console::print_hex(frame.rdi);
    console::print(" rbp ");
    console::print_hex(frame.rbp);
    console::print(" r8  ");
    console::print_hex(frame.r8);
    console::println("");
    console::print("[ofs-kernel]   r9  ");
    console::print_hex(frame.r9);
    console::print(" r10 ");
    console::print_hex(frame.r10);
    console::print(" r11 ");
    console::print_hex(frame.r11);
    console::print(" r12 ");
    console::print_hex(frame.r12);
    console::println("");
    console::print("[ofs-kernel]   r13 ");
    console::print_hex(frame.r13);
    console::print(" r14 ");
    console::print_hex(frame.r14);
    console::print(" r15 ");
    console::print_hex(frame.r15);
    console::println("");
}

/// Panic entry used by the exception dispatcher: the machine state is already
/// known, so print it and stop.
pub fn panic_with_frame(message: &str, frame: &InterruptFrame) -> ! {
    disable_interrupts();
    console::print("\n[ofs-kernel] PANIC: ");
    console::println(message);
    dump_frame(frame);
    stack_trace("interrupt frame", frame.rsp);
    crate::halt(0x1F)
}

/// Panic entry for kernel bugs where no interrupt frame exists.
pub fn panic_now(message: &str) -> ! {
    disable_interrupts();
    console::print("\n[ofs-kernel] PANIC: ");
    console::println(message);
    stack_trace("current stack", current_stack_pointer());
    crate::halt(0x1F)
}

#[panic_handler]
fn rust_panic(info: &PanicInfo) -> ! {
    disable_interrupts();
    console::print("\n[ofs-kernel] PANIC: ");
    if let Some(message) = info.message().as_str() {
        console::println(message);
    } else {
        console::println("<non-static panic message>");
    }
    if let Some(location) = info.location() {
        console::print("[ofs-kernel]   at ");
        console::print(location.file());
        console::print(":");
        console::print_dec(location.line() as u64);
        console::print(":");
        console::print_dec(location.column() as u64);
        console::println("");
    }
    stack_trace("current stack", current_stack_pointer());
    crate::halt(0x1F)
}
