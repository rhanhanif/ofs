//! Starting the application processors.
//!
//! The boot CPU is the only CPU the firmware starts. Every other CPU sits in
//! real mode waiting for an `INIT`-`SIPI`-`SIPI` sequence, and this module is the
//! whole of that conversation: copy a trampoline to a page below 1 MiB, tell each
//! AP where it is, wait a bounded time for each one to say it arrived, and hand it
//! to the scheduler.
//!
//! Requirements: `specs/smp.md` M9–M13.

use crate::acpi::ApicInfo;
use crate::console;
use crate::cpu::{apic, gdt, idt, percpu};
use crate::mem::paging;

/// Physical page the trampoline is copied to. Below 1 MiB, above the areas the
/// firmware and the boot path use, and never handed out by the frame allocator,
/// which reserves everything below 1 MiB (`mem::frame::LOW_RESERVED`).
pub const TRAMPOLINE_PHYS: u64 = 0x70_000;

const PAGE_BYTES: usize = 4096;

/// Parameter offsets inside the trampoline page. These mirror the `%define`s at
/// the top of `trampoline.asm`; both files name the same numbers.
const PARAM_CR3: usize = 0xF00;
const PARAM_CPU: usize = 0xF04;
const PARAM_STACK: usize = 0xF08;
const PARAM_ENTRY: usize = 0xF10;

/// The trampoline binary, assembled by `build.rs`.
static TRAMPOLINE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/trampoline.bin"));

/// One kernel stack per CPU for the seconds between "the trampoline jumped" and
/// "the scheduler owns this CPU". The scheduler gives an AP its own context stacks
/// afterwards; this one only has to hold `ap_main`.
const AP_STACK_SIZE: usize = 32 * 1024;

#[repr(C, align(16))]
struct ApStack([u8; AP_STACK_SIZE]);

const EMPTY_AP_STACK: ApStack = ApStack([0; AP_STACK_SIZE]);

static mut AP_STACKS: [ApStack; percpu::MAX_CPUS] = [EMPTY_AP_STACK; percpu::MAX_CPUS];

/// Top of CPU `index`'s bring-up stack, the one it runs `ap_main` on before
/// the scheduler gives it context stacks. Exposed so the self test can check
/// every AP got a stack of its own (`specs/smp.md` M12).
pub fn ap_stack_top(index: usize) -> u64 {
    assert!(index < percpu::MAX_CPUS, "ap stack index out of range");
    // SAFETY: `index` is in range and the array is a static.
    unsafe {
        let stacks = &raw mut AP_STACKS;
        (*stacks)[index].0.as_mut_ptr() as u64 + AP_STACK_SIZE as u64
    }
}

/// Writes the trampoline and the words it needs for CPU `index`.
fn place_trampoline(index: usize, stack_top: u64) {
    assert!(TRAMPOLINE.len() <= PAGE_BYTES, "the trampoline does not fit a page");
    assert!(TRAMPOLINE.len() > 0, "the trampoline is empty");
    assert!(
        TRAMPOLINE_PHYS < 0x10_0000 && TRAMPOLINE_PHYS & 0xFFF == 0,
        "the trampoline must sit on a page below 1 MiB"
    );
    let page = paging::phys_to_virt(TRAMPOLINE_PHYS) as *mut u8;
    // SAFETY: the page is below 1 MiB, the frame allocator never hands it out, and
    // it is inside the identity map `start_aps` installed. The blob is shorter
    // than the page, checked above.
    unsafe {
        core::ptr::copy_nonoverlapping(TRAMPOLINE.as_ptr(), page, TRAMPOLINE.len());
        let write_u32 = |offset: usize, value: u32| {
            core::ptr::write_volatile(page.add(offset) as *mut u32, value);
        };
        let write_u64 = |offset: usize, value: u64| {
            core::ptr::write_volatile(page.add(offset) as *mut u64, value);
        };
        // The kernel's own tables, physical, the number `%cr3` wants.
        write_u32(PARAM_CR3, paging::kernel_pml4() as u32);
        write_u32(PARAM_CPU, index as u32);
        write_u64(PARAM_STACK, stack_top);
        write_u64(PARAM_ENTRY, ap_main as *const () as u64);
    }
}

fn interrupts_were_on() -> bool {
    let flags: u64;
    // SAFETY: reading RFLAGS has no effect.
    unsafe { core::arch::asm!("pushfq; pop {}", out(reg) flags, options(nostack, preserves_flags)) };
    flags & (1 << 9) != 0
}

