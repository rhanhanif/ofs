//! Processes and the scheduler.
//!
//! One process is one address space, one kernel stack, and one saved interrupt
//! frame. The scheduler is round-robin over a fixed table and runs at the timer
//! tick, which is where a program that never asks for anything loses the CPU.
//!
//! The switch is the same operation as the return from an interrupt. Every process
//! that is not running has an interrupt frame sitting on its own kernel stack; the
//! scheduler picks the next one, loads its `%cr3`, and returns its saved stack
//! pointer to the assembly epilogue, which pops the frame and `iretq`s. There is
//! exactly one way back into a process, so there is exactly one layout to get
//! right.
//!
//! Requirements: `specs/scheduler.md`.

use core::arch::global_asm;

use crate::console;
use crate::cpu::gdt;
use crate::cpu::idt::InterruptFrame;
use crate::mem::address_space::AddressSpace;
use crate::mem::frame;
use crate::mem::paging;
use crate::panic;
use crate::syscall;
use crate::user;

/// Slots in the process table. Small on purpose: the table is scanned, not
/// indexed, and a machine with 2 GB of RAM does not run 4000 processes at once.
pub const MAX_PROCESSES: usize = 8;

/// How much kernel stack each process gets from the shared arena.
const KERNEL_STACK_SIZE: u64 = 256 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Free,
    Ready,
    Running,
    /// Ended, and its frames have been returned.
    Dead,
}

struct Process {
    state: State,
    pid: u64,
    /// `None` once the process has been reaped.
    space: Option<AddressSpace>,
    /// Top of this process's kernel stack, which is what `TSS.rsp0` gets.
    kernel_top: u64,
    /// Saved interrupt frame while the process is not running.
    rsp: u64,
}

impl Process {
    const EMPTY: Self = Self {
        state: State::Free,
        pid: 0,
        space: None,
        kernel_top: 0,
        rsp: 0,
    };
}

/// One process's final state, kept after the slot is reused.
pub struct Outcome {
    pub pid: u64,
    /// Exit status for a program that exited, or the faulting vector.
    pub value: u64,
    /// True when the process ended by faulting rather than by `proc_exit`.
    pub faulted: bool,
}

static mut PROCESSES: [Process; MAX_PROCESSES] = [
    Process::EMPTY,
    Process::EMPTY,
    Process::EMPTY,
    Process::EMPTY,
    Process::EMPTY,
    Process::EMPTY,
    Process::EMPTY,
    Process::EMPTY,
];

static mut CURRENT: usize = 0;
/// True between the first `run` and the last process ending. A tick that arrives
/// while it is false is an ordinary tick during bring-up, not a missed switch.
static mut RUNNING: bool = false;
static mut NEXT_PID: u64 = 1;
/// Physical frame holding every process's kernel stack, divided into slots.
static mut ARENA: u64 = 0;
static mut PREEMPTIONS: u64 = 0;
static mut SWITCHES: u64 = 0;

static mut OUTCOMES: [Outcome; MAX_PROCESSES] = [
    Outcome { pid: 0, value: 0, faulted: false },
    Outcome { pid: 0, value: 0, faulted: false },
    Outcome { pid: 0, value: 0, faulted: false },
    Outcome { pid: 0, value: 0, faulted: false },
    Outcome { pid: 0, value: 0, faulted: false },
    Outcome { pid: 0, value: 0, faulted: false },
    Outcome { pid: 0, value: 0, faulted: false },
    Outcome { pid: 0, value: 0, faulted: false },
];
static mut OUTCOME_COUNT: usize = 0;

