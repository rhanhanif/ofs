//! Per-CPU state and the kernel lock.
//!
//! Everything that must be true of *one* CPU and nothing else lives in a
//! [`PerCpu`] block: the stack `syscall` switches to, the user stack of the call
//! in flight, the context running here, and how many times this CPU has taken the
//! kernel lock. The block is found through `%gs`, whose base is set once per CPU,
//! so kernel code writes `%gs:offset` and never asks which CPU it is on.
//!
//! Requirement: `specs/smp.md` M1–M8.

use core::arch::asm;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// The most CPUs this kernel will start. The table it feeds (`MAX_PROCESSES`) is
/// smaller than this on purpose: more CPUs than runnable processes is the normal
/// state of a desktop, and a CPU with nothing to run halts.
pub const MAX_CPUS: usize = 8;

/// One CPU's own state.
///
/// The field order and offsets are part of the contract with `syscall.asm`, which
/// reads `kernel_rsp` and `user_rsp` by name: the assembly includes this module's
/// offset constants rather than recomputing them, so a field added in the middle
/// breaks the build instead of the boot.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PerCpu {
    /// Dense 0-based CPU number, the identity every other table agrees with.
    pub index: u32,
    /// This CPU's APIC ID, as the MADT spelled it.
    pub apic_id: u32,
    /// Top of this CPU's kernel stack: where `syscall` lands.
    pub kernel_rsp: u64,
    /// Ring-3 stack pointer of the syscall in flight on this CPU.
    pub user_rsp: u64,
    /// The context running on this CPU, as an index into the process table.
    pub current: u32,
    /// How many times this CPU has taken the kernel lock. 0 means "not held";
    /// the block is per CPU, so this depth is also the ownership fact.
    pub lock_depth: u32,
    /// This CPU is inside the scheduler: a tick may preempt what it is running.
    pub running: bool,
    /// Interrupts taken on this CPU, which is how a run proves more than one CPU
    /// was actually working.
    pub interrupts: u64,
    /// Contexts this CPU entered. The number that proves the scheduler spread the
    /// work and that it was not all done on the boot CPU (`specs/smp.md` M16).
    pub contexts: u64,
    /// Top of this CPU's idle stack: where the scheduler entry loop stands while
    /// it halts waiting for something to run. It is a stack of its own because the
    /// interrupt that ends the wait pushes a frame, and on the loop's own stack
    /// that frame would land on the slot holding the continuation the loop has to
    /// return to (`specs/smp.md` M15).
    pub idle_rsp: u64,
    /// The continuation `ofs_sched_start` saves so `ofs_sched_leave` can return to
    /// the scheduler-entry loop after the last context ends. One per CPU: an AP
    /// returns to its own bring-up loop, not the boot CPU's.
    pub k_rsp: u64,
    pub k_rbx: u64,
    pub k_rbp: u64,
    pub k_r12: u64,
    pub k_r13: u64,
    pub k_r14: u64,
    pub k_r15: u64,
}

const _: () = assert!(core::mem::size_of::<PerCpu>() == 120);
const _: () = assert!(core::mem::align_of::<PerCpu>() == 8);

/// One block per CPU. Static, because a CPU needs its block before any allocator
/// exists and because the address never changes.
static mut CPUS: [PerCpu; MAX_CPUS] = [PerCpu {
    index: 0,
    apic_id: 0,
    kernel_rsp: 0,
    user_rsp: 0,
    current: 0,
    lock_depth: 0,
    running: false,
    interrupts: 0,
    contexts: 0,
    idle_rsp: 0,
    k_rsp: 0,
    k_rbx: 0,
    k_rbp: 0,
    k_r12: 0,
    k_r13: 0,
    k_r14: 0,
    k_r15: 0,
}; MAX_CPUS];

/// Records the boot CPU's TSC just before CPU `index` is started. Called by the
/// boot CPU: the marker is the only thing an AP needs from it
/// (`specs/tickless.md` §3.3).
pub fn set_tsc_marker(index: usize, value: u64) {
    TSC_MARKERS[index].store(value, Ordering::Release);
}

