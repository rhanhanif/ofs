//! The clock.
//!
//! One source of time: the time-stamp counter, calibrated against the PIT's 10 ms
//! window at boot and offset per CPU so that every CPU reads the boot CPU's
//! timeline (`specs/tickless.md` §3). No interrupt advances it, so time passes the
//! same way with interrupts enabled and disabled, and an idle CPU's clock does not
//! depend on a handler being reachable.
//!
//! `ticks()` is that clock divided into 10 ms units. It is derived, not counted:
//! the ABI, the log lines and every deadline already speak in ticks, and the only
//! thing this slice changes is where the number comes from.
//!
//! The APIC timer keeps one job — interrupting a running context — and its period
//! is a scheduling parameter, not a unit of time (`specs/smp.md` M17 is satisfied
//! structurally now: one TSC, one rate, whatever the number of CPUs).
//!
//! Requirements: `specs/tickless.md` T1–T18, `specs/resilience.md` R2–R4.

use core::arch::asm;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::cpu::irq;

/// Timer frequency, in ticks per second.
pub const TICK_HZ: u64 = 100;
/// Duration of one tick, in microseconds.
pub const TICK_MICROS: u64 = 1_000_000 / TICK_HZ;
/// Duration of one tick, in milliseconds. The divisor `sleep_millis` needs, and
/// the one it did not have: it divided milliseconds by `TICK_MICROS`, so a hundred
/// milliseconds became `(100 + 9999) / 10000` -- one tick. Every millisecond sleep
/// in the kernel was ten times shorter than it said, and nothing noticed until the
/// idle test's `elapsed` count was read against the number in its own comment
/// (`specs/tickless.md` T15).
pub const TICK_MILLIS: u64 = TICK_MICROS / 1_000;

/// TSC cycles in 10 ms, or 0 before the PIT window has measured them.
static TSC_PER_10MS: AtomicU64 = AtomicU64::new(0);

/// The last boot time handed out, so a clock that goes backwards is a panic
/// rather than a negative duration printed as a huge unsigned number.
static LAST_BOOT_MICROS: AtomicU64 = AtomicU64::new(0);

// The TSC reading the first instruction of `_start` stored (`kernel/src/main.rs`).
extern "C" {
    static BOOT_TSC: u64;
}

/// Reads the time-stamp counter.
///
/// Serialising is not needed for a measurement this coarse: the only two readings
/// that must be ordered are the calibration window's, and 10 ms of PIT dwarfs any
/// out-of-order effect on `rdtsc` (`specs/resilience.md` R2).
pub fn rdtsc() -> u64 {
    let (low, high): (u32, u32);
    // SAFETY: `rdtsc` reads a counter and writes two registers.
    unsafe {
        asm!("rdtsc", out("eax") low, out("edx") high, options(nomem, nostack, preserves_flags));
    }
    ((high as u64) << 32) | low as u64
}

/// The TSC value taken by the first instruction of `_start`.
pub fn boot_tsc() -> u64 {
    // SAFETY: written once by `_start` before any Rust code and never again.
    unsafe { core::ptr::read_volatile(&raw const BOOT_TSC) }
}

/// Records how many TSC cycles the PIT's 10 ms window measured.
///
/// R3: a rate below 100 MHz is refused. A TSC that does not tick, or a window that
/// closed before it opened, would otherwise produce a boot time of zero, which reads
/// like a very fast boot.
pub fn set_tsc_rate(cycles_per_10ms: u64) {
    if cycles_per_10ms < 1_000_000 {
        crate::panic::panic_now("the measured TSC rate is implausible");
    }
    TSC_PER_10MS.store(cycles_per_10ms, Ordering::Relaxed);
}

/// TSC cycles per 10 ms, or 0 before calibration.
pub fn tsc_rate() -> u64 {
    TSC_PER_10MS.load(Ordering::Relaxed)
}