global_asm!(
    r#"
    .text

    /*
     * Resumes a saved interrupt frame: %rdi points at it, and the epilogue in
     * `cpu::idt` pops it and `iretq`s. Never returns.
     */
    .global ofs_resume_frame
ofs_resume_frame:
    mov rsp, rdi
    jmp ofs_isr_return

    /*
     * Starts the scheduler.
     *
     * %rdi is the first process's frame. Everything the caller is using and that
     * survives a normal function call -- the stack pointer and the callee-saved
     * registers -- is kept in statics, because the last process to end comes back
     * here and the code that follows `ofs_sched_start` expects to find its own
     * state. Saving `%rsp` alone is not enough: the compiler is free to keep a
     * local in `%rbx` across the call, and the processes use that register for
     * their own purposes.
     */
    .global ofs_sched_start
ofs_sched_start:
    mov qword ptr [rip + SCHED_KERNEL_RSP], rsp
    mov qword ptr [rip + SCHED_KERNEL_RBX], rbx
    mov qword ptr [rip + SCHED_KERNEL_RBP], rbp
    mov qword ptr [rip + SCHED_KERNEL_R12], r12
    mov qword ptr [rip + SCHED_KERNEL_R13], r13
    mov qword ptr [rip + SCHED_KERNEL_R14], r14
    mov qword ptr [rip + SCHED_KERNEL_R15], r15
    mov rsp, rdi
    jmp ofs_isr_return

    /* Returns to the caller of `ofs_sched_start`. */
    .global ofs_sched_leave
ofs_sched_leave:
    mov rbx, qword ptr [rip + SCHED_KERNEL_RBX]
    mov rbp, qword ptr [rip + SCHED_KERNEL_RBP]
    mov r12, qword ptr [rip + SCHED_KERNEL_R12]
    mov r13, qword ptr [rip + SCHED_KERNEL_R13]
    mov r14, qword ptr [rip + SCHED_KERNEL_R14]
    mov r15, qword ptr [rip + SCHED_KERNEL_R15]
    mov rsp, qword ptr [rip + SCHED_KERNEL_RSP]
    ret

    .bss
    .align 8
SCHED_KERNEL_RSP:
    .quad 0
SCHED_KERNEL_RBX:
    .quad 0
SCHED_KERNEL_RBP:
    .quad 0
SCHED_KERNEL_R12:
    .quad 0
SCHED_KERNEL_R13:
    .quad 0
SCHED_KERNEL_R14:
    .quad 0
SCHED_KERNEL_R15:
    .quad 0
"#
);

extern "C" {
    fn ofs_resume_frame(frame: u64) -> !;
    fn ofs_sched_start(frame: u64) -> !;
    fn ofs_sched_leave() -> !;
}

fn processes() -> *mut Process {
    (&raw mut PROCESSES).cast::<Process>()
}

/// SAFETY: single CPU, and every caller runs with interrupts off or before the
/// scheduler starts, so no two of them can be inside the table at once.
unsafe fn process(index: usize) -> *mut Process {
    processes().add(index)
}

/// Allocates the shared kernel stack arena and reports it.
pub fn init() {
    let Some(arena) = frame::alloc_huge_zeroed() else {
        crate::panic::panic_now("cannot allocate the kernel stack arena");
    };
    // SAFETY: single-threaded bring-up.
    unsafe {
        ARENA = arena;
        NEXT_PID = 1;
        OUTCOME_COUNT = 0;
        PREEMPTIONS = 0;
        SWITCHES = 0;
        CURRENT = 0;
        RUNNING = false;
    }

    // The MSRs the syscall instruction uses are configured once; which stack the
    // stub lands on is per process and set on every switch.
    syscall::init();

    console::print("[ofs-kernel] sched: kernel stack arena at ");
    console::print_hex(paging::phys_to_virt(arena));
    console::print(", ");
    console::print_dec(KERNEL_STACK_SIZE / 1024);
    console::println(" KiB per process");
}

/// Top of the kernel stack belonging to table slot `index`.
fn kernel_top(index: usize) -> u64 {
    // SAFETY: single-threaded bring-up; `ARENA` is set by `init`.
    let base = unsafe { paging::phys_to_virt(ARENA) };
    base + (index as u64 + 1) * KERNEL_STACK_SIZE
}

/// Builds the frame a process's first entry to ring 3 returns through.
fn initial_frame(top: u64, entry: u64) -> u64 {
    let size = core::mem::size_of::<InterruptFrame>() as u64;
    let rsp = top - size;
    let frame = InterruptFrame::user_entry(entry, user::STACK_TOP, gdt::USER_CODE, gdt::USER_DATA);
    // SAFETY: `rsp` is inside this process's kernel stack, which nothing else
    // uses while the process is not running.
    unsafe {
        core::ptr::write(rsp as *mut InterruptFrame, frame);
    }
    rsp
}