/// The marker CPU `index` was started at.
pub fn tsc_marker(index: usize) -> u64 {
    TSC_MARKERS[index].load(Ordering::Acquire)
}

/// Stores the offset CPU `index` measured for itself and marks it measured.
pub fn set_tsc_offset(index: usize, offset: u64) {
    TSC_OFFSETS[index].store(offset, Ordering::Release);
    TSC_MEASURED.fetch_or(1 << index, Ordering::Release);
}

/// This CPU's TSC offset.
///
/// # Panics
///
/// If this CPU never measured one. The alternative -- returning the raw TSC --
/// would be a plausible-looking number that is wrong by the difference between two
/// CPUs' counters, which is exactly the bug the offset exists to remove
/// (`specs/tickless.md` T3).
pub fn tsc_offset() -> u64 {
    let index = this() as usize;
    if index >= MAX_CPUS || TSC_MEASURED.load(Ordering::Acquire) & (1 << index) == 0 {
        crate::panic::panic_now("the clock was read on a CPU whose TSC offset was never measured");
    }
    TSC_OFFSETS[index].load(Ordering::Acquire)
}

/// Counts one wake IPI on this CPU.
pub fn count_wake() {
    let index = this() as usize;
    if index < MAX_CPUS {
        WAKE_COUNTS[index].fetch_add(1, Ordering::Relaxed);
    }
}

/// Wake IPIs CPU `index` has answered.
pub fn wakes_of(index: usize) -> u64 {
    WAKE_COUNTS[index].load(Ordering::Relaxed)
}

/// Counts an interrupt this CPU took from ring 3 with the lock free.
pub fn count_ring3_entry() {
    let index = this() as usize;
    if index < MAX_CPUS {
        RING3_COUNTS[index].fetch_add(1, Ordering::Relaxed);
    }
}

/// Interrupts `index` took from ring 3 with the lock free.
pub fn ring3_entries(index: usize) -> u64 {
    RING3_COUNTS[index].load(Ordering::Relaxed)
}

/// Records that this CPU is about to halt, and whether its timer is masked.
pub fn set_parked(masked: bool) {
    let index = this() as usize;
    let bit = 1 << index;
    if masked {
        PARKED_MASKED.fetch_or(bit, Ordering::Release);
    } else {
        PARKED_MASKED.fetch_and(!bit, Ordering::Release);
    }
    PARKED.fetch_or(bit, Ordering::Release);
}

/// Records that this CPU is no longer halted.
pub fn clear_parked() {
    let bit = 1 << (this() as usize);
    PARKED.fetch_and(!bit, Ordering::Release);
    PARKED_MASKED.fetch_and(!bit, Ordering::Release);
}

/// True if CPU `index` is halted with nothing to run.
pub fn is_parked(index: usize) -> bool {
    PARKED.load(Ordering::Acquire) & (1 << index) != 0
}

/// True if CPU `index` parked with its timer masked.
pub fn parked_masked(index: usize) -> bool {
    PARKED_MASKED.load(Ordering::Acquire) & (1 << index) != 0
}

/// Bit `n` is set once CPU `n` is online. One atomic word, so the boot CPU's
/// bounded wait and the AP's own announcement agree on one fact instead of two
/// writers touching a plain byte (`specs/smp.md` M13).
static ONLINE_MASK: AtomicU64 = AtomicU64::new(0);

/// Cycles to add to CPU `n`'s time-stamp counter to put it on the boot CPU's
/// timeline (`specs/tickless.md` §3.3). Written once by CPU `n` itself before it
/// announces itself; read on every clock reading afterwards.
static TSC_OFFSETS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

/// The boot CPU's `rdtsc()` taken immediately before the SIPI that started CPU
/// `n`. The AP subtracts its own reading from this to get its offset, so the
/// trampoline's duration becomes part of the offset rather than a gap in time.
static TSC_MARKERS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

/// Bit `n`: CPU `n` has measured its offset. A CPU whose bit is clear must not be
/// asked for the time — its raw TSC is a number in the set of wrong answers.
static TSC_MEASURED: AtomicU64 = AtomicU64::new(0);