/// Measures the TSC against the PIT's 10 ms window.
///
/// Called once, after the frame allocator and before the first self test, because
/// the APIC timer's own window opens later than the first boot number is needed.
/// The PIT is the only calibrated interval the boot has that early: its clock is
/// documented at 1.193182 MHz and its channel 2 is the one the APIC calibration
/// already uses (`specs/resilience.md` R2).
pub fn calibrate_tsc() {
    let before = rdtsc();
    crate::cpu::apic::start_pit_10ms();
    if !crate::cpu::apic::wait_pit_output_high(20_000_000) {
        crate::panic::panic_now("the PIT never expired; cannot calibrate the boot clock");
    }
    let cycles = rdtsc().wrapping_sub(before);

    crate::console::print("[ofs-kernel] timer: tsc ");
    crate::console::print_dec(cycles);
    crate::console::println(" cycles per 10 ms");
    set_tsc_rate(cycles);
}

/// Microseconds since the first instruction of `_start`, on any CPU.
///
/// The TSC is per CPU, so this adds the offset the CPU measured for itself when it
/// came up (`specs/tickless.md` §3.3). An AP's clock reads behind the boot CPU's by
/// its own trampoline time, which is bounded and does not grow; nothing in the
/// kernel needs better agreement than that, and saying so is more useful than a
/// correction nobody can measure.
///
/// # Panics
///
/// Before the TSC rate is known, or on a CPU whose offset was never measured. Both
/// are steps out of order: a raw TSC here would be a plausible-looking number with
/// no meaning (`specs/tickless.md` T3).
pub fn monotonic_micros() -> u64 {
    let rate = tsc_rate();
    if rate == 0 {
        crate::panic::panic_now("the clock was read before the TSC rate was measured");
    }
    let elapsed = rdtsc()
        .wrapping_add(crate::cpu::percpu::tsc_offset())
        .wrapping_sub(boot_tsc());
    // u128 because an hour of 3 GHz cycles times 10^4 does not fit an hour's worth
    // of anything else.
    ((elapsed as u128) * 10_000 / rate as u128) as u64
}

/// Microseconds since the first instruction of `_start`, on the boot CPU.
///
/// R4: read on the boot CPU only — a boot budget measured on an application
/// processor would be an offset guess — and never smaller than the previous
/// reading. It is the same arithmetic as [`monotonic_micros`] with the monotonic
/// guard the boot budget wants, which is also why it is not merely that function
/// with a check in front.
pub fn boot_micros() -> u64 {
    if crate::cpu::percpu::this() != 0 {
        crate::panic::panic_now("the boot clock was read on a CPU that is not the boot CPU");
    }
    let rate = tsc_rate();
    if rate == 0 {
        crate::panic::panic_now("the TSC rate was never calibrated");
    }
    let elapsed = rdtsc().wrapping_sub(boot_tsc());
    // u128 because an hour of 3 GHz cycles times 10^4 does not fit an hour's worth
    // of anything else.
    let micros = ((elapsed as u128) * 10_000 / rate as u128) as u64;
    let previous = LAST_BOOT_MICROS.swap(micros, Ordering::Relaxed);
    if micros < previous {
        crate::panic::panic_now("the boot clock went backwards");
    }
    micros
}

/// The interrupt handler. Runs on every CPU's timer, 100 times a second on each.
///
/// It counts this CPU's timer interrupts and nothing else. It used to advance the
/// wall clock, which made time a function of interrupt delivery and made the number
/// one CPU's private counter; the clock is the TSC now (`specs/tickless.md` T9), so
/// this handler has no shared state to touch and needs no lock.
fn on_tick() {
    crate::cpu::percpu::count_timer_tick();
}

/// Installs the tick handler on the timer vector.
pub fn register_handler() {
    irq::register((irq::TIMER_VECTOR - irq::IRQ_BASE) as usize, on_tick);
}

/// The clock in 10 ms units, since the first instruction of `_start`.
///
/// Derived from the TSC rather than counted, so it advances between two reads that
/// no interrupt separates and it answers on every CPU (`specs/tickless.md` T1, T2).
pub fn ticks() -> u64 {
    monotonic_micros() / TICK_MICROS
}

/// Milliseconds since the first instruction of `_start`, on any CPU.
pub fn uptime_millis() -> u64 {
    monotonic_micros() / 1000
}

