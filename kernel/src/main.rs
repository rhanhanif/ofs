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
mod drivers;
mod font;
mod fs;
mod kbd;
mod linux;
mod mem;
mod panic;
mod pipe;
mod sched;
mod serial;
mod signal;
mod storage;
mod syscall;
mod time;
mod tty;
mod user;

use bootinfo::{BootInfo, BOOT_VERSION, BOOT_INFO_SIZE};
use mem::frame;

// ---------------------------------------------------------------------------
// Entry
// ---------------------------------------------------------------------------
//
// The kernel is linked in the top 2 GiB and loaded at a 2 MiB-aligned physical
// address (`specs/higher-half.md`). Those two facts are the whole reason this
// stub exists: the ELF entry point is the *physical* address of the byte below,
// because nothing maps the linked address yet, and the first thing the stub does
// is build a page table that maps it.
//
// Everything here runs at an address that is deliberately not the one it was
// assembled for, so it may use only rip-relative references and immediates. A
// `[rip + symbol]` reached at the physical address yields that symbol's physical
// address — which is exactly what a page-table entry wants and exactly what the
// high-half code can never accidentally rely on.

/// Virtual address the kernel is linked at: the top 2 GiB of the address space.
pub const KERNEL_BASE: u64 = 0xFFFF_FFFF_8000_0000;
/// Physical address the kernel is loaded at. 2 MiB aligned on purpose: the image
/// is mapped with 2 MiB pages, and a page is only congruent if both ends line up
/// with the page size.
pub const KERNEL_LMA: u64 = 0x0020_0000;
/// `phys = virt - KERNEL_OFFSET`, and the other way round.
pub const KERNEL_OFFSET: u64 = KERNEL_BASE - KERNEL_LMA;

/// How much of the image the boot stub maps before `paging::init` takes over.
/// 32 × 2 MiB. The image is under a megabyte, so this is room to grow; the real
/// mapping is built from `_kernel_end` a few instructions later.
const BOOT_MAPPED_PAGES: u64 = 32;
/// The same number in bytes, for the check in `paging::init`.
pub const BOOT_MAPPED_BYTES: u64 = BOOT_MAPPED_PAGES * 2 * 1024 * 1024;

/// The boot stub's page tables. They live in the kernel's own `.bss`, so the
/// bytes are the same whether they are reached rip-relative (physical, before the
/// switch) or through `KERNEL_BASE` (after it).
///
/// One struct, not five statics, because the stub zeroes them with a single
/// `rep stosq` and the layout of separate statics is not something a linker
/// promises to keep in declaration order. `repr(C, align(4096))` makes the block
/// a contiguous, page-aligned run: the stub can then address each table by its
/// offset from the block, and `BOOT_TABLE_BYTES` is the whole thing.
#[repr(C, align(4096))]
struct BootTables {
    pml4: [u64; 512],
    pdpt_kernel: [u64; 512],
    pdpt_hhdm: [u64; 512],
    pdpt_ident: [u64; 512],
    pd_kernel: [u64; 512],
    pd_ident: [u64; 512],
    pd_hhdm: [[u64; 512]; 4],
}
#[no_mangle]
static mut BOOT_TABLES: BootTables = BootTables {
    pml4: [0; 512],
    pdpt_kernel: [0; 512],
    pdpt_hhdm: [0; 512],
    pdpt_ident: [0; 512],
    pd_kernel: [0; 512],
    pd_ident: [0; 512],
    pd_hhdm: [[0; 512]; 4],
};

/// Size of [`BOOT_TABLES`] in bytes; the stub zeroes exactly this much.
const BOOT_TABLE_BYTES: u64 = 10 * 4096;
/// Offset of each table inside [`BOOT_TABLES`], so the stub never hard-codes a
/// number that a change to the struct would silently invalidate.
const BOOT_PML4_OFFSET: u64 = 0;
const BOOT_PDPT_KERNEL_OFFSET: u64 = 1 * 4096;
const BOOT_PDPT_HHDM_OFFSET: u64 = 2 * 4096;
const BOOT_PDPT_IDENT_OFFSET: u64 = 3 * 4096;
const BOOT_PD_KERNEL_OFFSET: u64 = 4 * 4096;
const BOOT_PD_IDENT_OFFSET: u64 = 5 * 4096;
const BOOT_PD_HHDM_OFFSET: u64 = 6 * 4096;