/// Wake IPIs this CPU has answered. A parked CPU that says it took none was not
/// asleep, and one that took none while another CPU sent it one is a CPU that
/// missed the message (`specs/tickless.md` T13).
static WAKE_COUNTS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

/// Interrupts this CPU took from ring 3 with the kernel lock free.
///
/// Counted so the guard beside it is a number and not a hope: a `leave` that never
/// ran makes a CPU believe it owns the lock, and every later take on it nests
/// instead of blocking, so the boot goes on and the damage shows up much later as a
/// release at zero (`specs/smp.md` M5). The guard panics on the first one, which
/// means the count only accumulates on a machine where nothing leaked -- and a zero
/// is then the statement that this CPU never took a single interrupt from user mode,
/// which is a mistake in the test rather than in the lock.
static RING3_COUNTS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

/// Bit `n`: CPU `n` is halted with nothing to run. Written under the kernel lock
/// by its own CPU before it halts, so a CPU that finds the bit set may send it an
/// IPI without the message being lost: the interrupt is latched and delivered at
/// the `sti; hlt` that follows (`specs/tickless.md` T13).
static PARKED: AtomicU64 = AtomicU64::new(0);

/// Bit `n`: CPU `n` parked with its timer masked, which is the property the idle
/// claim rests on (`specs/tickless.md` T10, T11).
static PARKED_MASKED: AtomicU64 = AtomicU64::new(0);

/// Per-CPU event counters read by the boot CPU after the run. Atomics because
/// another CPU writes them while the boot CPU reads: an aligned plain read is
/// not a synchronisation primitive, and these counters are the evidence.
static TIMER_COUNTS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static HALT_COUNTS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static PREEMPTION_COUNTS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

/// Byte offsets into [`PerCpu`], for the assembly that cannot use the struct.
pub const KERNEL_RSP_OFFSET: usize = core::mem::offset_of!(PerCpu, kernel_rsp);
pub const USER_RSP_OFFSET: usize = core::mem::offset_of!(PerCpu, user_rsp);
pub const K_RSP_OFFSET: usize = core::mem::offset_of!(PerCpu, k_rsp);
pub const K_RBX_OFFSET: usize = core::mem::offset_of!(PerCpu, k_rbx);
pub const K_RBP_OFFSET: usize = core::mem::offset_of!(PerCpu, k_rbp);
pub const K_R12_OFFSET: usize = core::mem::offset_of!(PerCpu, k_r12);
pub const K_R13_OFFSET: usize = core::mem::offset_of!(PerCpu, k_r13);
pub const K_R14_OFFSET: usize = core::mem::offset_of!(PerCpu, k_r14);
pub const K_R15_OFFSET: usize = core::mem::offset_of!(PerCpu, k_r15);

/// The CPU this code is running on.
///
/// `%gs` is the per-CPU base, so this is one instruction and no memory walk: a
/// table lookup would be a shared cache line and would need a lock.
pub fn this() -> u32 {
    let index: u32;
    // SAFETY: the base of `%gs` is set by `init_bsp` before anything calls this,
    // and an AP sets its own before it takes an interrupt.
    unsafe { asm!("mov {:e}, gs:[0]", out(reg) index, options(nostack, preserves_flags)) };
    index
}

/// Address of CPU `index`'s `PerCpu` block.
///
/// The value `%gs` is programmed with; exposed for the self test that checks the
/// base was installed and that every CPU's block is its own (`specs/smp.md` M1,
/// M2).
pub fn block_addr(index: usize) -> u64 {
    assert!(index < MAX_CPUS, "per-CPU index out of range");
    let blocks = &raw mut CPUS;
    // SAFETY: `index` is in range and the array is static.
    unsafe { core::ptr::addr_of_mut!((*blocks)[index]) as u64 }
}