/// Sleeps while permitting timer interrupts, restoring the caller's state.
fn delay(micros: u64) {
    let was_on = interrupts_were_on();
    crate::time::enable_interrupts();
    apic::wait_micros(micros);
    if !was_on {
        crate::time::disable_interrupts();
    }
}

/// Starts every CPU the MADT enumerated and returns how many are online.
///
/// Returns 1 (the boot CPU) when the machine is single-CPU or the MADT named only
/// one, which is what the P0 tests run on.
pub fn start_aps(info: &ApicInfo) -> u32 {
    let count = (info.apic_id_count as usize).min(percpu::MAX_CPUS);
    console::print("[ofs-kernel] smp: ");
    console::print_dec(count as u64);
    console::print(" cpu(s) enumerated, starting ");
    console::print_dec(count.saturating_sub(1) as u64);
    console::println("");

    if count <= 1 {
        return 1;
    }

    // The trampoline runs below 1 MiB and this kernel maps nothing low, so the
    // page it lives on gets a temporary identity map until the last AP is past it.
    let mapped = paging::map_low(TRAMPOLINE_PHYS);
    // SIPI carries a page number in its vector byte; the trampoline's page is
    // below 1 MiB by construction, so the page number fits.
    let vector = (TRAMPOLINE_PHYS >> 12) as u8;

    for index in 1..count {
        let apic_id = info.apic_ids[index];
        percpu::set_apic_id(index, apic_id as u32);
        let stack_top = ap_stack_top(index);
        percpu::set_kernel_rsp(index, stack_top);
        place_trampoline(index, stack_top);

        // The sequence the Intel manual spells out: INIT, wait 10 ms, SIPI, and a
        // second SIPI after 200 us if the first did not take. The second one is
        // sent only when it is needed: a SIPI delivered to a CPU that is already
        // running is a reset to real mode in some but not all implementations, and
        // a CPU restarted under a page table it was already using is not a state
        // this kernel wants to reason about (`specs/smp.md` M10).
        apic::send_init(apic_id);
        delay(10_000);
        // The instant this CPU starts, as the boot CPU's TSC sees it. The AP turns
        // the difference into its own offset, so the trampoline's duration is part
        // of the offset instead of a gap in the timeline (`specs/tickless.md` §3.3).
        percpu::set_tsc_marker(index, crate::time::rdtsc());
        apic::send_sipi(apic_id, vector);
        delay(200);
        if !percpu::is_online(index) {
            apic::send_sipi(apic_id, vector);
        }

        if !wait_online(index) {
            console::print("[ofs-kernel] smp: cpu ");
            console::print_dec(index as u64);
            console::print(" (apic id ");
            console::print_dec(apic_id as u64);
            console::println(") did not come online");
            crate::panic::panic_now("an application processor did not answer its SIPI");
        }
    }

    // Every AP is out of the trampoline and running on the kernel's tables, so the
    // low identity map has done its job and goes away again. Its removal is
    // probed, not assumed: reading the trampoline's page has to fault once the
    // map is gone (`specs/smp.md` M11). The lock keeps the page-table edit and the
    // report from racing an AP that is still printing its online line.
    percpu::KERNEL_LOCK.enter();
    paging::unmap_low(mapped);
    let before = idt::recoveries();
    idt::trampoline_low_probe();
    idt::disarm_recovery();
    if idt::recoveries() == before {
        crate::panic::panic_now("the low identity map survived the trampoline");
    }
    console::print("[ofs-kernel] smp: trampoline ");
    console::print_dec(TRAMPOLINE.len() as u64);
    console::print(" byte(s) at ");
    console::print_hex(TRAMPOLINE_PHYS);
    console::println(", low identity map removed");

    let online = percpu::online();
    console::print("[ofs-kernel] smp: ");
    console::print_dec(online as u64);
    console::println(" cpu(s) online");
    percpu::KERNEL_LOCK.leave();
    online
}

/// Waits for CPU `index` to report itself online, with a bound.
///
/// The bound is what turns "an AP failed to start" from a hang into a message
/// that names the CPU (`specs/smp.md` M10). It is measured in iterations, not
/// time, because the only clock on this path is the one an AP has not started
/// yet.
fn wait_online(index: usize) -> bool {
    // A second is far longer than an INIT-SIPI needs on any machine this kernel
    // targets; the loop is bounded by iterations so a dead clock cannot hang it.
    let mut spins = 0u64;
    while !percpu::is_online(index) {
        core::hint::spin_loop();
        spins += 1;
        if spins > 2_000_000_000 {
            return false;
        }
    }
    true
}

