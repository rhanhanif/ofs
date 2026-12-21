//! The local APIC and its timer.
//!
//! The local APIC is what actually delivers interrupts on this class of machine.
//! It lives in an MMIO window that firmware chooses and reports in the MADT, and
//! it is enabled through an MSR rather than a memory write.
//!
//! Requirements: `specs/interrupts.md` R8–R16.

use core::arch::asm;

use crate::console;
use crate::mem::paging;

// --- MSRs ------------------------------------------------------------------

const IA32_APIC_BASE: u32 = 0x1B;
const APIC_BASE_ENABLE: u64 = 1 << 11;
const APIC_BASE_X2: u64 = 1 << 10;
const APIC_BASE_PHYS_MASK: u64 = 0x000F_FFFF_FFFF_F000;
/// The address the local APIC answers at before any firmware moves it.
const APIC_DEFAULT_BASE: u64 = 0xFEE0_0000;

// --- Register offsets inside the MMIO window --------------------------------

const REG_ID: u64 = 0x20;
const REG_VERSION: u64 = 0x30;
const REG_TPR: u64 = 0x80;
const REG_EOI: u64 = 0xB0;
const REG_SVR: u64 = 0xF0;
const REG_TIMER_LVT: u64 = 0x320;
const REG_TIMER_INITIAL: u64 = 0x380;
const REG_TIMER_CURRENT: u64 = 0x390;
const REG_TIMER_DIVIDE: u64 = 0x3E0;
const REG_ICR_LOW: u64 = 0x300;
const REG_ICR_HIGH: u64 = 0x310;

const SVR_ENABLE: u32 = 1 << 8;
const SVR_SPURIOUS_VECTOR: u32 = 0xFF;
const LVT_MASKED: u32 = 1 << 16;
const LVT_PERIODIC: u32 = 1 << 17;
/// Divide configuration value 0b0011 means "divide by 16".
const TIMER_DIVIDE_16: u32 = 0b0011;

/// Local APIC MMIO window, as an address the kernel can use.
static mut LAPIC: u64 = 0;
/// Local APIC timer cycles per 10 ms, measured against the PIT.
static mut TICKS_PER_10MS: u32 = 0;

fn mmio(offset: u64) -> *mut u32 {
    // SAFETY: `LAPIC` is set once by `init` before any other function here runs,
    // and every offset above is a documented register inside the first 4 KiB of
    // the window, which `init` maps.
    unsafe { (LAPIC + offset) as *mut u32 }
}

fn read(offset: u64) -> u32 {
    // SAFETY: see `mmio`; volatile because the APIC updates these registers
    // behind the compiler's back.
    unsafe { core::ptr::read_volatile(mmio(offset)) }
}

fn write(offset: u64, value: u32) {
    // SAFETY: see `mmio`.
    unsafe { core::ptr::write_volatile(mmio(offset), value) };
}

fn rdmsr(msr: u32) -> u64 {
    let low: u32;
    let high: u32;
    // SAFETY: MSR 0x1B exists on every processor with an APIC.
    unsafe {
        asm!("rdmsr", in("ecx") msr, out("eax") low, out("edx") high, options(nostack));
    }
    ((high as u64) << 32) | low as u64
}

fn wrmsr(msr: u32, value: u64) {
    // SAFETY: as `rdmsr`.
    unsafe {
        asm!("wrmsr", in("ecx") msr, in("eax") value as u32, in("edx") (value >> 32) as u32, options(nostack));
    }
}

/// CPUID leaf 1 `EDX[9]`: an APIC is present on this processor.
pub fn cpu_has_apic() -> bool {
    let edx: u32;
    let leaf = 1u32;
    // SAFETY: CPUID leaf 1 is available on every x86_64 processor. `cpuid`
    // clobbers the low half of RBX, which LLVM reserves, so it is saved here
    // around the instruction instead of being declared as an operand.
    unsafe {
        asm!(
            "mov {saved:r}, rbx",
            "cpuid",
            "mov rbx, {saved:r}",
            saved = out(reg) _,
            inout("eax") leaf => _,
            out("edx") edx,
            out("ecx") _,
            options(nostack, preserves_flags),
        );
    }
    edx & (1 << 9) != 0
}