/// This CPU's `IA32_GS_BASE` value.
pub fn gs_base() -> u64 {
    const IA32_GS_BASE: u32 = 0xC000_0101;
    let low: u32;
    let high: u32;
    // SAFETY: reading an architectural MSR that exists on every x86_64 CPU.
    unsafe {
        asm!("rdmsr", in("ecx") IA32_GS_BASE, out("eax") low, out("edx") high, options(nostack, preserves_flags));
    }
    ((high as u64) << 32) | low as u64
}

/// One CPU's block, by number.
///
/// # Safety
///
/// The caller must hold the kernel lock, or be the CPU it is asking about before
/// that CPU exists, so that no other CPU is writing the same block.
pub unsafe fn block_of(index: usize) -> &'static mut PerCpu {
    assert!(index < MAX_CPUS, "per-CPU index out of range");
    let blocks = &raw mut CPUS;
    // SAFETY: `index` is in range and the array is static.
    unsafe { &mut (*blocks)[index] }
}

/// The running CPU's block.
///
/// # Safety
///
/// The caller must be running on that CPU, which is what `%gs` guarantees; no
/// other CPU writes this block.
pub unsafe fn block() -> &'static mut PerCpu {
    let index = this() as usize;
    // SAFETY: `index` came from `%gs`, which only ever names an initialised block.
    unsafe { block_of(index) }
}

/// Points `%gs` at one CPU's block.
///
/// The base is written once per CPU and never swapped: user mode has no GS base
/// of its own in this slice, and nothing enables `CR4.FSGSBASE`, so a program
/// cannot read or move it (`specs/smp.md` M2).
pub fn set_base(index: usize) {
    assert!(index < MAX_CPUS, "per-CPU index out of range");
    let base = block_addr(index);
    const IA32_GS_BASE: u32 = 0xC000_0101;
    write_msr(IA32_GS_BASE, base);
}

fn write_msr(msr: u32, value: u64) {
    let low = value as u32;
    let high = (value >> 32) as u32;
    // SAFETY: writing an architectural MSR that exists on every x86_64 CPU.
    unsafe {
        asm!(
            "wrmsr",
            in("ecx") msr,
            in("eax") low,
            in("edx") high,
            options(nostack, preserves_flags),
        );
    }
}

/// Prepares CPU 0: its block, its `%gs` base, and its place in the table.
///
/// Called once, before the first entry into the kernel that could read `%gs`.
/// The APIC ID is filled in later, by `set_apic_id`, once the APIC is up: this
/// runs before the local APIC has been mapped.
pub fn init_bsp() {
    set_base(0);
    if gs_base() != block_addr(0) {
        crate::panic::panic_now("the boot CPU's %gs base is not its own per-CPU block");
    }
    // SAFETY: single-threaded bring-up on CPU 0.
    unsafe {
        let cpu = block_of(0);
        cpu.index = 0;
        cpu.lock_depth = 0;
        cpu.running = false;
    }
    // CPU 0 is the reference every other CPU's offset is measured against, so its
    // offset is zero by definition and it is usable as soon as it exists
    // (`specs/tickless.md` §3.3).
    set_tsc_offset(0, 0);
    ONLINE_MASK.store(1, Ordering::SeqCst);
}

/// Records that CPU `index` is up, and returns how many are.
pub fn mark_online(index: usize) -> u32 {
    assert!(index < MAX_CPUS, "per-CPU index out of range");
    let bit = 1u64 << index;
    let mask = ONLINE_MASK.fetch_or(bit, Ordering::SeqCst) | bit;
    mask.count_ones()
}

pub fn online() -> u32 {
    ONLINE_MASK.load(Ordering::SeqCst).count_ones()
}

/// True once CPU `index` has said it is up. Read by the boot CPU while it waits.
pub fn is_online(index: usize) -> bool {
    assert!(index < MAX_CPUS, "per-CPU index out of range");
    ONLINE_MASK.load(Ordering::SeqCst) & (1u64 << index) != 0
}

/// The context running on this CPU, as a process-table index.
pub fn current() -> usize {
    // SAFETY: the running CPU reads its own block; nothing else writes this field.
    unsafe { block().current as usize }
}

/// The ring-3 stack pointer of the syscall in flight on this CPU.
pub fn user_rsp() -> u64 {
    // SAFETY: the running CPU reads its own block.
    unsafe { block().user_rsp }
}