/// Spins until the tick counter reaches `target`.
///
/// `hlt` is the right instruction here: with interrupts enabled it wakes on the
/// next timer interrupt instead of burning the CPU, so a waiting kernel does not
/// heat the machine. The abort limit exists so a broken timer produces a report
/// rather than a boot that never finishes.
pub fn wait_until(target: u64) {
    let mut spins = 0u64;
    loop {
        let now = ticks();
        if now >= target {
            return;
        }
        // The timer is one-shot: a wait programs it for the instant it is waiting
        // for, and re-programs it after every interrupt that woke the halt early
        // (`specs/tickless.md` T14). A periodic tick would have made this a wait
        // for the next multiple of 10 ms, up to 10 ms late.
        crate::cpu::apic::arm_ticks(target - now);
        // SAFETY: halting with interrupts enabled returns on the next interrupt;
        // the kernel is single-threaded at this point, so there is nothing else
        // to run.
        unsafe {
            asm!("hlt", options(nomem, nostack));
        }
        spins += 1;
        if spins > 100_000_000 {
            crate::panic::panic_now("the timer stopped: waited for a tick that never came");
        }
    }
}

/// Sleeps for `ticks` timer ticks.
pub fn sleep_ticks(ticks_to_wait: u64) {
    wait_until(ticks().saturating_add(ticks_to_wait));
}

/// Sleeps for `millis` milliseconds, rounded up to whole ticks.
pub fn sleep_millis(millis: u64) {
    let ticks_to_wait = (millis + TICK_MILLIS - 1) / TICK_MILLIS;
    sleep_ticks(ticks_to_wait);
}

/// Spins without halting, for the same duration. Used by the self test with
/// interrupts disabled, where `hlt` would sleep until a timer that cannot arrive.
///
/// Spinning on the clock and not on a spin counter, because a counter is a property
/// of the CPU and a wait is a property of time. The first version of this counted
/// iterations (`millis * 2_000_000`) and was 279 ms for the thirty it asked for under
/// KVM -- nine times too long, and the boot budget paid for it until the boot was
/// measured step by step. The TSC is calibrated by the time this runs, which is the
/// same clock the boot budget is measured with, so "thirty milliseconds" now means
/// what it says on any machine.
fn busy_wait_millis(millis: u64) {
    let started = monotonic_micros();
    let micros = millis.saturating_mul(1_000);
    while monotonic_micros().saturating_sub(started) < micros {
        core::hint::spin_loop();
    }
}

pub fn enable_interrupts() {
    // SAFETY: every vector that can now arrive has a gate installed.
    unsafe {
        asm!("sti", options(nomem, nostack));
    }
}

pub fn disable_interrupts() {
    // SAFETY: only removes the ability to be preempted.
    unsafe {
        asm!("cli", options(nomem, nostack));
    }
}