/// Enables the local APIC at `madt_base` and reports what it found.
///
/// `madt_base` of zero means the MADT did not name one, and the architectural
/// default applies.
pub fn init(madt_base: u64) {
    if !cpu_has_apic() {
        crate::panic::panic_now("cpuid says there is no local APIC on this CPU");
    }

    let base = if madt_base != 0 {
        madt_base
    } else {
        APIC_DEFAULT_BASE
    };

    // R9: the APIC window is not guaranteed to be inside the direct map's floor,
    // so map it explicitly before the first read. 4 KiB is the whole register
    // page; the mapping is made at 2 MiB granularity by the paging layer.
    paging::map_mmio(base, 4096);
    // SAFETY: single-threaded bring-up, before any other accessor runs.
    unsafe {
        LAPIC = paging::phys_to_virt(base);
    }

    // The MSR is the authority on where the APIC actually answers.
    let mut msr = rdmsr(IA32_APIC_BASE);
    let msr_base = msr & APIC_BASE_PHYS_MASK;
    if msr_base != base {
        console::print("[ofs-kernel] apic: madt says ");
        console::print_hex(base);
        console::print(" but msr says ");
        console::print_hex(msr_base);
        console::println("; following the MADT");
    }
    if msr & APIC_BASE_X2 != 0 {
        crate::panic::panic_now("x2apic mode is enabled; not supported yet");
    }

    if msr & APIC_BASE_ENABLE == 0 {
        msr |= APIC_BASE_ENABLE;
        wrmsr(IA32_APIC_BASE, msr);
    }

    // R11: a valid spurious vector, software enable, and priority 0 so nothing is
    // held off.
    write(REG_TPR, 0);
    write(REG_SVR, SVR_ENABLE | SVR_SPURIOUS_VECTOR);

    let id = read(REG_ID) >> 24;
    let version = read(REG_VERSION) & 0xFF;

    console::print("[ofs-kernel] apic: enabled at ");
    console::print_hex(base);
    console::print(" id ");
    console::print_dec(id as u64);
    console::print(" version ");
    console::print_hex(version as u64);
    console::print(" svr ");
    console::print_hex(read(REG_SVR) as u64);
    console::println("");

    // A register that reads back the value we wrote proves the window is mapped
    // and the APIC is answering, not just that the write did not fault.
    if read(REG_SVR) & SVR_ENABLE == 0 {
        crate::panic::panic_now("the local APIC did not accept its enable bit");
    }
}

// --- PIT, used only to calibrate ------------------------------------------

const PIT_CHANNEL2: u16 = 0x42;
const PIT_COMMAND: u16 = 0x43;
const PIT_HZ: u32 = 1_193_182;
/// The 8254 input clock is 1.193182 MHz, so 11932 counts is 10 ms.
const PIT_10MS_COUNT: u16 = 11932;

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

/// Waits for the PIT channel 2 output to rise, with a bounded number of polls.
///
/// The bound matters: if the PIT is absent or misprogrammed the output never
/// changes, and this function returning "timeout" is far better than a hang that
/// looks like a dead machine.
pub(crate) fn wait_pit_output_high(max_polls: u32) -> bool {
    for _ in 0..max_polls {
        // Port 0x61 bit 5 is the channel 2 output state.
        if inb(0x61) & 0x20 != 0 {
            return true;
        }
    }
    false
}

/// Programs the PIT channel 2 as a 10 ms one-shot and starts it.
///
/// R14: polling on channel 2 keeps the PIT out of the interrupt path entirely.
/// Channel 2 is also the only one with its gate under software control, which is
/// what lets this be a clean one-shot.
///
/// The boot clock uses the same window before the timer exists, which is why this
/// is crate-visible rather than private (`specs/resilience.md` R2).
pub(crate) fn start_pit_10ms() {
    // Gate on, speaker disconnected: bit 0 enables the channel 2 gate, bit 1
    // connects the output to the speaker and must stay clear.
    let control = inb(0x61);
    outb(0x61, (control & 0xFC) | 0x01);

    // Channel 2, mode 0 (interrupt on terminal count), lobyte/hibyte, binary.
    outb(PIT_COMMAND, 0xB0);
    outb(PIT_CHANNEL2, (PIT_10MS_COUNT & 0xFF) as u8);
    outb(PIT_CHANNEL2, (PIT_10MS_COUNT >> 8) as u8);
}