/// Creates a process from a static image and returns its pid.
pub fn create(image: &[u8], poison: bool) -> Option<u64> {
    // Find a free slot. The scan is in table order, so slot reuse is predictable
    // and the self test can say which slot a pid landed in.
    let mut slot = None;
    for index in 0..MAX_PROCESSES {
        // SAFETY: single-threaded; `index` is in range.
        if unsafe { (*process(index)).state } == State::Free {
            slot = Some(index);
            break;
        }
    }
    let index = slot?;

    // The pid is taken before the image is loaded so the loader can name the
    // process in its own lines; a failed load gives it back, because a pid that
    // existed for a moment and then did not is a number a log reader would chase.
    // SAFETY: single-threaded.
    let pid = unsafe {
        let pid = NEXT_PID;
        NEXT_PID += 1;
        pid
    };

    let Some(mut space) = AddressSpace::new() else {
        // Nothing was used and nothing was logged, so the pid goes back too.
        // SAFETY: single-threaded, and nothing else has used this pid.
        unsafe { NEXT_PID -= 1 };
        return None;
    };
    let loaded = match user::elf::load(image, &mut space, pid, poison) {
        Ok(loaded) => loaded,
        Err(error) => {
            console::print("[ofs-kernel] sched: cannot load image for pid ");
            console::print_dec(pid);
            console::print(": ");
            console::println(error.message());
            space.destroy();
            // SAFETY: single-threaded, and nothing else has used this pid.
            unsafe { NEXT_PID -= 1 };
            return None;
        }
    };

    let Some(stack) = frame::alloc_huge_zeroed() else {
        space.destroy();
        // SAFETY: single-threaded, and nothing else has used this pid.
        unsafe { NEXT_PID -= 1 };
        return None;
    };
    space.map_window(2, stack, true, false);

    let top = kernel_top(index);
    let rsp = initial_frame(top, loaded.entry);

    // SAFETY: single-threaded; the slot was Free and `index` is in range.
    unsafe {
        let process = &mut *process(index);
        process.state = State::Ready;
        process.pid = pid;
        process.kernel_top = top;
        process.rsp = rsp;
        process.space = Some(space);
    }

    console::print("[ofs-kernel] sched: process ");
    console::print_dec(pid);
    console::print(" created in slot ");
    console::print_dec(index as u64);
    console::print(", ");
    console::print_dec(loaded.segments);
    console::print(" segment(s), entry ");
    console::print_hex(loaded.entry);
    console::println("");

    // SAFETY: the process was just created and holds an address space.
    let space = unsafe { (*process(index)).space.as_ref().unwrap() };
    console::print("[ofs-kernel] sched: pid ");
    console::print_dec(pid);
    console::print(": kernel stack ");
    console::print_hex(top);
    console::print(", address space ");
    console::print_hex(space.cr3());
    console::print(", window ");
    console::print_hex(user::CODE_BASE);
    console::println("");

    Some(pid)
}

/// Makes `index` the running process: its kernel stack becomes the one the CPU
/// switches to, and its address space becomes the loaded one.
fn prepare(index: usize) {
    // SAFETY: single-threaded; `index` is in range.
    unsafe {
        let process = &mut *process(index);
        process.state = State::Running;
        CURRENT = index;

        // Both paths into the kernel from ring 3 use this stack: the interrupt
        // gate through the TSS, and the syscall stub through its own global.
        gdt::set_kernel_stack(process.kernel_top);
        syscall::set_kernel_stack(process.kernel_top);
        if let Some(space) = process.space.as_ref() {
            space.activate();
        }
    }
}

/// The next ready process after `from`, wrapping, or `None` if `from` is the only
/// one. A dead process is never a candidate; that is why scanning is enough to
/// guarantee every ready process runs within one turn.
fn next_ready(from: usize) -> Option<usize> {
    for offset in 1..=MAX_PROCESSES {
        let index = (from + offset) % MAX_PROCESSES;
        // SAFETY: `index` is in range.
        if unsafe { (*process(index)).state } == State::Ready {
            return Some(index);
        }
    }
    None
}