/// Self test: proves an interrupt arrives, that the handler runs, that the counter
/// moves, and that returning from it does not disturb the interrupted code.
pub fn self_test() {
    crate::console::println("[ofs-kernel] timer self test");

    let start = ticks();
    let target = start + 5;
    wait_until(target);
    let end = ticks();

    crate::console::print("[ofs-kernel] timer self test: ");
    crate::console::print_dec((end - start) as u64);
    crate::console::print(" ticks in ");
    crate::console::print_dec(uptime_millis());
    crate::console::println(" ms");

    if end < target {
        crate::panic::panic_now("the tick counter did not advance");
    }
    if end == 0 {
        crate::panic::panic_now("the tick counter is stuck at zero");
    }

    // A second, longer observation: five ticks proving the deadline re-arms rather
    // than delivering once. A one-shot timer that is armed once and never again
    // passes the first check above and hangs or overshoots here.
    let before = ticks();
    sleep_ticks(5);
    let after = ticks();
    if after < before + 5 {
        crate::panic::panic_now("the one-shot timer was not re-armed for the next deadline");
    }

    // The period, measured rather than assumed. With the timer periodic this was
    // invisible: a hundred interrupts a second either way said nothing about how
    // long a second was, because the clock was the interrupt count. Now the timer
    // is armed for exactly one quantum, the clock times it, and the two must agree
    // (`specs/tickless.md` T2, T10, T11). A calibration off by a factor of two --
    // the PIT window measured against the wrong divisor, say -- is caught here and
    // nowhere else.
    let cpu_before = crate::cpu::percpu::timer_ticks_of(crate::cpu::percpu::this() as usize);
    let started = monotonic_micros();
    crate::cpu::apic::arm_quantum();
    while crate::cpu::percpu::timer_ticks_of(crate::cpu::percpu::this() as usize) == cpu_before {
        // SAFETY: halting with interrupts enabled returns on the next interrupt.
        unsafe {
            asm!("hlt", options(nomem, nostack));
        }
    }
    let quantum_micros = monotonic_micros() - started;
    crate::console::print("[ofs-kernel] timer: one quantum ");
    crate::console::print_dec(quantum_micros);
    crate::console::print(" us against ");
    crate::console::print_dec(TICK_MICROS);
    crate::console::println(" us asked for");
    // A tenth of the period either way. The APIC count is an integer and the PIT
    // window is what it is, so the period is not exactly 10 ms; a tenth is loose
    // enough for that and tight enough to catch a factor.
    if quantum_micros < TICK_MICROS - TICK_MICROS / 10
        || quantum_micros > TICK_MICROS + TICK_MICROS / 10
    {
        crate::panic::panic_now("the timer's period is not the hundredth of a second it claims");
    }

    // And the local APIC is in one-shot mode, not periodic
    // (`specs/tickless.md` T10). The period above would look identical either way:
    // a periodic timer armed for one quantum fires at the same instant. What
    // differs is what happens after, and a CPU that parks with a periodic LVT
    // keeps taking interrupts it has no deadline for -- which is the bug the idle
    // test measures a hundred milliseconds later. Saying it here names the cause.
    if crate::cpu::apic::timer_is_periodic() {
        crate::panic::panic_now("the local APIC timer is in periodic mode");
    }

    // The calibrated rate and 100 Hz must agree: a timer calibrated wrong would
    // still tick, just at the wrong speed, and every later timeout would be off by
    // the same factor.
    crate::console::print("[ofs-kernel] timer: rate ");
    crate::console::print_dec(crate::cpu::apic::ticks_per_10ms() as u64);
    crate::console::print(" cycles per 10 ms, one deadline at a time at ");
    crate::console::print_dec(TICK_HZ);
    crate::console::println(" Hz");

    // Masking proves two opposite things now, and the pair is the point of the
    // slice. Before the TSC clock, interrupts off meant the clock stopped, and this
    // test asserted that; asserting it today would assert the bug. The clock must
    // advance while interrupts are disabled (`T1`, `T16`), because it is a counter
    // being read and not a handler being reached -- and nothing may preempt a CPU
    // that asked not to be interrupted.
    let cpu = crate::cpu::percpu::this() as usize;
    let preemptions_before = crate::cpu::percpu::preemptions_of(cpu);
    let masked_at = ticks();
    let wait_started = monotonic_micros();
    disable_interrupts();
    busy_wait_millis(30);
    let wait_micros = monotonic_micros().saturating_sub(wait_started);
    let unmasked_after = ticks();
    let preemptions_masked = crate::cpu::percpu::preemptions_of(cpu);
    enable_interrupts();
    // The wait itself is asserted, not assumed. A busy wait that spins on a counter
    // is a wait whose length is set by the hardware it happens to run on: the version
    // that did took 279 ms to wait thirty, and nothing noticed because the only thing
    // asserted afterwards was "the clock moved at all". The ceiling is loose because
    // the TSC's own calibration is a ten millisecond window; it is tight enough to
    // catch a factor, which is what the bug was.
    crate::console::print("[ofs-kernel] timer: thirty milliseconds of spinning took ");
    crate::console::print_dec(wait_micros);
    crate::console::println(" us");
    if wait_micros < 30_000 || wait_micros > 45_000 {
        crate::panic::panic_now(
            "a busy wait for thirty milliseconds did not take thirty milliseconds",
        );
    }
    crate::console::print("[ofs-kernel] timer: clock ");
    crate::console::print_dec((unmasked_after - masked_at) as u64);
    crate::console::print(" tick(s) with interrupts off, ");
    crate::console::print_dec(preemptions_masked - preemptions_before);
    crate::console::println(" preemption(s)");
    if unmasked_after <= masked_at {
        crate::panic::panic_now("the clock stopped when interrupts were disabled");
    }
    if preemptions_masked != preemptions_before {
        crate::panic::panic_now("a context was preempted while interrupts were disabled");
    }

    // And they come back afterwards.
    let resumed_at = ticks();
    sleep_millis(30);
    if ticks() <= resumed_at {
        crate::panic::panic_now("interrupts did not resume after being disabled");
    }

    crate::console::println("[ofs-kernel] timer self test passed");
}
