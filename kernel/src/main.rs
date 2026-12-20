//! OFS kernel — phase P0/P1 bring-up: our own descriptor tables, our own page
//! tables, a physical frame allocator, and a console on the framebuffer.
//!
//! What this slice proves, in order:
//!
//! 1. the loader's handoff block validates (magic, version, size, CRC-32C);
//! 2. the kernel installs its own GDT and TSS, so it no longer depends on the
//!    firmware's descriptor tables;
//! 3. the kernel loads its own IDT and a page fault and a breakpoint are both
//!    handled and returned from with `iretq`;
//! 4. the kernel builds and switches to its own page tables, with a direct map
//!    for physical memory;
//! 5. the physical frame allocator hands out frames that survive a write-back
//!    through the direct map, and takes them back;
//! 6. text reaches the screen, not just the serial port;
//! 7. the local APIC, found through ACPI, delivers a periodic timer interrupt and
//!    the kernel returns from it with interrupts on;
//! 8. the kernel has a heap: fresh frames are mapped into a window of its own, and
//!    allocation, coalescing, alignment and `Box`/`Vec` all work over it;
//! 9. a program runs at privilege level 3, returns through a syscall it makes
//!    itself, and a second program that executes a privileged instruction is
//!    stopped by the CPU rather than by the kernel's good intentions.
//!
//! Specs: specs/boot-protocol.md, specs/address-space.md, specs/interrupts.md,
//! specs/heap.md, specs/user-mode.md

#![no_std]
#![no_main]

// The kernel heap exists so that `Box`, `Vec` and friends work; the allocator
// itself is in `mem::heap`, which is where `#[global_allocator]` lives.
extern crate alloc;

use core::arch::{asm, global_asm};

mod acpi;
mod bootinfo;
mod console;
mod cpu;
mod font;
mod mem;
mod panic;
mod sched;
mod serial;
mod syscall;
mod time;
mod user;

use bootinfo::{BootInfo, BOOT_VERSION, BOOT_INFO_SIZE};
use mem::frame;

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
// Machine control
// ---------------------------------------------------------------------------