pub fn set_user_rsp(value: u64) {
    // SAFETY: the running CPU writes its own block.
    unsafe { block().user_rsp = value }
}

pub fn set_current(index: usize) {
    // SAFETY: the running CPU writes its own block.
    unsafe { block().current = index as u32 }
}

/// True while this CPU is inside the scheduler.
pub fn running() -> bool {
    // SAFETY: the running CPU reads its own block.
    unsafe { block().running }
}

pub fn set_running(value: bool) {
    // SAFETY: the running CPU writes its own block.
    unsafe { block().running = value }
}

/// The APIC ID of CPU `index`, once the boot CPU has filled it in.
pub fn apic_id(index: usize) -> u32 {
    // SAFETY: reading a field of a static block; the boot CPU is the only writer
    // and it writes before that CPU exists.
    unsafe { block_of(index).apic_id }
}

pub fn set_apic_id(index: usize, id: u32) {
    // SAFETY: as above.
    unsafe { block_of(index).apic_id = id };
}

pub fn set_kernel_rsp(index: usize, top: u64) {
    // SAFETY: the boot CPU prepares an AP's block before starting it.
    unsafe { block_of(index).kernel_rsp = top };
}

/// How many times the running CPU has taken the kernel lock without releasing.
pub fn lock_depth() -> u32 {
    // SAFETY: the running CPU reads its own block.
    unsafe { block().lock_depth }
}

/// Counts an interrupt taken on this CPU.
pub fn count_interrupt() {
    // SAFETY: the running CPU writes its own block, and nothing else does.
    unsafe {
        let cpu = block();
        cpu.interrupts += 1;
    }
}

pub fn idle_rsp() -> u64 {
    // SAFETY: the running CPU reads its own block.
    unsafe { block().idle_rsp }
}

pub fn set_idle_rsp(top: u64) {
    // SAFETY: the running CPU writes its own block.
    unsafe { block().idle_rsp = top }
}

/// Counts a context this CPU entered.
pub fn count_context(index: usize) {
    // SAFETY: the running CPU writes its own block. `index` is the caller's own
    // number, taken from the table it just made running.
    unsafe {
        let cpu = block();
        debug_assert_eq!(cpu.current as usize, index);
        cpu.contexts += 1;
    }
}

pub fn contexts_of(index: usize) -> u64 {
    // SAFETY: reading a field of a static block; only the owning CPU writes it.
    unsafe { block_of(index).contexts }
}

pub fn interrupts_of(index: usize) -> u64 {
    // SAFETY: reading a field of a static block; an aligned u64 read does not tear
    // and only the owning CPU writes it.
    unsafe { block_of(index).interrupts }
}

/// Clears the per-CPU evidence counters before the SMP self test, so what it
/// reports is what happened while more than one CPU was online (`specs/smp.md`
/// §5). Called on the boot CPU before any AP starts.
pub fn reset_evidence() {
    for index in 0..MAX_CPUS {
        // SAFETY: no AP is online yet and the boot CPU is the only writer.
        unsafe {
            let cpu = block_of(index);
            cpu.interrupts = 0;
            cpu.contexts = 0;
        }
        TIMER_COUNTS[index].store(0, Ordering::Relaxed);
        HALT_COUNTS[index].store(0, Ordering::Relaxed);
        PREEMPTION_COUNTS[index].store(0, Ordering::Relaxed);
    }
}

/// Counts a timer interrupt handled on this CPU.
pub fn count_timer_tick() {
    let cpu = this() as usize;
    TIMER_COUNTS[cpu].fetch_add(1, Ordering::Relaxed);
}

pub fn timer_ticks_of(index: usize) -> u64 {
    TIMER_COUNTS[index].load(Ordering::Relaxed)
}

/// Counts one entry into the scheduler's idle halt on this CPU.
pub fn count_halt() {
    let cpu = this() as usize;
    HALT_COUNTS[cpu].fetch_add(1, Ordering::Relaxed);
}