/// Calibrates the local APIC timer against the PIT and starts it periodic.
///
/// R13: the PIT frequency is documented and the APIC bus frequency is not, so the
/// only reliable way to know the APIC timer's rate is to measure it.
pub fn start_timer(vector: u8) {
    // R16 needs a periodic timer; mask it while calibrating so a stray expiry
    // cannot arrive before the handler exists.
    write(REG_TIMER_LVT, LVT_MASKED | vector as u32);
    write(REG_TIMER_DIVIDE, TIMER_DIVIDE_16);

    // --- 1. start the PIT and the APIC timer together ---------------------
    start_pit_10ms();
    write(REG_TIMER_CURRENT, 0);
    write(REG_TIMER_INITIAL, u32::MAX);

    // --- 2. wait for the PIT to expire ------------------------------------
    if !wait_pit_output_high(20_000_000) {
        crate::panic::panic_now("the PIT never expired; cannot calibrate the APIC timer");
    }

    // --- 3. stop the APIC timer and read how far it got -------------------
    let remaining = read(REG_TIMER_CURRENT);
    write(REG_TIMER_INITIAL, 0);
    write(REG_TIMER_LVT, LVT_MASKED | vector as u32);

    let elapsed = u32::MAX - remaining;
    if elapsed == 0 {
        crate::panic::panic_now("the APIC timer did not count while the PIT ran");
    }
    // A plausible measurement is at least a few tens of thousands of cycles in
    // 10 ms: every APIC timer runs at tens of MHz at the very least. A handful of
    // counts means the PIT expired before the timer was started, which would
    // produce a 100 Hz timer that is wrong by orders of magnitude and every later
    // timeout with it.
    if elapsed < 10_000 {
        crate::panic::panic_now("the measured APIC timer rate is implausible");
    }

    console::print("[ofs-kernel] timer: calibrated ");
    console::print_dec(elapsed as u64);
    console::print(" apic cycles per 10 ms (pit ");
    console::print_dec(PIT_HZ as u64);
    console::print(" Hz, count ");
    console::print_dec(PIT_10MS_COUNT as u64);
    console::println(")");

    // --- 4. run it periodically, one period per 10 ms --------------------
    // R15: 100 Hz. The calibrated count is exactly one period, so no scaling is
    // involved and the rate cannot drift with a division.
    write(REG_TIMER_DIVIDE, TIMER_DIVIDE_16);
    write(REG_TIMER_LVT, LVT_PERIODIC | vector as u32);
    write(REG_TIMER_INITIAL, elapsed);

    // SAFETY: single-threaded bring-up.
    unsafe {
        TICKS_PER_10MS = elapsed;
    }

    // Calibration needs a running timer; the clock does not. From here the timer
    // is armed one expiry at a time by whichever decision needs it, and a CPU with
    // nothing to do masks it (`specs/tickless.md` T10, T11).
    mask_timer();
    console::print("[ofs-kernel] timer: one-shot, calibrated count ");
    console::print_dec(elapsed as u64);
    console::println("");
}

/// The timer count for one 10 ms quantum, as the boot CPU measured it.
fn quantum_count() -> u32 {
    let count = ticks_per_10ms();
    if count == 0 {
        crate::panic::panic_now("the APIC timer rate was never calibrated");
    }
    count
}

/// Arms this CPU's timer for one expiry, `count` bus cycles from now.
///
/// One-shot, not periodic: the periodic bit is what makes an idle CPU take an
/// interrupt it has no use for, and after this slice the timer is a deadline and
/// not a clock (`specs/tickless.md` T10).
pub fn arm_one_shot(count: u32) {
    // A count of zero asks the APIC for an interrupt it cannot deliver; the
    // nearest it can do is one cycle (`specs/tickless.md` T12).
    let count = if count == 0 { 1 } else { count };
    write(REG_TIMER_DIVIDE, TIMER_DIVIDE_16);
    write(REG_TIMER_LVT, crate::cpu::irq::TIMER_VECTOR as u32);
    write(REG_TIMER_INITIAL, count);
}

/// Arms this CPU's timer for the next scheduling quantum.
pub fn arm_quantum() {
    arm_one_shot(quantum_count());
}

/// Arms this CPU's timer for `ticks` of 10 ms, for a kernel wait with a deadline.
pub fn arm_ticks(ticks: u64) {
    let count = quantum_count() as u64;
    let scaled = ticks.saturating_mul(count);
    arm_one_shot(if scaled > u32::MAX as u64 {
        u32::MAX
    } else {
        scaled as u32
    });
}

/// Stops this CPU's timer. An expiry already latched is still delivered, so this
/// is "no *new* deadline", not "no interrupt at all".
pub fn mask_timer() {
    write(REG_TIMER_LVT, LVT_MASKED | crate::cpu::irq::TIMER_VECTOR as u32);
}

/// True if this CPU's timer is in periodic mode -- which after this slice it must
/// never be outside the calibration window (`specs/tickless.md` T10).
pub fn timer_is_periodic() -> bool {
    read(REG_TIMER_LVT) & LVT_PERIODIC != 0
}

/// Sends this CPU's wake IPI to another CPU, which is how a parked CPU with a
/// masked timer learns that there is work (`specs/tickless.md` T13).
pub fn send_wake(apic_id: u32) {
    // Fixed delivery, physical destination, edge triggered: one CPU, one vector,
    // no line state to keep. Level-triggered is for INIT and for the IO APIC's
    // lines; a fixed-delivery IPI that asserted a level would be asking the
    // destination's APIC to hold something nobody will ever de-assert.
    write(REG_ICR_HIGH, apic_id << 24);
    write(
        REG_ICR_LOW,
        ICR_FIXED | crate::cpu::irq::WAKE_VECTOR as u32,
    );
}