/// Returns a dead process's frames. The caller must already have loaded a
/// different address space: freeing the tables that `%cr3` still points at is a
/// use-after-free the CPU performs for you.
fn reap(index: usize) {
    // SAFETY: single-threaded; `index` is in range.
    unsafe {
        let process = &mut *process(index);
        if process.state != State::Dead {
            return;
        }
        if let Some(space) = process.space.take() {
            space.destroy();
        }
        process.state = State::Free;
        process.pid = 0;
    }
}

fn record(pid: u64, value: u64, faulted: bool) {
    // SAFETY: single-threaded; there can be at most MAX_PROCESSES outcomes.
    unsafe {
        if OUTCOME_COUNT < MAX_PROCESSES {
            OUTCOMES[OUTCOME_COUNT] = Outcome {
                pid,
                value,
                faulted,
            };
            OUTCOME_COUNT += 1;
        }
    }
}

/// Called from the timer interrupt with the frame it interrupted.
///
/// Returns a stack to resume on: the same one when there is nothing to switch to,
/// and another process's when there is.
pub fn on_tick(frame: u64) -> Option<u64> {
    // SAFETY: called from the timer handler, single CPU, interrupts off.
    unsafe {
        if !RUNNING {
            return None;
        }
        let current = CURRENT;
        let next = next_ready(current)?;

        let running = &mut *process(current);
        running.state = State::Ready;
        running.rsp = frame;

        PREEMPTIONS += 1;
        SWITCHES += 1;
        prepare(next);
        Some((*process(next)).rsp)
    }
}

/// Ends the running process and switches away. Never returns.
///
/// `faulted` distinguishes a program that called `proc_exit` from one the CPU
/// killed, which the caller needs to tell a pass from a failure.
pub fn exit_current(value: u64, faulted: bool) -> ! {
    // SAFETY: single-threaded; `CURRENT` names a running process.
    let (pid, dying) = unsafe {
        let current = CURRENT;
        let process = &mut *process(current);
        process.state = State::Dead;
        let pid = process.pid;
        (pid, current)
    };
    record(pid, value, faulted);

    // SAFETY: as above.
    let next = next_ready(dying);

    match next {
        Some(index) => {
            // Load the next address space first, then free the one we are leaving.
            prepare(index);
            reap(dying);
            // SAFETY: the frame belongs to a process that is ready, and this call
            // does not return.
            unsafe {
                SWITCHES += 1;
                ofs_resume_frame((*process(index)).rsp)
            }
        }
        None => {
            // Nothing left. Return to the kernel through its own address space, so
            // the dying process's tables can be freed safely. Interrupts are still
            // off here, which is what `reap` needs; they are switched back on
            // before leaving, because the kernel code that called `run` was running
            // with them on and did not agree to give them up.
            unsafe {
                RUNNING = false;
                CURRENT = 0;
                paging::load_cr3(paging::kernel_pml4());
                reap(dying);
                crate::time::enable_interrupts();
                ofs_sched_leave()
            }
        }
    }
}

/// Called by the exception dispatcher when the fault came from ring 3. Ends only
/// the process that took it (`specs/scheduler.md` S15).
pub fn fault_current(vector: u64) -> ! {
    exit_current(vector, true)
}

/// The pid of the running process.
pub fn current_pid() -> u64 {
    // SAFETY: single-threaded.
    unsafe { (*process(CURRENT)).pid }
}

/// Runs processes until the last one ends.
///
/// Returns how many processes ran to completion; their outcomes are available
/// through [`outcomes`].
pub fn run() -> usize {
    let mut first = None;
    for index in 0..MAX_PROCESSES {
        // SAFETY: `index` is in range.
        if unsafe { (*process(index)).state } == State::Ready {
            first = Some(index);
            break;
        }
    }
    let Some(index) = first else {
        return 0;
    };

    // A tick must not be able to arrive between "this process is running" and
    // "this process's address space is loaded". `on_tick` would then see a
    // process in the `Running` state while the CPU is still in the kernel's
    // tables, pick a different one, and resume it in the wrong address space.
    // The path into ring 3 carries `RFLAGS.IF` in the fabricated frame, so
    // interrupts come back on by themselves at the `iretq`.
    //
    // SAFETY: single-threaded bring-up; the table is not touched concurrently.
    unsafe {
        crate::time::disable_interrupts();
        RUNNING = true;
        prepare(index);
        ofs_sched_start((*process(index)).rsp)
    }
}