pub fn halts_of(index: usize) -> u64 {
    HALT_COUNTS[index].load(Ordering::Relaxed)
}

/// Counts a context the timer actually preempted on this CPU.
pub fn count_preemption() {
    let cpu = this() as usize;
    PREEMPTION_COUNTS[cpu].fetch_add(1, Ordering::Relaxed);
}

pub fn preemptions_of(index: usize) -> u64 {
    PREEMPTION_COUNTS[index].load(Ordering::Relaxed)
}

// ---------------------------------------------------------------------------
// The kernel lock
// ---------------------------------------------------------------------------

/// A ticket spinlock around the whole kernel.
///
/// A CPU takes a number and waits for it to come up, so no CPU can starve
/// another; waiting spins with `pause`, which is what the instruction exists for.
/// The depth lives in the per-CPU block, because "this CPU holds it" is a fact
/// about the CPU and not about the process: a take by the CPU whose block shows a
/// depth above zero is a nested take, and the last leave unlocks
/// (`specs/smp.md` M6, M7).
pub struct KernelLock {
    next: AtomicU32,
    serving: AtomicU32,
}

impl KernelLock {
    pub const fn new() -> Self {
        Self {
            next: AtomicU32::new(0),
            serving: AtomicU32::new(0),
        }
    }

    /// Takes the lock for the running CPU.
    pub fn enter(&self) {
        // SAFETY: the running CPU owns its block and nothing else writes it.
        unsafe {
            let cpu = block();
            if cpu.lock_depth > 0 {
                // A nested entry on a CPU that already holds it. There is no path
                // today that can do this (interrupts are off inside the kernel and
                // a CPL-0 fault panics), but the depth is what makes take/release
                // safe to write as a pair of calls.
                cpu.lock_depth += 1;
                return;
            }
            let ticket = self.next.fetch_add(1, Ordering::Relaxed);
            // A ticket that is already serving was free when it was taken; any
            // other value means someone was ahead, which is contention.
            if self.serving.load(Ordering::Relaxed) != ticket {
                CONTENDED.fetch_add(1, Ordering::Relaxed);
            }
            let mut spins: u32 = 0;
            while self.serving.load(Ordering::Acquire) != ticket {
                // `pause` is a hint that this is a spin, and on a hypervisor it is
                // also what keeps the vCPU from hogging the physical core.
                asm!("pause", options(nomem, nostack, preserves_flags));
                spins += 1;
                if spins == u32::MAX {
                    crate::panic::panic_now("the kernel lock is stuck: a ticket never served");
                }
            }
            cpu.lock_depth = 1;
        }
        TAKES.fetch_add(1, Ordering::Relaxed);
    }

    /// Releases the lock for the running CPU.
    pub fn leave(&self) {
        // SAFETY: as in `enter`.
        unsafe {
            let cpu = block();
            if cpu.lock_depth == 0 {
                crate::panic::panic_now("releasing the kernel lock a CPU does not hold");
            }
            cpu.lock_depth -= 1;
            if cpu.lock_depth > 0 {
                return;
            }
            self.serving.fetch_add(1, Ordering::Release);
        }
    }

    /// Releases the lock however many times this CPU has taken it.
    ///
    /// Only for a path that ends a context and never returns to the code that took
    /// the lock: an exit inside a syscall, and a process killed by a fault.
    pub fn release_all(&self) {
        // SAFETY: as in `enter`.
        unsafe {
            let cpu = block();
            while cpu.lock_depth > 0 {
                self.leave();
            }
            // `leave` reads the block again; the loop above is single-threaded
            // inside this CPU.
        }
    }
}

/// The one lock every kernel entry takes.
pub static KERNEL_LOCK: KernelLock = KernelLock::new();

static TAKES: AtomicU64 = AtomicU64::new(0);
static CONTENDED: AtomicU64 = AtomicU64::new(0);

/// Takes and releases, in that order, so the lock can be counted.
pub fn takes() -> u64 {
    TAKES.load(Ordering::Relaxed)
}

pub fn contended() -> u64 {
    CONTENDED.load(Ordering::Relaxed)
}