/// The boot processor's local APIC id, as the APIC reports it.
///
/// Used as the destination of an IO APIC redirection entry. From the APIC, not from
/// CPUID: the two agree on every machine that matters and the APIC is the one the
/// entry is addressed to.
pub fn local_id() -> u8 {
    (read(REG_ID) >> 24) as u8
}

/// Acknowledges the current interrupt. Must be called exactly once per delivered
/// interrupt, before returning, or the APIC will not deliver the next one.
pub fn end_of_interrupt() {
    write(REG_EOI, 0);
}

// --- starting other CPUs ---------------------------------------------------

const ICR_DELIVERY_PENDING: u32 = 1 << 12;
/// INIT, level-triggered, asserted: the first message of an AP's wake-up.
const ICR_INIT: u32 = (5 << 8) | (1 << 14);
/// STARTUP, delivered to the physical APIC `vector` names a page.
const ICR_STARTUP: u32 = 6 << 8;
/// FIXED delivery: interrupt `vector` on the destination's local APIC.
const ICR_FIXED: u32 = 0b000 << 8;

/// Enables the local APIC on another CPU without re-measuring its timer.
///
/// The window and the vector are the same on every CPU, and the tick count was
/// measured once against the PIT by the boot CPU. An AP only has to turn its own
/// APIC on and point it at the same vector (`specs/smp.md` M12).
pub fn init_ap() {
    if !cpu_has_apic() {
        crate::panic::panic_now("cpuid says there is no local APIC on this CPU");
    }
    let mut msr = rdmsr(IA32_APIC_BASE);
    if msr & APIC_BASE_ENABLE == 0 {
        msr |= APIC_BASE_ENABLE;
        wrmsr(IA32_APIC_BASE, msr);
    }
    write(REG_TPR, 0);
    write(REG_SVR, SVR_ENABLE | SVR_SPURIOUS_VECTOR);
    if read(REG_SVR) & SVR_ENABLE == 0 {
        crate::panic::panic_now("an application processor did not accept its APIC enable bit");
    }
}

/// Starts this CPU's timer at the rate the boot CPU measured.
pub fn start_timer_ap(vector: u8) {
    // Only this CPU's LVT and timer registers are written: no shared static is
    // touched before the kernel lock (`specs/smp.md` M13).
    //
    // It starts masked. A CPU that has been online for a few microseconds has
    // nothing to preempt, and the loop's first decision is the one that decides
    // whether it needs a deadline at all (`specs/tickless.md` T11).
    write(REG_TIMER_DIVIDE, TIMER_DIVIDE_16);
    write(REG_TIMER_LVT, LVT_MASKED | vector as u32);
    write(REG_TIMER_INITIAL, 0);
}

fn wait_for_delivery() {
    // A bounded poll: if the APIC never accepts the request, the boot reports a
    // CPU that did not come up instead of hanging in an IPI send.
    for _ in 0..1_000_000u32 {
        if read(REG_ICR_LOW) & ICR_DELIVERY_PENDING == 0 {
            return;
        }
    }
    crate::panic::panic_now("the local APIC never delivered an IPI");
}

fn send_ipi(apic_id: u8, command: u32) {
    // The destination goes in the high word, physical destination mode (the
    // default), before the command in the low word starts the delivery.
    write(REG_ICR_HIGH, (apic_id as u32) << 24);
    write(REG_ICR_LOW, command);
    wait_for_delivery();
}

/// Sends `INIT` to one CPU.
pub fn send_init(apic_id: u8) {
    send_ipi(apic_id, ICR_INIT);
}

/// Sends `SIPI` pointing at the page `vector` names.
pub fn send_sipi(apic_id: u8, vector: u8) {
    send_ipi(apic_id, ICR_STARTUP | vector as u32);
}

/// Busy-waits for at least `microseconds`, calibrated against the tick counter.
pub fn wait_micros(microseconds: u64) {
    // The PIT is not available to an AP and the TSC rate is not known, so time is
    // measured against the tick counter the boot CPU already started. One tick is
    // 10 ms, so this rounds up to a tick and waits for it to advance.
    let ticks = microseconds.div_ceil(crate::time::TICK_MICROS).max(1);
    let start = crate::time::ticks();
    while crate::time::ticks() < start + ticks {
        core::hint::spin_loop();
    }
}

/// Measured APIC timer cycles per 10 ms, or 0 before calibration.
pub fn ticks_per_10ms() -> u32 {
    // SAFETY: written once during bring-up, read-only afterwards.
    unsafe { TICKS_PER_10MS }
}