/// The first Rust code an application processor runs.
///
/// The trampoline has loaded the kernel's page tables, given this CPU a stack and
/// jumped here with its number in `%rdi`. Everything before the lock is state that
/// belongs to this CPU alone; the lock is taken before anything shared, so
/// "online" is a fact the other CPUs see atomically (`specs/smp.md` M12, M13).
extern "C" fn ap_main(cpu_index: u64) -> ! {
    let index = cpu_index as usize;

    // The clock, before anything else can ask what time it is: this CPU's TSC
    // against the instant the boot CPU marked it started. It is the first thing
    // because it is the cheapest thing to get wrong -- the offset has to exist
    // before the first reader, and a reader that finds it missing panics rather
    // than guessing (`specs/tickless.md` T5, T6, T19).
    let marker = percpu::tsc_marker(index);
    percpu::set_tsc_offset(index, marker.wrapping_sub(crate::time::rdtsc()));

    // Its own descriptor tables, before it can take an interrupt. The call also
    // loads this CPU's `%gs` base -- after the segment reload, because loading
    // the selector clears the base -- so everything below can read the per-CPU
    // block through `%gs` (`specs/smp.md` M12).
    gdt::init_for(index);

    // SAFETY: this CPU is the only writer of its own block.
    unsafe {
        let cpu = percpu::block_of(index);
        cpu.index = index as u32;
        cpu.current = 0;
        cpu.running = false;
        cpu.lock_depth = 0;
    }
    // The IDT is shared bytes; only the register needs reloading.
    idt::load();

    // CR0.WP and EFER.NXE are CPU state, not kernel state: without them a ring-0
    // write to a read-only user page would go through and copy-on-write would be a
    // suggestion on this CPU.
    paging::enable_cpu_features();

    // STAR, LSTAR and FMASK are per CPU too. A `syscall` from ring 3 on this CPU
    // would otherwise jump through whatever the firmware left in them. Silent
    // until the lock is held: the console is shared (`specs/smp.md` M13).
    crate::syscall::init_ap();

    // The APIC is the same window on every CPU with different registers per CPU.
    apic::init_ap();
    apic::start_timer_ap(crate::cpu::irq::TIMER_VECTOR);

    // Online, and said so inside the lock: from here another CPU may hand work to
    // this one. The two per-CPU identities are checked before the announcement:
    // `%gs` must still name this CPU's block, and the hardware APIC must be the
    // one the MADT entry put at this dense CPU number (`specs/smp.md` M1, M2,
    // M9, M13).
    percpu::KERNEL_LOCK.enter();
    if percpu::gs_base() != percpu::block_addr(index) {
        crate::panic::panic_now("an application processor's %gs base is not its own block");
    }
    if apic::local_id() as u32 != percpu::apic_id(index) {
        crate::panic::panic_now("an application processor is not the APIC the MADT listed for it");
    }
    let _online = percpu::mark_online(index);
    console::print("[ofs-kernel] smp: cpu ");
    console::print_dec(index as u64);
    console::print(" online, apic id ");
    console::print_dec(percpu::apic_id(index) as u64);
    console::println("");
    // The offset this CPU measured, in microseconds and signed: on an emulator that
    // synchronises the TSC it is just the trampoline's duration, and on a machine
    // that does not, it is the whole difference (`specs/tickless.md` T5, T7).
    //
    // Reading the clock here is also the first proof that this CPU can: it panics
    // if the offset above was never measured, so the line below cannot be printed
    // by a CPU reading a raw counter (`specs/tickless.md` T3, T19).
    let clock = crate::time::monotonic_micros();
    let offset = percpu::tsc_offset() as i64;
    let micros = (offset as i128 * 10_000 / crate::time::tsc_rate() as i128) as i64;
    console::print("[ofs-kernel] timer: cpu ");
    console::print_dec(index as u64);
    console::print(" offset ");
    console::print_dec(micros.unsigned_abs());
    console::print(if micros < 0 { " us behind" } else { " us ahead" });
    console::print(", clock ");
    console::print_dec(clock);
    console::println(" us at bring-up");
    percpu::KERNEL_LOCK.leave();

    // Take work from the shared table. This only returns if the scheduler stops
    // running on this CPU, which the boot never asks it to do.
    crate::sched::init_idle_stack();
    crate::sched::ap_run()
}