fn outb(port: u16, value: u8) {
    // SAFETY: fixed legacy port; no memory is touched.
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

/// Stops the machine, reporting `code` to the isa-debug-exit device when present.
///
/// On real hardware the ACPI PM1a control register performs the power off; under
/// QEMU the debug exit device turns the code into a process exit status, which is
/// what the smoke test asserts on.
pub fn halt(code: u8) -> ! {
    outb(0x501, code);
    outw(0x604, 0x2000);
    outw(0xB004, 0x2000);
    loop {
        // SAFETY: halting is always safe; interrupts are disabled.
        unsafe { asm!("hlt") };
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

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn usable_bytes(bi: &BootInfo) -> u64 {
    let mut total = 0u64;
    for entry in bi.iter_mmap() {
        if entry.kind == bootinfo::MMAP_USABLE {
            total = total.saturating_add(entry.length);
        }
    }
    total
}

fn print_kib(bytes: u64) {
    console::print_dec(bytes / 1024);
    console::print(" KiB");
}

fn print_mib(bytes: u64) {
    console::print_dec(bytes / 1024 / 1024);
    console::print(" MiB");
}

// ---------------------------------------------------------------------------
// Interrupts
// ---------------------------------------------------------------------------

/// Discovers the interrupt controllers, starts the timer, and turns interrupts on.
///
/// This is where the kernel stops being a program that runs to completion and
/// becomes something that can be interrupted. Requirements:
/// `specs/interrupts.md` R8–R17.
fn interrupt_self_test(bi: &BootInfo) {
    // --- the RSDP the loader found ----------------------------------------
    let rsdp = bi.acpi_rsdp;
    match acpi::apic_info(rsdp) {
        Ok(info) => {
            console::print("[ofs-kernel] acpi: rsdp ok at ");
            console::print_hex(rsdp);
            console::println("");
            acpi::report(&info);

            // --- the local APIC -------------------------------------------
            cpu::apic::init(info.lapic_base);

            // --- the timer, and its handler ------------------------------
            time::register_handler();
            cpu::apic::start_timer(cpu::irq::TIMER_VECTOR);

            console::print("[ofs-kernel] interrupts: enabling, timer on vector ");
            console::print_hex(cpu::irq::TIMER_VECTOR as u64);
            console::println("");
            time::enable_interrupts();

            time::self_test();
        }
        Err(error) => {
            // No fallback yet. The PIT/PIC path would have to be written for a
            // machine this old, and pretending to have time when we do not would
            // be worse than stopping: the scheduler in P1 depends on the tick.
            console::print("[ofs-kernel] FATAL: ");
            console::println(error.message());
            halt(0x13);
        }
    }
}

// ---------------------------------------------------------------------------
// Kernel entry
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn kmain_no_boot_info() -> ! {
    serial::init();
    serial::println("");
    serial::println("[ofs-kernel] FATAL: bootloader passed no boot info");
    halt(0x11)
}

#[no_mangle]
pub extern "C" fn kmain(boot_info: *const BootInfo) -> ! {
    serial::init();
    serial::println("");
    serial::println("[ofs-kernel] entry reached in long mode");

    // Capture the stack before anything can move it: the page tables need to
    // know where the loader put us.
    let stack_pointer = current_stack_pointer();

    // SAFETY: the loader guarantees a readable block at this address and we
    // validate magic, version, size and checksum before trusting any field.
    let bi = unsafe { &*boot_info };

    if let Err(error) = bi.validate() {
        serial::print("[ofs-kernel] FATAL: boot info rejected: ");
        serial::println(match error {
            bootinfo::BootInfoError::Magic(_) => "bad magic",
            bootinfo::BootInfoError::Version(_) => "version too new",
            bootinfo::BootInfoError::Size(_) => "size too small",
            bootinfo::BootInfoError::Checksum => "checksum mismatch",
        });
        halt(0x12);
    }

    serial::println("[ofs-kernel] boot info checksum ok");

    panic::set_kernel_range(bi.kernel_phys_base, mem::paging::kernel_end());

    // --- 1. descriptor tables ---------------------------------------------
    cpu::gdt::init();
    cpu::gdt::set_kernel_stack(stack_pointer);
    cpu::idt::init();

    // --- 2. our own address space -----------------------------------------
    // The console needs the direct map, so it is set up afterwards.
    mem::paging::init(bi, stack_pointer);
    console::init(bi);

    // --- 3. banner -------------------------------------------------------
    console::print("\nOFS kernel - P1: descriptors, interrupts, paging, frames\n");
    console::print_dim("Operating System From Scratch - phase P0/P1 bring-up slice\n\n");

    console::print("  boot info   ");
    console::print_hex(bi as *const BootInfo as u64);
    console::print(" (v");
    console::print_dec(bi.version as u64);
    console::print(", size ");
    console::print_dec(bi.size as u64);
    console::print(", flags ");
    console::print_hex(bi.flags as u64);
    console::println(")");

    console::print("  kernel      ");
    console::print_hex(bi.kernel_phys_base);
    console::print(" .. ");
    console::print_hex(mem::paging::kernel_end());
    console::print(" (");
    print_kib(mem::paging::kernel_end() - bi.kernel_phys_base);
    console::print(", ");
    console::print_dec(mem::paging::kernel_end() - bi.kernel_phys_base);
    console::println(" bytes)");

    console::print("  memory      ");
    console::print_dec(bi.mmap_count as u64);
    console::print(" entries of ");
    console::print_dec(bi.mmap_entry_size as u64);
    console::print(" bytes, usable ");
    print_mib(usable_bytes(bi));
    console::println("");

    console::print("  framebuffer ");
    if bi.fb_ptr != 0 {
        console::print_dec(bi.fb_width as u64);
        console::print("x");
        console::print_dec(bi.fb_height as u64);
        console::print("x");
        console::print_dec(bi.fb_bpp as u64);
        console::print(" pitch ");
        console::print_dec(bi.fb_pitch as u64);
        console::print(" phys ");
        console::print_hex(bi.fb_ptr);
        console::println("");
    } else {
        console::println("none (serial only)");
    }

    console::print("  acpi rsdp   ");
    if bi.acpi_rsdp != 0 {
        console::print_hex(bi.acpi_rsdp);
        console::println("");
    } else {
        console::println("not reported");
    }

    if bi.version > BOOT_VERSION {
        panic::panic_now("loader is newer than the kernel understands");
    }
    if (bi.size as usize) < BOOT_INFO_SIZE {
        panic::panic_now("boot info block is truncated");
    }

    // --- 4. physical memory ----------------------------------------------
    console::print("  stack       ");
    console::print_hex(stack_pointer);
    console::println("");

    frame::init(bi);
    frame::self_test();

    // --- 5. exception self test ------------------------------------------
    cpu::idt::self_test();

    // --- 6. hardware interrupts ------------------------------------------
    // Order matters: the 8259s must be out of the way before any vector can
    // arrive, the APIC must be enabled before its timer is programmed, and the
    // timer's handler must be registered before `sti`.
    cpu::pic::init();
    interrupt_self_test(bi);

    // --- 7. the heap ------------------------------------------------------
    mem::heap::init();
    mem::heap::self_test();

    // --- 8. processes and the scheduler -----------------------------------
    sched::self_test();

    // --- 9. the screen really has text on it ------------------------------
    let ink = console::self_test();
    console::print("[ofs-kernel] console self test: ");
    console::print_dec(ink);
    console::println(" foreground pixels above the cursor");
    if ink < 1000 {
        panic::panic_now("framebuffer console wrote no pixels");
    }
    console::println("[ofs-kernel] console self test passed");

    // --- 10. summary ------------------------------------------------------
    let (total_frames, free_frames) = frame::stats();
    let (identity_pages, direct_pages) = mem::paging::stats();

    console::print("\n  page tables ");
    console::print_dec(identity_pages);
    console::print(" identity + ");
    console::print_dec(direct_pages);
    console::print(" direct 2 MiB pages, ");
    console::print_dec(total_frames - free_frames);
    console::print(" of ");
    console::print_dec(total_frames);
    console::println(" frames in use");

    console::println("");
    console::println("[ofs-kernel] P1 slice complete");
    console::println("[ofs-kernel] powering off");
    halt(0x10)
}