/// Context switches made, and how many of them came from the timer.
///
/// The second number is the one that matters: a switch that happens because a
/// process called `proc_exit` proves nothing about preemption.
pub fn stats() -> (u64, u64) {
    // SAFETY: single-threaded.
    unsafe { (SWITCHES, PREEMPTIONS) }
}

/// The recorded outcomes, in the order the processes ended.
pub fn outcomes() -> &'static [Outcome] {
    // SAFETY: the array is written only by `record`, before this is called.
    unsafe { core::slice::from_raw_parts((&raw const OUTCOMES).cast::<Outcome>(), OUTCOME_COUNT) }
}

/// The self test: several processes, one of which must be killed by the CPU.
pub fn self_test() {
    console::println("[ofs-kernel] sched self test");
    init();

    let free_before = frame::stats().1;

    // Three well-behaved processes running the same image. Each one writes its own
    // pid into its data page, spins long enough to lose the CPU, and reads the page
    // back. With a shared window the read returns another process's pid.
    for count in 1..=3 {
        if create(user::INIT_IMAGE, true).is_none() {
            crate::panic::panic_now("cannot create a process");
        }
        console::print("[ofs-kernel] sched: ");
        console::print_dec(count);
        console::println(" of 3 test processes created");
    }

    // And one that executes a privileged instruction, which only the CPU can stop.
    if create(user::ROGUE_IMAGE, false).is_none() {
        crate::panic::panic_now("cannot create the rogue process");
    }

    run();

    // --- the results ------------------------------------------------------
    let outcomes = outcomes();
    let (switches, preemptions) = stats();

    console::print("[ofs-kernel] sched: ");
    console::print_dec(outcomes.len() as u64);
    console::println(" outcomes");

    if outcomes.len() != 4 {
        crate::panic::panic_now("not every process reported an outcome");
    }

    let mut exits = 0;
    let mut faults = 0;
    for outcome in outcomes {
        console::print("[ofs-kernel] sched: pid ");
        console::print_dec(outcome.pid);
        if outcome.faulted {
            console::print(" faulted, vector ");
            console::print_dec(outcome.value);
            faults += 1;
        } else {
            console::print(" exited with status ");
            console::print_dec(outcome.value);
            exits += 1;
        }
        console::println("");

        if !outcome.faulted && outcome.value != 0 {
            panic::panic_now("a user program reported a failed check");
        }
    }

    if exits != 3 {
        crate::panic::panic_now("the three well-behaved processes did not all exit");
    }
    if faults != 1 {
        crate::panic::panic_now("the rogue process was not stopped by the CPU");
    }

    // The pids must be distinct, or "pid" means nothing.
    for (index, outcome) in outcomes.iter().enumerate() {
        for other in outcomes.iter().skip(index + 1) {
            if outcome.pid == other.pid {
                crate::panic::panic_now("two processes reported the same pid");
            }
        }
    }

    console::print("[ofs-kernel] sched: ");
    console::print_dec(switches);
    console::print(" switches, ");
    console::print_dec(preemptions);
    console::println(" of them on the timer");

    if preemptions == 0 {
        // The whole point of the tick: a process that never asks for anything
        // still has to lose the CPU.
        crate::panic::panic_now("the timer never preempted a running process");
    }

    // --- the frames came back ---------------------------------------------
    let free_after = frame::stats().1;
    if free_after != free_before {
        console::print("[ofs-kernel] sched: frame count went from ");
        console::print_dec(free_before);
        console::print(" to ");
        console::print_dec(free_after);
        console::println("");
        crate::panic::panic_now("the scheduler leaked frames");
    }
    console::print("[ofs-kernel] sched: frames returned, ");
    console::print_dec(free_after);
    console::println(" free");
    console::println("[ofs-kernel] sched self test passed");
}