/// The kernel's own stack, 16 KiB. It is part of the image, so every address
/// space maps it, and the kernel never runs on a stack the loader chose.
///
/// The bytes are never read by name: the stub takes the address of the static and
/// sets `%rsp` to its top (`BOOT_STACK + {stack_size}`). Only the address matters,
/// which is why the field has no readers.
#[repr(align(16))]
#[allow(dead_code)]
struct BootStack([u8; 64 * 1024]);
#[no_mangle]
static mut BOOT_STACK: BootStack = BootStack([0; 64 * 1024]);

global_asm!(
    r#"
    .section .text.boot, "ax", @progbits
    .global _start
    .globl _start
_start:
    /* --- the zero of the boot clock ----------------------------------- */
    /* The first instruction records when the kernel started, because a boot
       budget that begins after the boot stub, paging and the heap is not a boot
       budget. `rdtsc` clobbers `%eax`/`%edx`, which nothing has used yet, and the
       value is stored through `%rip` because no stack is trusted here
       (`specs/resilience.md` R1). */
    rdtsc
    shl rdx, 32
    or rax, rdx
    mov qword ptr [rip + BOOT_TSC], rax

    cli
    xor ebp, ebp

    /* The loader passes the boot info block as a physical address. It is the only
       thing passed in a register that has to survive the table construction, so
       it is parked in a callee-saved one. */
    mov r15, rdi

    /* --- an empty table of its own ------------------------------------ */
    /* One `rep stosq` over the whole block, because `BootTables` is a single
       contiguous, page-aligned run: 10 pages, 5120 qwords. */
    lea rdi, [rip + BOOT_TABLES]
    mov ecx, {table_qwords}
    xor eax, eax
    rep stosq

    /* --- the kernel image, at KERNEL_BASE ----------------------------- */
    /* pml4[511] -> pdpt[510] -> pd_kernel, one 1 GiB window. 511 because
       KERNEL_BASE is the top 2 GiB: bits 47..39 of 0xFFFFFFFF80000000 are all
       ones. */
    lea rax, [rip + BOOT_TABLES + {pdpt_kernel}]
    or rax, 3
    lea rbx, [rip + BOOT_TABLES + {pml4}]
    mov qword ptr [rbx + 511 * 8], rax

    lea rax, [rip + BOOT_TABLES + {pd_kernel}]
    or rax, 3
    lea rbx, [rip + BOOT_TABLES + {pdpt_kernel}]
    mov qword ptr [rbx + 510 * 8], rax

    /* Entry i covers KERNEL_BASE + i*2MiB at KERNEL_LMA + i*2MiB. Both are 2 MiB
       aligned, so the same index works on both sides with no correction. */
    lea rdi, [rip + BOOT_TABLES + {pd_kernel}]
    mov rdx, {lma}
    mov ecx, {boot_pages}
1:
    mov rax, rdx
    or rax, 0x83               /* present, writable, 2 MiB */
    mov qword ptr [rdi], rax
    add rdi, 8
    add rdx, 0x200000
    dec ecx
    jnz 1b

    /* --- the same image again, identity mapped ------------------------- */
    /* The instruction after `mov cr3` is fetched at its *physical* address,
       because that is where `%rip` still points. Without this the first fetch
       after the switch faults in ring 0 and the machine triple faults with no
       message — which is exactly how this slice first failed. The stack lives in
       the image too, so this one mapping covers both. `paging::init` deletes it
       later, once the kernel is committed to the high half. */
    lea rax, [rip + BOOT_TABLES + {pdpt_ident}]
    or rax, 3
    lea rbx, [rip + BOOT_TABLES + {pml4}]
    mov qword ptr [rbx], rax

    lea rax, [rip + BOOT_TABLES + {pd_ident}]
    or rax, 3
    lea rbx, [rip + BOOT_TABLES + {pdpt_ident}]
    mov qword ptr [rbx], rax

    lea rdi, [rip + BOOT_TABLES + {pd_ident}]
    xor rdx, rdx               /* virtual 0 == physical 0 */
    mov ecx, {boot_pages}
11:
    mov rax, rdx
    or rax, 0x83
    mov qword ptr [rdi], rax
    add rdi, 8
    add rdx, 0x200000
    dec ecx
    jnz 11b

    /* --- the first 4 GiB of physical memory, at HHDM_BASE -------------- */
    /* pml4[256] -> pdpt_hhdm, four 1 GiB windows, four page directories. The
       direct map is what the kernel reaches every frame through, and it is
       needed before anything can read the memory map that would say how much
       RAM there really is. */
    lea rax, [rip + BOOT_TABLES + {pdpt_hhdm}]
    or rax, 3
    lea rbx, [rip + BOOT_TABLES + {pml4}]
    mov qword ptr [rbx + 256 * 8], rax

    lea rax, [rip + BOOT_TABLES + {pd_hhdm}]
    lea rbx, [rip + BOOT_TABLES + {pdpt_hhdm}]
    mov ecx, 4
    mov rdx, rax
2:
    mov rax, rdx
    or rax, 3
    mov qword ptr [rbx], rax
    add rbx, 8
    add rdx, 4096
    dec ecx
    jnz 2b

    lea rdi, [rip + BOOT_TABLES + {pd_hhdm}]
    xor rdx, rdx               /* physical 0 */
    mov ecx, 512 * 4
3:
    mov rax, rdx
    or rax, 0x83
    mov qword ptr [rdi], rax
    add rdi, 8
    add rdx, 0x200000
    dec ecx
    jnz 3b

    /* --- the switch --------------------------------------------------- */
    /* The stack has to move first. The loader's stack is at a physical address
       the new tables do not map, so the first push after `mov cr3` would fault
       in ring 0 with no way back. */
    lea rax, [rip + BOOT_STACK]
    mov rcx, {offset}
    add rax, rcx
    add rax, {stack_size}
    mov rsp, rax

    /* The boot info block is physical. Convert it once, here, so the rest of the
       kernel sees an ordinary pointer. */
    mov rdx, {hhdm}
    add r15, rdx
    mov rdi, r15

    lea rax, [rip + BOOT_TABLES + {pml4}]
    mov cr3, rax

    lea rax, [rip + ofs_kernel_high]
    add rax, rcx
    jmp rax

    .section .text, "ax", @progbits
    .global ofs_kernel_high
ofs_kernel_high:
    test rdi, rdi
    jz 4f
    call kmain
4:
    call kmain_no_boot_info
5:
    hlt
    jmp 5b

    /* The TSC reading taken by the first instruction of `_start`. It lives in
       `.bss` and is written before the page tables exist, so it must not be in a
       section that expects an initialiser (`specs/resilience.md` R1). */
    .section .bss
    .balign 8
    .global BOOT_TSC
BOOT_TSC:
    .skip 8
"#,
    lma = const KERNEL_LMA,
    offset = const KERNEL_OFFSET,
    hhdm = const mem::paging::HHDM_BASE,
    boot_pages = const BOOT_MAPPED_PAGES,
    stack_size = const 16 * 1024u64,
    table_qwords = const BOOT_TABLE_BYTES / 8,
    pml4 = const BOOT_PML4_OFFSET,
    pdpt_kernel = const BOOT_PDPT_KERNEL_OFFSET,
    pdpt_hhdm = const BOOT_PDPT_HHDM_OFFSET,
    pdpt_ident = const BOOT_PDPT_IDENT_OFFSET,
    pd_kernel = const BOOT_PD_KERNEL_OFFSET,
    pd_ident = const BOOT_PD_IDENT_OFFSET,
    pd_hhdm = const BOOT_PD_HHDM_OFFSET,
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

/// The address of the instruction after this call, as a way to print where the
/// kernel is actually executing. If the higher-half move worked this is above
/// `KERNEL_BASE`; if it did not, the kernel is not running this code at all.
fn current_rip() -> u64 {
    let value: u64;
    // SAFETY: `lea` of a label has no side effects.
    unsafe {
        asm!("lea {}, [rip]", out(reg) value, options(nomem, nostack, preserves_flags));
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
            // Now that the APIC is mapped, this CPU can name itself the way the
            // MADT does (`specs/smp.md` M9).
            cpu::percpu::set_apic_id(0, cpu::apic::local_id() as u32);

            // --- the IO APIC, and the keyboard on line 1 -----------------
            // Before the timer's handler and long before `sti`: a line is masked
            // until something can serve it, and the only thing that changes that
            // is a handler existing (`specs/interrupts.md` R25).
            cpu::ioapic::init(info.ioapic_base, info.ioapic_gsi_base);
            let (gsi, flags) = info.route_for(kbd::KEYBOARD_IRQ);
            kbd::init(gsi, cpu::ioapic::Trigger::from_madt(flags));

            // --- the timer, and its handler ------------------------------
            time::register_handler();
            cpu::apic::start_timer(cpu::irq::TIMER_VECTOR);

            console::print("[ofs-kernel] interrupts: enabling, timer on vector ");
            console::print_hex(cpu::irq::TIMER_VECTOR as u64);
            console::println("");
            time::enable_interrupts();

            time::self_test();

            // --- a key, from the controller to the buffer ------------------
            // After `sti`: what is being tested is the interrupt path.
            kbd::self_test();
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

    // The stack is the kernel's own, in `.bss`: the boot stub switched to it
    // before loading `%cr3`, because the loader's stack is at a physical address
    // the new tables do not map. The value is captured here only to report it.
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

    // The panic dump decides "is this a kernel address" by asking whether it is in
    // this range, so the range must be the virtual one the kernel actually runs in.
    panic::set_kernel_range(KERNEL_BASE, mem::paging::kernel_end());

    // --- 1. descriptor tables ---------------------------------------------
    cpu::gdt::init();
    cpu::gdt::set_kernel_stack(stack_pointer);
    cpu::idt::init();

    // --- 1b. this CPU's own block -----------------------------------------
    // Everything that must be true of CPU 0 and nothing else lives here, and it
    // is reached through `%gs` from the first kernel entry onwards: the lock
    // counts a take per CPU, and the dispatcher reads the block. It comes before
    // any exception can be taken (`specs/smp.md` M1, M2).
    cpu::percpu::init_bsp();

    // --- 2. our own address space -----------------------------------------
    // The console needs the direct map, so it is set up afterwards.
    mem::paging::init(bi);
    console::init(bi);

    // --- 2b. the low half is gone -----------------------------------------
    // The kernel now runs in the top 2 GiB and nothing low is mapped. That is a
    // claim a passing boot can fake unless something tries to read low memory and
    // *fails*, so this reads the address the kernel used to be loaded at and
    // asserts that the fault handler had to skip it.
    console::print("[ofs-kernel] higher half: kernel linked at ");
    console::print_hex(KERNEL_BASE);
    console::print(", running at ");
    console::print_hex(current_rip());
    console::println("");

    let before = cpu::idt::recoveries();
    cpu::idt::low_memory_probe();
    cpu::idt::disarm_recovery();
    if cpu::idt::recoveries() == before {
        panic::panic_now("the identity map survived: low memory is still readable");
    }
    console::println("[ofs-kernel] paging: low memory unmapped");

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
    console::print_hex(KERNEL_BASE);
    console::print(" .. ");
    console::print_hex(mem::paging::kernel_end());
    console::print(" (");
    print_kib(mem::paging::kernel_end() - KERNEL_BASE);
    console::print(", ");
    console::print_dec(mem::paging::kernel_end() - KERNEL_BASE);
    console::print(" bytes) at physical ");
    console::print_hex(KERNEL_LMA);
    console::println("");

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

    // Everything a product boot pays for is now behind us: the descriptor tables,
    // the page tables, the console, the heap, the frame allocator and this CPU's
    // block. The number the acceptance line is about includes the self tests below
    // as well, so both are printed (`specs/resilience.md` R5).
    frame::init(bi);

    // The boot clock is measured before the first number is printed, which is one
    // PIT expiry earlier than the APIC timer's own calibration
    // (`specs/resilience.md` R2).
    time::calibrate_tsc();

    console::print("[ofs-kernel] boot: kernel up in ");
    console::print_dec(time::boot_micros());
    console::println(" us");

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

    // --- 7b. the filesystem ------------------------------------------------
    // After the heap (a writable seed file needs a `Vec`) and before any process,
    // because `exec` resolves its path here.
    fs::init();

    // --- 7c. the disk, and the filesystem on it ----------------------------
    // Inside the budget, where a product boot's root filesystem belongs: a machine
    // that has to read a disk to finish booting has to pay for that read, and P1's
    // number was earned without one (`specs/block.md` §7). Read-only; the scratch
    // write stays outside, because it is a test and not something a boot does.
    storage::blake3::self_test();
    storage::self_test();

    // --- 8. processes and the scheduler -----------------------------------
    sched::self_test();

    // --- 8b. fork, wait, and blocking inside a syscall ---------------------
    sched::fork_self_test();

    // --- 8c. exec: replacing a process's image -----------------------------
    sched::exec_self_test();

    // --- 8d. the filesystem, from ring 3 -----------------------------------
    // After `exec`, because the filesystem's seed set is what `exec` resolves.
    sched::fs_self_test();

    // --- 8e. the console's input side, and the shell that wants it ---------
    // Last of the process tests: it is the only one that expects keystrokes
    // during `run()`, and the only one whose transcript a reader of this log is
    // meant to follow as a session.
    tty::self_test();

    // --- 8f. two processes and one pipe -----------------------------------
    // The last of the P1 acceptance line: `fork`, `exec`, `wait` and now a queue
    // that two programs share.
    pipe::self_test();

    // --- 8g. threads: several contexts in one address space ----------------
    // After everything with one context per process, so a failure here is a
    // failure in the switch between contexts and not in something that came
    // before it.
    sched::thread_self_test();

    // --- 8h. the pages two processes share until one writes ---------------
    // Last of the process tests, for the same reason the thread test is: every
    // test above names its processes by pid in the boot markers, and a test that
    // creates processes in the middle of the list renumbers them all.
    sched::cow_self_test();

    // --- 8h2. the memory a program asks for --------------------------------
    // After the cow test and before the other CPUs, for the same reason: it forks,
    // and a test that creates processes in the middle of the list renumbers the
    // pids every marker above names (`specs/vma.md` §5).
    sched::vm_self_test();

    // --- 8i. the other CPUs -------------------------------------------------
    sched::smp_self_test(bi);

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
    let (kernel_pages, direct_pages) = mem::paging::stats();

    console::print("\n  page tables ");
    console::print_dec(kernel_pages);
    console::print(" kernel + ");
    console::print_dec(direct_pages);
    console::print(" direct 2 MiB pages, ");
    console::print_dec(total_frames - free_frames);
    console::print(" of ");
    console::print_dec(total_frames);
    console::println(" frames in use");

    console::println("");
    console::print("[ofs-kernel] boot: ");
    console::print_dec(time::boot_micros());
    console::println(" us to P1 slice complete");
    console::println("[ofs-kernel] P1 slice complete");

    // --- 11b. the disk's read questions and its write half ------------------
    // Outside the budget, and the only storage work that is. The writer's reason is a
    // flush: a synchronous wait on the host's medium, 462 758 µs on the drive this was
    // written on, spent doing nothing at all. The reader's reason is that ten questions
    // are a test and not a boot: a boot reads its filesystem's metadata — the mount and
    // the walk are inside the budget — and does not ask whether a hole reads as zeroes.
    // The allocator's questions are there for the same reason and cost a read of two small
    // trees: a boot does not ask what an allocator would hand out.
    // Each prints what its probes cost, so moving the boundary did not hide the number
    // (`specs/block.md` §8, `specs/ofsfs.md` §7.4, §8.1).
    storage::read_self_test();
    storage::alloc_self_test();
    storage::commit_self_test();
    storage::disk_namespace_test();
    storage::snap_namespace_test();
    storage::pkg::boot_test();
    linux::boot_test();
    crate::syscall::linux_boot_test();
    // The user-mode half: a Linux-personality program exercises descriptors, signals,
    // fork/wait status words and fault-to-signal delivery from ring 3.
    sched::linux_abi_self_test();
    storage::sandbox_test::boot_test();
    storage::install_self_test();
    // The same package again, in the same boot: every object is already there, so the second
    // install writes nothing and commits no generation (`specs/generations.md` §4.1.1).
    storage::install_self_test();
    storage::write_self_test();

    // --- 12. the stress run ------------------------------------------------
    // After the budget line on purpose: the budget is what booting costs, and this
    // is a loop that may be asked to run for an hour. It still runs on every boot,
    // with the second `build.rs` defaults to, so the code path is never untested
    // (`specs/resilience.md` §3.4, R12, R13).
    sched::stress_self_test();

    console::println("[ofs-kernel] powering off");
    halt(0x10)
}
