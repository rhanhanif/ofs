//! Processes, threads, and the scheduler.
//!
//! The table holds *contexts*: something with a kernel stack and a saved interrupt
//! frame that the scheduler can run. A context also has a group, which is the slot
//! of the process that owns the address space, the handles and the pid. For a
//! process the group is its own slot; for a thread it is the process's, which is
//! what makes a thread a context that owns a stack and nothing else
//! (`specs/threads.md` §3).
//!
//! The scheduler is round-robin over a fixed table and runs at the timer tick,
//! which is where a program that never asks for anything loses the CPU. It does not
//! care whether the context it picks is a process or a thread: the only thing that
//! differs is which address space is loaded, and that is looked up through the
//! group.
//!
//! The switch is the same operation as the return from an interrupt. Every process
//! that is not running has an interrupt frame sitting on its own kernel stack; the
//! scheduler picks the next one, loads its `%cr3`, and returns its saved stack
//! pointer to the assembly epilogue, which pops the frame and `iretq`s. There is
//! exactly one way back into a process, so there is exactly one layout to get
//! right.
//!
//! The one exception is a process that blocked inside a syscall. It has no
//! interrupt frame — it has a *kernel* stack with a call in progress — so it is
//! resumed by popping the callee-saved registers that `ofs_switch` saved and
//! returning into the function that blocked. That is still one layout per kind,
//! and the two kinds never mix: a process is entered through the frame it will
//! return from.
//!
//! Requirements: `specs/scheduler.md`, `specs/process-lifecycle.md`.

use core::arch::global_asm;

use crate::console;
use crate::fs::{OpenFile, MAX_HANDLES};
use crate::cpu::gdt;
use crate::cpu::percpu::KERNEL_LOCK;
use crate::cpu::idt::InterruptFrame;
use crate::mem::address_space::{
    AddressSpace, MapError, Page,
};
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

/// `-ENOMEM` (`specs/syscall-ofs.md` §6), as the value `%rax` has to carry.
const ENOMEM: u64 = -5i64 as u64;
/// `-EINVAL` (`specs/syscall-ofs.md` §6): an argument list this slice cannot copy.
const EINVAL: u64 = -11i64 as u64;
/// `-ESRCH` (`specs/syscall-ofs.md` §6): a tid that is not a thread of the caller's
/// process.
const ESRCH: u64 = -20i64 as u64;

/// `cpu` value for a context that is not running anywhere (`specs/smp.md` M4).
/// One byte, because `MAX_CPUS` is eight and a context's owner has to fit beside
/// its state in the table.
const NONE_CPU: u8 = 0xFF;

/// How a process is entered. A process that was preempted or has never run has an
/// interrupt frame; a process that blocked inside a syscall has a kernel
/// continuation instead (`specs/process-lifecycle.md` L16).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Resume {
    Frame,
    Kernel,
}

impl Resume {
    /// The value the assembly switch reads: non-zero means "kernel continuation".
    fn code(self) -> u64 {
        match self {
            Resume::Frame => 0,
            Resume::Kernel => 1,
        }
    }
}

/// What a blocked process is waiting for (`specs/process-lifecycle.md` L10,
/// `specs/tty.md` T4).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum WaitFor {
    /// A child, or any child when the pid is zero, to end.
    Child(u64),
    /// A character to appear in the console's input ring. The wake is the timer's
    /// job (`specs/tty.md` T5): the keyboard handler's is to take the byte.
    Input,
    /// A pipe's state to change: room for a writer, or bytes for a reader, or one
    /// end to close. The wake is a process's job, because nothing else can change a
    /// pipe (`specs/pipe.md` P14).
    Pipe,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Free,
    Ready,
    Running,
    /// Blocked, and `wait` says on what.
    Waiting,
    /// Ended, and the scheduler has not finished leaving its stack yet.
    Dead,
    /// Ended, frames returned, pid and status waiting to be collected.
    Zombie,
}

/// One signal's disposition, in the layout x86_64 Linux's `rt_sigaction` carries in its
/// `struct sigaction` (`specs/signals.md` §3): the handler, the flags, the restorer trampoline
/// the handler returns through, and the mask that joins the blocked set while it runs.
#[derive(Clone, Copy)]
pub struct SigAction {
    pub handler: u64,
    pub flags: u64,
    pub restorer: u64,
    pub mask: u64,
}

impl SigAction {
    /// Linux's `SIG_DFL`: terminate, or ignore for the default-ignore signals.
    pub const DEFAULT: Self = Self { handler: 0, flags: 0, restorer: 0, mask: 0 };
}

struct Process {
    state: State,
    /// The CPU running this context, or [`NONE_CPU`] when it is not running.
    /// Written only under the kernel lock; two CPUs that both chose this slot
    /// would see the first one's value and the second must refuse
    /// (`specs/smp.md` M4).
    cpu: u8,
    /// The process's pid, or 0 for a thread that is not the leader.
    pid: u64,
    /// This context's own identifier. Equal to `pid` for a process, and the tid a
    /// thread was created with for a thread (`specs/threads.md` T18, T4).
    tid: u64,
    /// Slot of the context that owns the address space and the handles: this slot
    /// for a process, the creator's for a thread (`specs/threads.md` §3).
    group: u8,
    /// The process that forked this one, or 0 when the kernel created it. A
    /// process with no parent is freed the moment it ends; one with a parent
    /// stays collectable until the parent waits (`specs/process-lifecycle.md` L11).
    parent: u64,
    /// What `proc_exit` was called with, or the faulting vector.
    exit_value: u64,
    exit_faulted: bool,
    /// What this process is blocked on while it is in `Waiting`.
    wait: WaitFor,
    /// How to resume it, and where.
    resume: Resume,
    /// `None` once the process has been reaped.
    space: Option<AddressSpace>,
    /// Top of this process's kernel stack, which is what `TSS.rsp0` gets.
    kernel_top: u64,
    /// Saved interrupt frame, or saved kernel continuation, while not running.
    rsp: u64,
    /// Ring-3 stack pointer of the syscall this context is blocked in. It lives
    /// here as well as in the per-CPU block because a context may be resumed on a
    /// different CPU than the one it blocked on (`specs/smp.md` M3).
    user_rsp: u64,
    /// This process's open files. The handle owns the offset, the entry owns the
    /// bytes, so `fork` copies the table and both processes keep reading where they
    /// were (`specs/ramfs.md` F7).
    handles: [OpenFile; MAX_HANDLES],
    /// Whether the first block on input has been printed. A shell blocks for every
    /// character it reads, and a log line per keystroke buries the transcript that
    /// line is meant to sit beside; the counter is the per-block evidence
    /// (`specs/tty.md` T4).
    blocked_reported: bool,
    /// The application this process belongs to, as an index into the store's table, or 0 for
    /// a program that is not an installed application (`specs/sandbox.md` §4). It is set by
    /// `exec` and inherited by `fork`, because a child runs the same program as its parent
    /// until it execs something else.
    app: u8,
    /// Where this process's heap ends: the program break of `brk`, page-aligned
    /// (`specs/linux-abi.md` §3). It starts at the data segment's end and grows towards the
    /// stack, which is the only direction a heap has.
    brk: u64,
    /// The three things `_start` sets up before it calls `main` (`specs/linux-abi.md` §3,
    /// startup group): the thread-local base in `IA32_FS_BASE`, the address the kernel writes
    /// when this thread exits, and the robust futex list's head. They are kept per process
    /// because that is what a program expects of them, and the FS base is also written to the
    /// MSR when the process is switched in.
    fs_base: u64,
    tid_address: u64,
    robust_list: u64,
    robust_length: u64,
    /// Which ABI this process speaks: 0 for this kernel's own numbers, 1 for Linux's
    /// (`specs/linux-abi.md` §2 rule 1 — one personality, for the process's lifetime, and only
    /// `execve` may change it).
    personality: u8,
    /// Signal dispositions, indexed by signal number minus one (`specs/signals.md` §2).
    sig_actions: [SigAction; 64],
    /// Signals blocked for this context; per thread, like Linux's mask.
    sig_mask: u64,
    /// Signals pending for this context alone, which is what `tgkill` marks.
    sig_pending: u64,
    /// Signals pending for the whole process, which is what `kill` marks. Read through the
    /// group leader, so every thread sees the same bit.
    sig_group_pending: u64,
}

impl Process {
    const EMPTY: Self = Self {
        state: State::Free,
        cpu: NONE_CPU,
        pid: 0,
        tid: 0,
        group: 0,
        parent: 0,
        exit_value: 0,
        exit_faulted: false,
        wait: WaitFor::Child(0),
        resume: Resume::Frame,
        space: None,
        kernel_top: 0,
        rsp: 0,
        user_rsp: 0,
        handles: [OpenFile::EMPTY; MAX_HANDLES],
        blocked_reported: false,
        app: 0,
        brk: 0,
        fs_base: 0,
        tid_address: 0,
        robust_list: 0,
        robust_length: 0,
        personality: 0,
        sig_actions: [SigAction::DEFAULT; 64],
        sig_mask: 0,
        sig_pending: 0,
        sig_group_pending: 0,
    };
}

/// One process's final state, kept after the slot is reused.
#[derive(Clone, Copy)]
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


/// True between the first `run` and the last process ending. A tick that arrives
/// while it is false is an ordinary tick during bring-up, not a missed switch.
///
/// Atomic, not a plain flag: it is written immediately before a wait loop that
/// halts, and a store the compiler is free to sink past that loop is a storm of
/// switches taken out of a process that has already ended (`specs/tty.md` T4).

static mut NEXT_PID: u64 = 1;
/// Physical frame holding every process's kernel stack, divided into slots.
static mut ARENA: u64 = 0;
static mut PREEMPTIONS: u64 = 0;
static mut SWITCHES: u64 = 0;
/// How many times a process gave up the CPU inside a syscall. A `proc_wait` that
/// never blocked would leave this at zero, so it is the counter that proves the
/// parent actually waited instead of spinning (`specs/process-lifecycle.md` L10).
static mut BLOCKS: u64 = 0;
/// Times a process blocked on input was made runnable again. The character is the
/// interrupt's evidence; this counter is the scheduler's (`specs/tty.md` T5).
static mut WAKES: u64 = 0;
/// Forks that produced a child.
static mut FORKS: u64 = 0;
/// Execs that replaced an image, and `proc_exec` calls that were made at all.
///
/// The attempt is counted where the call enters the kernel, not where the image
/// would be replaced: most of the ways `exec` fails -- an unknown name, an
/// unreadable argument, too many of them -- are decided before the scheduler is
/// reached, and a counter that only saw the failures past that point would report a
/// call that never happened.
static mut EXECS: u64 = 0;
static mut EXEC_ATTEMPTS: u64 = 0;
/// Threads created, threads that ended, yields that had somewhere to go, and the
/// ones that switched.
///
/// The yields come in a pair because either one alone proves nothing: a call that
/// returned at once and a call that switched and came back look identical from ring
/// 3, so the kernel counts the switches a yield actually made. `YIELDS` counts the
/// calls that found a ready context to give the CPU to, which is the only kind the
/// two numbers can be compared on (`specs/threads.md` T13, T18).
static mut THREADS_CREATED: u64 = 0;
static mut THREADS_ENDED: u64 = 0;
static mut YIELDS: u64 = 0;
static mut YIELD_SWITCHES: u64 = 0;
/// How many pages a fork shared and how many a fault had to copy or fill
/// (`specs/cow.md` D5). The counts are the assertion the log line carries: a fork
/// that copied nothing shares pages, and a fault that served nothing would leave
/// the program dead.
static mut COW_SHARED: u64 = 0;
static mut COW_COPIED: u64 = 0;
static mut COW_FILLED: u64 = 0;
/// Mappings created and removed through `mem_map`/`mem_unmap`, so a test can say
/// how many of them happened instead of trusting the program's own arithmetic.
static mut MAPS: u64 = 0;
static mut UNMAPS: u64 = 0;
/// Frames the last fork took, which must all be page tables (`specs/cow.md` C2).
static mut FORK_FRAMES: u64 = 0;

/// Contexts retired since boot, whichever CPU retired them.
///
/// `run` reports the difference across its own call, so a caller that runs a batch
/// of processes gets the count for that batch and not the boot's total. With more
/// than one CPU the number has to be global: a context may end on an application
/// processor, and the boot CPU's loop is what waits for the last one.
static mut FINISHED: u64 = 0;

/// The frame `exec` enters a new image through.
///
/// Not on the process's own kernel stack, where every other entry frame lives: the
/// caller *is* that process, and the top of its kernel stack is the frame the
/// syscall that reached `exec` is still running on (`specs/exec.md` E10). One per
/// CPU because the lock is released before `iretq` and another CPU may enter
/// `exec` while this one is still popping its frame (`specs/smp.md` M5).
static mut EXEC_FRAMES: [InterruptFrame; crate::cpu::percpu::MAX_CPUS] =
    [InterruptFrame::ZERO; crate::cpu::percpu::MAX_CPUS];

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

/// The most recent process that ended, kept after the array is full.
///
/// The array holds one record per slot, because that is how many processes can be
/// in the table together. A loop that ends a thousand of them fills it in the first
/// moment and then stops recording, and the process it can no longer describe is
/// every one after that -- including the last one, which is the only process the
/// stress run has a question about (`specs/resilience.md` R12).
static mut LAST_OUTCOME: Outcome = Outcome {
    pid: 0,
    value: 0,
    faulted: false,
};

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
     * Enters a context on this CPU, and returns when that context ends.
     *
     * %rdi is the context's saved stack pointer and %rsi says how to read it:
     * zero is an interrupt frame, which `ofs_isr_return` pops and `iretq`s, and
     * anything else is a kernel continuation saved by `ofs_switch`, which is
     * popped here.
     *
     * Everything the caller is using and that survives a normal function call --
     * the stack pointer and the callee-saved registers -- is kept in this CPU's
     * block, because `ofs_sched_leave` comes back here and the code that follows
     * the call expects to find its own state. Saving `%rsp` alone is not enough:
     * the compiler is free to keep a local in `%rbx` across the call, and the
     * contexts use that register for their own purposes.
     *
     * One entry point and not two, because the return address `ofs_sched_leave`
     * pops is this instruction's. A second call site whose callee never returned
     * (`-> !`) would leave the compiler no code to come back to, and the restore
     * would land in whatever the linker put next (`specs/smp.md` M15).
     *
     * The block is reached through `%gs`, not through a label: every CPU runs this
     * same code, and a static would make the second CPU overwrite the first one's
     * frame.
     */
    .global ofs_sched_enter
ofs_sched_enter:
    mov qword ptr gs:[{K_RSP_OFFSET}], rsp
    mov qword ptr gs:[{K_RBX_OFFSET}], rbx
    mov qword ptr gs:[{K_RBP_OFFSET}], rbp
    mov qword ptr gs:[{K_R12_OFFSET}], r12
    mov qword ptr gs:[{K_R13_OFFSET}], r13
    mov qword ptr gs:[{K_R14_OFFSET}], r14
    mov qword ptr gs:[{K_R15_OFFSET}], r15
    mov rsp, rdi
    test rsi, rsi
    jz 1f
    pop r15
    pop r14
    pop r13
    pop r12
    pop rbx
    pop rbp
    ret
1:
    jmp ofs_isr_return

    /* Returns to the caller of `ofs_sched_enter` on this CPU. */
    .global ofs_sched_leave
ofs_sched_leave:
    mov rbx, qword ptr gs:[{K_RBX_OFFSET}]
    mov rbp, qword ptr gs:[{K_RBP_OFFSET}]
    mov r12, qword ptr gs:[{K_R12_OFFSET}]
    mov r13, qword ptr gs:[{K_R13_OFFSET}]
    mov r14, qword ptr gs:[{K_R14_OFFSET}]
    mov r15, qword ptr gs:[{K_R15_OFFSET}]
    mov rsp, qword ptr gs:[{K_RSP_OFFSET}]
    ret

    /*
     * Saves the current kernel continuation into `*%rdi`, releases the kernel
     * lock, then enters another process. `%rsi` is the stack to enter and `%rdx`
     * says how: zero means an interrupt frame, which is handed to
     * `ofs_isr_return`, and anything else means a kernel continuation, which is
     * popped here.
     *
     * The call returns only when this process is resumed: someone else's
     * `ofs_resume_kernel` pops this image and `ret`s to the instruction after
     * this call. On the first pass that instruction never runs, because control
     * has already left for the next process.
     *
     * The lock goes *after* the store and *before* the entry, which is the order
     * `ofs_park` uses and for the same reason: the caller has already said this
     * context is `Ready`, so another CPU may pick it up the moment the lock is
     * free. Releasing before the store would let that CPU resume the stack
     * pointer this context parked with *last* time -- a continuation that was
     * already consumed -- while this CPU overwrites it, and two CPUs would then
     * run the same kernel stack (`specs/smp.md` M4, M8).
     *
     * `%r12` and `%r13` are free once the image is written: the values this
     * context needs back are in the image, and what is popped below is the next
     * context's.
     *
     * The image below the return address is the six callee-saved registers,
     * pushed and popped in one order in this file and nowhere else.
     */
    .global ofs_switch
ofs_switch:
    push rbp
    push rbx
    push r12
    push r13
    push r14
    push r15
    mov qword ptr [rdi], rsp
    mov r12, rsi
    mov r13, rdx
    sub rsp, 8
    call ofs_park_release
    add rsp, 8
    mov rsp, r12
    test r13, r13
    jz 2f
    pop r15
    pop r14
    pop r13
    pop r12
    pop rbx
    pop rbp
    ret
2:
    jmp ofs_isr_return

    /* Enters a kernel continuation saved by `ofs_switch` or `ofs_park`. Never
     * returns to its caller; this ret lands in the resumed context.
     */
    .global ofs_resume_kernel
ofs_resume_kernel:
    mov rsp, rdi
    pop r15
    pop r14
    pop r13
    pop r12
    pop rbx
    pop rbp
    ret

    /*
     * Parks the current kernel continuation: saves the same image `ofs_switch`
     * saves, stores its stack pointer in `*%rdi` while the kernel lock is still
     * held, releases the lock, and returns to this CPU's scheduler loop.
     *
     * The context is not entering another one: the loop's own continuation,
     * saved by `ofs_sched_enter` in the per-CPU block, is restored. A wake on
     * another CPU may pick this context the moment the lock is released, which
     * is why the stack pointer is stored before the release and not after it
     * (`specs/smp.md` M4, M8).
     */
    .global ofs_park
ofs_park:
    push rbp
    push rbx
    push r12
    push r13
    push r14
    push r15
    mov qword ptr [rdi], rsp
    sub rsp, 8
    call ofs_park_release
    add rsp, 8
    jmp ofs_sched_leave
"#,
    K_RSP_OFFSET = const crate::cpu::percpu::K_RSP_OFFSET,
    K_RBX_OFFSET = const crate::cpu::percpu::K_RBX_OFFSET,
    K_RBP_OFFSET = const crate::cpu::percpu::K_RBP_OFFSET,
    K_R12_OFFSET = const crate::cpu::percpu::K_R12_OFFSET,
    K_R13_OFFSET = const crate::cpu::percpu::K_R13_OFFSET,
    K_R14_OFFSET = const crate::cpu::percpu::K_R14_OFFSET,
    K_R15_OFFSET = const crate::cpu::percpu::K_R15_OFFSET,
);

extern "C" {
    fn ofs_resume_frame(frame: u64) -> !;
    /// Enters a context on this CPU and returns when it ends. Comes back on the
    /// same CPU, when [`ofs_sched_leave`] restores the continuation it saved —
    /// which is why this is not declared `-> !` even though the usual path out of
    /// a context is a switch to another one (`specs/smp.md` M15).
    fn ofs_sched_enter(rsp: u64, kind: u64);
    fn ofs_sched_leave();
    /// Saves the current kernel continuation and enters another process. Returns
    /// only when this process is resumed.
    fn ofs_switch(save: *mut u64, next: u64, kind: u64);
    fn ofs_resume_kernel(rsp: u64) -> !;
    /// Saves the current kernel continuation into `*save`, releases the lock and
    /// returns to the scheduler loop. Returns here when the context is resumed.
    fn ofs_park(save: *mut u64);
}

/// Releases the kernel lock from `ofs_park`, after the context's stack pointer is
/// stored and before the loop runs again.
#[no_mangle]
extern "C" fn ofs_park_release() {
    KERNEL_LOCK.leave();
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
        BLOCKS = 0;
        WAKES = 0;
        FORKS = 0;
        EXECS = 0;
        EXEC_ATTEMPTS = 0;
        THREADS_CREATED = 0;
        THREADS_ENDED = 0;
        YIELDS = 0;
        YIELD_SWITCHES = 0;
        crate::cpu::percpu::set_current(0);
        crate::cpu::percpu::set_running(false);
    }

    // The MSRs the syscall instruction uses are configured once; which stack the
    // stub lands on is per process and set on every switch.
    syscall::init();

    // Where the boot CPU halts while it waits for work. An application processor
    // sets its own as it comes up, before its scheduler loop can wait for anything.
    init_idle_stack();

    console::print("[ofs-kernel] sched: kernel stack arena at ");
    console::print_hex(paging::phys_to_virt(arena));
    console::print(", ");
    console::print_dec(KERNEL_STACK_SIZE / 1024);
    console::println(" KiB per context");
}

/// Top of the kernel stack belonging to table slot `index`.
fn kernel_top(index: usize) -> u64 {
    // SAFETY: single-threaded bring-up; `ARENA` is set by `init`.
    let base = unsafe { paging::phys_to_virt(ARENA) };
    base + (index as u64 + 1) * KERNEL_STACK_SIZE
}

/// Builds the frame a new context's first entry to ring 3 returns through.
///
/// One constructor for both kinds: a process starts at the top of the stack window
/// with no argument, and a thread starts wherever its creator said with the
/// argument in `%rdi`. A thread therefore has exactly one documented register file,
/// rather than an entry path of its own that could disagree with `exec`'s
/// (`specs/threads.md` T6).
fn entry_frame(top: u64, entry: u64, stack: u64, argument: u64) -> u64 {
    let size = core::mem::size_of::<InterruptFrame>() as u64;
    let rsp = top - size;
    let mut frame = InterruptFrame::user_entry(entry, stack, gdt::USER_CODE, gdt::USER_DATA);
    frame.rdi = argument;
    // SAFETY: `rsp` is inside this slot's kernel stack, which nothing else uses
    // while the context is not running.
    unsafe {
        core::ptr::write(rsp as *mut InterruptFrame, frame);
    }
    rsp
}

/// Creates a process from a static image and returns its pid.
///
/// The table is shared with the other CPUs, and this is the one entry point that
/// does not arrive from a syscall: a self test calls it directly, with the
/// application processors already online and looking for work. Without the lock an
/// AP could find the slot between the state that makes it runnable and the stack
/// pointer and address space that make it runnable *correctly*, and enter a context
/// whose fields were still half written (`specs/smp.md` M4).
pub fn create(image: &[u8], poison: bool) -> Option<u64> {
    KERNEL_LOCK.enter();
    let created = create_locked(image, poison, 0);
    KERNEL_LOCK.leave();
    created
}

/// Creates a process that speaks Linux's numbers (`specs/linux-abi.md` §2).
///
/// A program that arrives through `exec` gets this personality from its path; a self test
/// created directly by the kernel has no path to decide it, so the harness says so here.
pub fn create_linux(image: &[u8], poison: bool) -> Option<u64> {
    KERNEL_LOCK.enter();
    let created = create_locked(image, poison, 1);
    KERNEL_LOCK.leave();
    created
}

/// [`create`], with the kernel lock already held.
fn create_locked(image: &[u8], poison: bool, personality: u8) -> Option<u64> {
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

    // D1: the stack is a promise, not a frame. A program touches the few pages at
    // the top of it, and the pages it never touches cost nothing at all
    // (`specs/cow.md` D1, `specs/vma.md` §3.3).
    if space.promise_stack().is_none() {
        console::println("[ofs-kernel] sched: cannot promise the stack");
        space.destroy();
        // SAFETY: single-threaded, and nothing else has used this pid.
        unsafe { NEXT_PID -= 1 };
        return None;
    }

    let top = kernel_top(index);
    let rsp = entry_frame(top, loaded.entry, user::STACK_TOP, 0);

    // SAFETY: single-threaded; the slot was Free and `index` is in range.
    unsafe {
        let process = &mut *process(index);
        process.state = State::Ready;
        broadcast_wake();
        process.cpu = NONE_CPU;
        process.pid = pid;
        // The leader's tid is its pid, and its group is itself: an identifier is
        // taken from one counter, so a live context never shares one with another
        // (`specs/threads.md` §3).
        process.tid = pid;
        process.group = index as u8;
        process.parent = 0;
        process.exit_value = 0;
        process.exit_faulted = false;
        process.wait = WaitFor::Child(0);
        process.resume = Resume::Frame;
        process.kernel_top = top;
        process.rsp = rsp;
        process.handles = [OpenFile::EMPTY; MAX_HANDLES];
        process.blocked_reported = false;
        // Every per-process fact is reset here, not only the fields a fresh slot happened to
        // need: a slot reused after an `exec` or a Linux program once carried another
        // process's break, thread pointer and disposition, and a new process that inherited
        // them would be a process with somebody else's memory map.
        process.user_rsp = 0;
        process.app = 0;
        process.brk = 0;
        process.fs_base = 0;
        process.tid_address = 0;
        process.robust_list = 0;
        process.robust_length = 0;
        process.personality = personality;
        process.sig_actions = [SigAction::DEFAULT; 64];
        process.sig_mask = 0;
        process.sig_pending = 0;
        process.sig_group_pending = 0;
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
///
/// The caller holds the kernel lock, so "this context is not running anywhere
/// else" is a fact that holds from the read to the write. That check is the one
/// invariant the whole model rests on: two CPUs in the same context would share a
/// kernel stack, and the second one to take an interrupt would write over the
/// first one's frame (`specs/smp.md` M4).
fn prepare(index: usize) {
    // SAFETY: called with the kernel lock held, so no other CPU is in the table.
    unsafe {
        let (top, group) = {
            let cpu = crate::cpu::percpu::this();
            let process = &mut *process(index);
            if process.state == State::Running || process.cpu != NONE_CPU {
                panic::panic_now("a context is already running on another CPU");
            }
            if process.state != State::Ready {
                panic::panic_now("the scheduler picked a context that was not ready");
            }
            process.state = State::Running;
            process.cpu = cpu as u8;
            crate::cpu::percpu::set_current(index);
            crate::cpu::percpu::count_context(index);
            (process.kernel_top, process.group as usize)
        };

        // Both paths into the kernel from ring 3 use this stack: the interrupt
        // gate through the TSS, and the syscall stub through its own global. It is
        // per context, so a thread's syscall cannot land on another thread's
        // stack (`specs/threads.md` T7).
        gdt::set_kernel_stack(top);
        syscall::set_kernel_stack(top);

        // Same reason as the kernel stack: the ring-3 stack of a syscall in
        // flight is per CPU, and the context that is about to run may have
        // blocked on a different one (`specs/smp.md` M3). For a context entered
        // through an interrupt frame this is unused -- the frame carries `%rsp` --
        // and writing it costs one store.
        crate::cpu::percpu::set_user_rsp((*process(index)).user_rsp);

        // The address space belongs to the group, not to the context: a thread
        // shares the one its process built, and the only thing the switch has to
        // decide is which table to load (`T1`).
        if let Some(space) = (*process(group)).space.as_ref() {
            space.activate();
        }

        // The stack pointer about to be entered must lie in this slot's own kernel
        // stack, because that is where every path that saves one saves it: the
        // interrupt frame at the top (`entry_frame`), the continuation a blocking
        // call parks (`ofs_park`), the continuation a yield switches away from
        // (`ofs_switch`). A slot resumed on another slot's stack would run one
        // context's continuation under another one's identity, which is the kind of
        // mistake that shows up as a fault in an unrelated function.
        let rsp = (*process(index)).rsp;
        let top = kernel_top(index);
        let base = top - KERNEL_STACK_SIZE;
        if rsp < base || rsp >= top {
            console::print("[ofs-kernel] sched: resume slot ");
            console::print_dec(index as u64);
            console::print(" at ");
            console::print_hex(rsp);
            console::print(", its stack is ");
            console::print_hex(base);
            console::print("..");
            console::print_hex(top);
            console::println("");
            panic::panic_now("a context was resumed on a stack that is not its own");
        }
    }
}

/// The next ready process after `from`, wrapping, or `None` if `from` is the only
/// one. A dead process is never a candidate; that is why scanning is enough to
/// guarantee every ready process runs within one turn.
///
/// Only `Ready` counts. A context that is `Running` on another CPU is not
/// available, and the state is the whole of the answer: the CPU that took it
/// changed the state under the lock before it left the kernel (`specs/smp.md` M4).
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

/// Any process that is ready, scanning from slot 0.
///
/// This is what a CPU with nothing of its own to run looks for. It is a scan, not
/// a queue: the table is eight slots, and a scan cannot leak a slot the way a
/// queue can if a context is woken twice.
fn pick_ready() -> Option<usize> {
    for index in 0..MAX_PROCESSES {
        // SAFETY: `index` is in range.
        if unsafe { (*process(index)).state } == State::Ready {
            return Some(index);
        }
    }
    None
}

/// What the whole machine has: the counts a CPU with nothing to run needs to tell
/// "someone else is working" from "everything is stuck".
///
/// Read under the kernel lock, so it is one instant and not eight (`specs/smp.md`
/// M16).
#[derive(Clone, Copy, Default)]
struct Machine {
    ready: u32,
    running: u32,
    waiting: u32,
    /// Waiting for input specifically, which the keyboard can end without any
    /// other context running.
    waiting_input: u32,
}

fn machine_scan() -> Machine {
    let mut machine = Machine::default();
    for index in 0..MAX_PROCESSES {
        // SAFETY: `index` is in range.
        let process = unsafe { &*process(index) };
        match process.state {
            State::Ready => machine.ready += 1,
            State::Running => machine.running += 1,
            State::Waiting => {
                machine.waiting += 1;
                if process.wait == WaitFor::Input {
                    machine.waiting_input += 1;
                }
            }
            State::Free | State::Dead | State::Zombie => {}
        }
    }
    machine
}

impl Machine {
    /// Nothing is left to run and nothing is waiting: every process has ended.
    fn finished(&self) -> bool {
        self.ready == 0 && self.running == 0 && self.waiting == 0
    }
}

/// What is left of a slot once the context that was running on it has gone.
///
/// A thread that ended on its own retires only its own slot. A process retires an
/// identity as well: the leader's slot holds the pid, the address space and the
/// exit status, and it has to be finalized even when the context that ended was a
/// thread that faulted (`specs/threads.md` T8–T10).
#[derive(Clone, Copy)]
enum Retire {
    /// This context only; the process goes on.
    Thread,
    /// The whole process; `leader` is the slot that holds its identity.
    Process { leader: usize },
}

/// Slots this CPU has ended but not yet returned to the pool.
///
/// A context ends on its own kernel stack: `leave` marks it dead and calls
/// `finish`, and only then does the CPU step off that stack, through
/// `ofs_sched_leave`. Returning the slot to the pool before that step would let
/// another CPU create a context in it whose frames are pushed over the ones the
/// dying context is still standing on -- its `ret` would read whatever the new
/// context wrote there, and a zero written over the return address is a jump to
/// address zero (`specs/resilience.md` §5.3).
///
/// So the release is deferred to the scheduler loop, which runs on this CPU's own
/// stack: by the time it takes the lock, the dying stack is free to be reused.
static mut PENDING_RELEASE: [[u8; MAX_PROCESSES]; crate::cpu::percpu::MAX_CPUS] =
    [[0; MAX_PROCESSES]; crate::cpu::percpu::MAX_CPUS];
static mut PENDING_COUNT: [u8; crate::cpu::percpu::MAX_CPUS] =
    [0; crate::cpu::percpu::MAX_CPUS];

/// Hands a slot back to the pool from the loop, never from the context standing
/// on it.
///
/// Called with the kernel lock held, and only by the CPU that ended the context.
fn defer_release(index: usize) {
    // SAFETY: the lock is held, and this CPU is the only writer of its own row.
    unsafe {
        // The slot stops being runnable here, not when the loop returns it. A
        // thread of a process that is ending is retirable while it is `Ready`, and
        // `Ready` is exactly what `pick_ready` looks for: leaving the state alone
        // would let another CPU start a context whose address space has just been
        // destroyed, in a slot this CPU is about to hand to somebody else
        // (`specs/resilience.md` §5.4).
        let process = &mut *process(index);
        process.state = State::Dead;
        process.cpu = NONE_CPU;

        let cpu = crate::cpu::percpu::this() as usize;
        let count = PENDING_COUNT[cpu] as usize;
        if count >= MAX_PROCESSES {
            crate::panic::panic_now("more contexts ended at once than the table holds");
        }
        PENDING_RELEASE[cpu][count] = index as u8;
        PENDING_COUNT[cpu] = (count + 1) as u8;
    }
}

/// Returns every slot this CPU ended to the pool.
///
/// Called from the scheduler loop with the kernel lock held. The loop runs on its
/// own stack, so every context that was standing on one of these slots has
/// already left it.
fn release_pending() {
    let count;
    // SAFETY: the lock is held, and this CPU is the only writer of its own row.
    unsafe {
        let cpu = crate::cpu::percpu::this() as usize;
        count = PENDING_COUNT[cpu];
        for slot in 0..count as usize {
            let index = PENDING_RELEASE[cpu][slot] as usize;
            (*process(index)).release();
        }
        PENDING_COUNT[cpu] = 0;
    }
    // A slot that has just become `Free` is exactly what a CPU parked on "has
    // everything ended" is waiting for, and the release happens on the CPU that
    // ended the context, not the one that asked. Broadcasting here is what closes
    // that: `finish` runs while the slot is still `Dead`, so a wake sent from there
    // reaches a CPU that looks, sees the slot still in use, and parks again.
    if count > 0 {
        broadcast_wake();
    }
}

impl Process {
    /// Returns the slot to the pool, holding nothing of the context that used it.
    ///
    /// The kernel stack is not freed, because it was never allocated per context:
    /// the arena holds one for every slot for the whole run, and a slot that comes
    /// back is a stack the next `entry_frame` writes from the top again.
    fn release(&mut self) {
        // A slot belongs to no CPU once the CPU has stepped off its stack. Anything
        // else means the stack under a running context is about to be handed to
        // another one (`specs/resilience.md` §5.3).
        if self.cpu != NONE_CPU {
            crate::panic::panic_now("a slot was returned while a CPU was still standing on it");
        }
        self.state = State::Free;
        self.cpu = NONE_CPU;
        self.pid = 0;
        self.tid = 0;
        self.group = 0;
        self.parent = 0;
        self.exit_value = 0;
        self.exit_faulted = false;
        self.wait = WaitFor::Child(0);
        self.resume = Resume::Frame;
        self.rsp = 0;
        self.user_rsp = 0;
        self.handles = [OpenFile::EMPTY; MAX_HANDLES];
        self.blocked_reported = false;
        self.app = 0;
        self.brk = 0;
        self.fs_base = 0;
        self.tid_address = 0;
        self.robust_list = 0;
        self.robust_length = 0;
        self.personality = 0;
        self.sig_actions = [SigAction::DEFAULT; 64];
        self.sig_mask = 0;
        self.sig_pending = 0;
        self.sig_group_pending = 0;
    }
}

/// Finishes a context, after the CPU has left it.
///
/// The caller must already have loaded a different address space: freeing the
/// tables that `%cr3` still points at is a use-after-free the CPU performs for
/// you.
///
/// A process the kernel created has nobody to report to, so its slot is freed at
/// once. A process with a parent stays a zombie: its frames are returned here
/// (S19 holds at the moment it ends) and only its pid and status remain, which is
/// exactly what the parent is waiting for (`specs/process-lifecycle.md` L11).
fn finish(dying: usize, retire: Retire) {
    finish_locked(dying, retire);
    // The table has changed, and every parked CPU asked about it before it halted.
    // Said after the change and not before: a broadcast sent while the slot was
    // still `Dead` would wake a CPU that looks, still finds work in the table, and
    // goes back to sleep -- which is exactly how the boot CPU hung the first time
    // (`specs/tickless.md` T13).
    broadcast_wake();
}

/// [`finish`], with the announcement left to the caller.
fn finish_locked(dying: usize, retire: Retire) {
    // SAFETY: called with the kernel lock held, so no other CPU is in the table.
    unsafe {
        FINISHED += 1;
        let leader = match retire {
            Retire::Thread => {
                // A thread owns a stack and nothing else: no space to free, no
                // parent to tell, no children to hand over. Its slot goes back by
                // way of the loop, because this CPU is still standing on that
                // thread's stack (`specs/threads.md` T8, `specs/resilience.md`
                // §5.3).
                defer_release(dying);
                THREADS_ENDED += 1;
                return;
            }
            Retire::Process { leader } => leader,
        };

        if dying != leader {
            // The context that faulted was a thread: the process it was part of is
            // what ends, but this thread ended too (`specs/threads.md` T10). Its
            // slot waits for the loop for the same reason as above.
            defer_release(dying);
            THREADS_ENDED += 1;
        }

        let (pid, parent) = {
            let process = &mut *process(leader);
            if let Some(space) = process.space.take() {
                space.destroy();
            }
            (process.pid, process.parent)
        };

        // A child of the process that just ended can never be collected by the
        // only process that would have collected it. A collectable child is
        // freed now; a live one is handed to the kernel, which frees it when it
        // ends (`specs/process-lifecycle.md` L14). A thread is not a child: it
        // has no pid and no parent, so the scan walks past it.
        for other in 0..MAX_PROCESSES {
            let child = &mut *process(other);
            if child.pid == 0 || child.parent != pid {
                continue;
            }
            if child.state == State::Zombie {
                defer_release(other);
            } else if child.state != State::Free {
                child.parent = 0;
            }
        }

        if parent == 0 {
            defer_release(leader);
        } else {
            let process = &mut *process(leader);
            process.state = State::Zombie;
            console::print("[ofs-kernel] sched: pid ");
            console::print_dec(pid);
            console::print(" is collectable by pid ");
            console::print_dec(parent);
            console::println("");
        }
    }
}

/// Leaves the context that was running, for good.
///
/// The caller has already marked it `Dead`, so there is no state to save: the only
/// decisions left are who runs next and what to do when nobody can. Both are the
/// scheduler entry loop's, which every CPU has one of and which this returns to
/// once the dying context's slot is freed (`specs/scheduler.md` S16).
///
/// A context that blocks on input and a context that ends take the same road out:
/// the loop idles until something becomes runnable. Keeping that in one place is
/// what stops four CPUs from each inventing their own answer to "nothing to run"
/// (`specs/smp.md` M16).
fn leave(dying: usize, retire: Retire) -> ! {
    // SAFETY: called with the kernel lock held and interrupts off; every index is
    // in range.
    unsafe {
        // `running` is cleared first so the tick that arrives while this CPU is
        // idle does not try to switch away from a context that is already dead.
        crate::cpu::percpu::set_running(false);
        {
            let cpu = crate::cpu::percpu::this() as u8;
            let dying_process = &mut *process(dying);
            if dying_process.cpu != NONE_CPU && dying_process.cpu != cpu {
                panic::panic_now("a dying context is running on another CPU");
            }
            dying_process.cpu = NONE_CPU;
        }

        // The next context's tables are loaded by `prepare`, but the dying one's
        // are freed by `finish`, which reads and writes memory that must not be
        // the dying process's: `space.destroy` runs on the kernel's own tables.
        crate::cpu::percpu::set_current(0);
        paging::load_cr3(paging::kernel_pml4());

        // The slot is retired under the lock, so no other CPU can see a half-freed
        // process, and the frame count is settled before this CPU reports that it
        // has nothing to run.
        finish(dying, retire);
        SWITCHES += 1;
        // This context never returns to the dispatcher that took the lock, so the
        // lock goes with it (`specs/smp.md` M8).
        KERNEL_LOCK.release_all();

        // Back to this CPU's scheduler entry loop, which picks the next context or
        // idles. It never returns to the caller: this context has ended.
        ofs_sched_leave();
        panic::panic_now("the scheduler returned to a context that had ended");
    }
}

fn record(pid: u64, value: u64, faulted: bool) {
    // SAFETY: single-threaded; there can be at most MAX_PROCESSES outcomes.
    unsafe {
        LAST_OUTCOME = Outcome {
            pid,
            value,
            faulted,
        };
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

/// Tells every parked CPU that the table changed.
///
/// Called under the kernel lock, from every place that makes a context runnable.
/// A parked CPU has its timer masked, so without this message it would sleep until
/// something else happened to interrupt it -- nothing would, and the work would sit
/// in the table (`specs/tickless.md` T13). Only parked CPUs are told: a running one
/// finds the work on its own, and a CPU in its loop does not need an interrupt to
/// look again.
fn broadcast_wake() {
    let online = crate::cpu::percpu::online() as usize;
    let me = crate::cpu::percpu::this() as usize;
    for index in 0..online {
        if index == me || !crate::cpu::percpu::is_parked(index) {
            continue;
        }
        crate::cpu::apic::send_wake(crate::cpu::percpu::apic_id(index));
    }
}

/// Wakes a parent blocked in `proc_wait`, if that is who this process was.
fn wake_parent(parent: u64, child_pid: u64) {
    if parent == 0 {
        return;
    }
    // SAFETY: single-threaded; every index is in range.
    unsafe {
        for index in 0..MAX_PROCESSES {
            let process = &mut *process(index);
            if process.pid != parent || process.state != State::Waiting {
                continue;
            }
            match process.wait {
                // `proc_wait` with a pid waits for that one, with zero for any.
                WaitFor::Child(target) if target == 0 || target == child_pid => {}
                _ => continue,
            }
            process.state = State::Ready;
            broadcast_wake();
            return;
        }
    }
}

/// Wakes every process blocked on input, and counts it.
///
/// All of them, not one: with one character and two readers the queue decides who
/// gets it, because the loser re-checks the ring, finds it empty, and blocks
/// again (`specs/tty.md` T6). Choosing a winner here would need the scheduler to
/// know how many bytes exist and to hand them out, which is the ring's job.
fn wake_input_waiters() {
    // SAFETY: single-threaded; every index is in range.
    unsafe {
        for index in 0..MAX_PROCESSES {
            let process = &mut *process(index);
            if process.state == State::Waiting && process.wait == WaitFor::Input {
                process.state = State::Ready;
                WAKES += 1;
                broadcast_wake();
            }
        }
    }
}

/// Wakes every process waiting on a pipe, and counts it.
///
/// All of them, for the console's reason: the pipe decides who makes progress, and
/// a waiter that finds its condition unchanged blocks again. Choosing here would
/// mean the scheduler kept a copy of every pipe's state (`specs/pipe.md` P14).
pub fn wake_pipe_waiters() {
    // SAFETY: single-threaded; every index is in range.
    unsafe {
        for index in 0..MAX_PROCESSES {
            let process = &mut *process(index);
            if process.state == State::Waiting && process.wait == WaitFor::Pipe {
                process.state = State::Ready;
                WAKES += 1;
                broadcast_wake();
            }
        }
    }
}

/// Resumes whatever `index` was doing when it last gave up the CPU. Never
/// returns. `prepare` must already have run.
///
/// SAFETY: `index` is in range, is not Running, and its saved `rsp` points at a
/// frame or continuation this module built.
unsafe fn resume_saved(index: usize) -> ! {
    let process = &*process(index);
    match process.resume {
        Resume::Frame => ofs_resume_frame(process.rsp),
        Resume::Kernel => ofs_resume_kernel(process.rsp),
    }
}

/// Called from the timer interrupt with the frame it interrupted.
///
/// Returns a stack to resume on: the same one when there is nothing to switch to,
/// and another process's when there is. A process that blocked inside a syscall
/// has no frame to hand back, so it is entered here instead and this never
/// returns.
pub fn on_tick(frame: u64) -> Option<u64> {
    let next = tick_switch(frame);
    // The timer is one-shot, so the expiry that just ran left it disarmed. Every
    // path out of here that keeps a context on this CPU arms the next one -- the
    // quantum -- because a ring-3 context that is running and has no deadline is a
    // context nothing can preempt (`specs/tickless.md` T10, T11). A CPU that is not
    // running anything is in the loop, which decides for itself: arm for an input
    // waiter, or mask.
    if crate::cpu::percpu::running() {
        crate::cpu::apic::arm_quantum();
    }
    next
}

/// The switch decision, with the frame the timer interrupted.
fn tick_switch(frame: u64) -> Option<u64> {
    // SAFETY: called from the timer handler, single CPU, interrupts off.
    unsafe {
        // The keyboard handler's job is to take the byte, so the wake is here: a
        // process waiting for input becomes runnable on the tick after a character
        // exists (`specs/tty.md` T5). Doing it in the handler would put the
        // scheduler inside an interrupt, where it would have to be correct about a
        // half-delivered byte as well.
        //
        // Before the `RUNNING` check on purpose: a process that is ending has no
        // scheduling decision to make, but it may be idling for a reader to
        // become runnable, and that reader is woken here.
        if crate::kbd::pending() > 0 {
            wake_input_waiters();
        }
        if !crate::cpu::percpu::running() {
            return None;
        }
        let current = crate::cpu::percpu::current();
        // Only a process that was actually running is preempted. A waiting one
        // is parked in the scheduler loop, not on this CPU's running context, and
        // marking it ready here would make a wait with no character behind it
        // schedulable, which is the spin T4 forbids wearing a delay. Such a
        // process is resumed by a wake and by nothing else.
        if (*process(current)).state != State::Running {
            return None;
        }
        let next = next_ready(current)?;

        let cpu = crate::cpu::percpu::this() as u8;
        let running = &mut *process(current);
        if running.cpu != cpu {
            panic::panic_now("a timer preempted a context that is not on this CPU");
        }
        running.state = State::Ready;
        running.cpu = NONE_CPU;
        running.resume = Resume::Frame;
        running.rsp = frame;

        PREEMPTIONS += 1;
        crate::cpu::percpu::count_preemption();
        SWITCHES += 1;
        prepare(next);
        match (*process(next)).resume {
            Resume::Frame => Some((*process(next)).rsp),
            // The blocked syscall resumes on its own kernel stack; the interrupt
            // frame this handler is standing on belongs to the process that was
            // interrupted and stays saved on that process's stack.
            //
            // This never returns to the dispatcher, so the lock the dispatcher
            // took at entry has to be released here: the continuation it jumps to
            // is a syscall that will take the lock again after `ofs_resume_kernel`
            // (`specs/smp.md` M8). The old direct jump left the depth at one and
            // the next syscall's leave could never reach zero.
            Resume::Kernel => {
                // This path never returns to `on_tick`, so the deadline the wrapper
                // would have armed is armed here instead.
                crate::cpu::apic::arm_quantum();
                        KERNEL_LOCK.release_all();
                resume_saved(next)
            }
        }
    }
}

/// The name a log line gives a region the image loader placed.
///
/// The image's layout is a contract (`specs/user-mode.md` U5): code below the data
/// region, data below the stack. A region the process created with `mmap` is not
/// any of those, and its address is what a reader needs.
fn region_label(base: u64) -> Option<&'static str> {
    if base >= user::CODE_BASE && base < user::DATA_BASE {
        Some("code")
    } else if base >= user::DATA_BASE && base < user::STACK_BASE {
        Some("data")
    } else if base >= user::STACK_BASE && base < user::STACK_TOP {
        Some("stack")
    } else {
        None
    }
}

/// Ends the running process: its identity, every other thread in it, and its
/// handles. Never returns.
///
/// `faulted` distinguishes a program that called `proc_exit` from one the CPU
/// killed, which the caller needs to tell a pass from a failure. A fault in any
/// thread ends the whole process, so this is also the fault path
/// (`specs/threads.md` T10).
pub fn exit_current(value: u64, faulted: bool) -> ! {
    // SAFETY: single-threaded; `CURRENT` names a running context.
    let (current, leader) = unsafe {
        let process = &*process(crate::cpu::percpu::current());
        (crate::cpu::percpu::current(), process.group as usize)
    };

    // SAFETY: as above.
    let (pid, parent) = unsafe {
        let process = &mut *process(leader);
        process.state = State::Dead;
        process.exit_value = value;
        process.exit_faulted = faulted;
        // F9: a process that has ended holds nothing open. A file entry outlives its
        // openers, but a pipe end does not: closing it here is what lets a reader at
        // the other end see the end of the file, and waking that reader here is what
        // keeps it from waiting for a process that no longer exists
        // (`specs/pipe.md` P12). The table is the group's, so a thread closing on
        // the way out would close what the process is still using.
        crate::fs::close_all(&mut process.handles);
        (process.pid, process.parent)
    };

    // Every other thread in the group dies with the process (`T9`). Their slots go
    // back to the pool here rather than in `finish`, because a thread of a process
    // that is ending must not be found ready by the scan that picks what runs next:
    // it would be resumed in a process that has already made its exit call.
    unsafe {
        for other in 0..MAX_PROCESSES {
            if other == leader || other == current {
                continue;
            }
            let thread = &mut *process(other);
            if thread.state == State::Free || thread.group as usize != leader {
                continue;
            }
            // A thread that is running on another CPU is not this CPU's to free:
            // its own stack is under it, and that CPU returns the slot when it next
            // goes through the loop. This process's address space is destroyed
            // below, so such a thread faults and ends on its own CPU
            // (`specs/resilience.md` §6).
            if thread.cpu != NONE_CPU {
                continue;
            }
            defer_release(other);
            THREADS_ENDED += 1;
        }
    }

    record(pid, value, faulted);

    // A parent blocked in `proc_wait` has to be woken before the next context is
    // chosen, or the scheduler would see nothing ready and call it a deadlock.
    wake_parent(parent, pid);

    leave(current, Retire::Process { leader })
}

/// Ends only the calling thread (`specs/threads.md` T8).
///
/// A thread that is the leader ends the process instead: it owns the pid, the
/// address space and the stack the others stand in, so a leader that leaves ends
/// what the others are running in (`T9`).
pub fn exit_thread(value: u64) -> ! {
    // SAFETY: single-threaded; `CURRENT` names a running context.
    let (current, is_leader) = unsafe {
        let current = crate::cpu::percpu::current();
        (current, (*process(current)).pid != 0)
    };
    // The leader owns the pid, the address space and the stack the others stand
    // in, so a leader that leaves ends the process (`T9`).
    if is_leader {
        exit_current(value, false)
    }
    // SAFETY: as above.
    unsafe {
        let process = &mut *process(current);
        process.state = State::Dead;
        process.exit_value = value;
    }
    leave(current, Retire::Thread)
}

/// The running process's open-file table.
///
/// Returned as `&'static mut` because there is one CPU and the file calls run to
/// completion with interrupts off: no second caller can exist while the first holds
/// it. The same reasoning as `process()` above, stated once per table instead of
/// once per access.
pub fn handles() -> &'static mut [OpenFile; MAX_HANDLES] {
    // SAFETY: single-threaded; `CURRENT` names a running context, and its group is
    // in range.
    unsafe {
        let group = (*process(crate::cpu::percpu::current())).group as usize;
        &mut (*process(group)).handles
    }
}

/// Which ABI the running process speaks (`specs/linux-abi.md` §2 rule 1).
/// The startup group's three facts, read and written by the calls that own them.
pub fn startup_state() -> (u64, u64, u64, u64) {
    // SAFETY: single-threaded; `CURRENT` names a running context, and its group is in range.
    unsafe {
        let group = (*process(crate::cpu::percpu::current())).group as usize;
        let slot = &*process(group);
        (slot.fs_base, slot.tid_address, slot.robust_list, slot.robust_length)
    }
}

pub fn set_fs_base(base: u64) {
    // SAFETY: as above.
    unsafe {
        let group = (*process(crate::cpu::percpu::current())).group as usize;
        (*process(group)).fs_base = base;
    }
    write_fs_base(base);
}

pub fn set_tid_address(address: u64) {
    // SAFETY: as above.
    unsafe {
        let group = (*process(crate::cpu::percpu::current())).group as usize;
        (*process(group)).tid_address = address;
    }
}

pub fn set_robust_list(address: u64, length: u64) {
    // SAFETY: as above.
    unsafe {
        let group = (*process(crate::cpu::percpu::current())).group as usize;
        (*process(group)).robust_list = address;
        (*process(group)).robust_length = length;
    }
}

/// `IA32_FS_BASE`: the MSR a 64-bit program's thread pointer lives in.
const IA32_FS_BASE: u32 = 0xC000_0100;

fn write_fs_base(base: u64) {
    // SAFETY: IA32_FS_BASE exists on every x86_64 processor, and writing it is what
    // `ARCH_SET_FS` means. `wrmsr` needs the value split because that is the instruction's shape.
    unsafe {
        core::arch::asm!(
            "wrmsr",
            in("ecx") IA32_FS_BASE,
            in("eax") base as u32,
            in("edx") (base >> 32) as u32,
            options(nostack)
        );
    }
}

/// Where the running process's heap ends, or the data segment's end when it has never grown.
pub fn current_brk() -> u64 {
    // SAFETY: single-threaded; `CURRENT` names a running context, and its group is in range.
    unsafe {
        let group = (*process(crate::cpu::percpu::current())).group as usize;
        let brk = (*process(group)).brk;
        if brk != 0 {
            return brk;
        }
        // Where a loader would put it: the end of the last region the image occupies. Starting
        // at a constant would put the break inside the image's own data segment, and a `brk`
        // that grows from there maps over the program's globals.
        let space = (*process(group)).space.as_ref();
        match space {
            Some(space) => space
                .regions()
                .iter()
                .map(|region| region.end())
                .max()
                .unwrap_or(crate::user::DATA_BASE),
            None => crate::user::DATA_BASE,
        }
    }
}

/// Sets the running process's program break.
pub fn set_current_brk(brk: u64) {
    // SAFETY: as above.
    unsafe {
        let group = (*process(crate::cpu::percpu::current())).group as usize;
        (*process(group)).brk = brk;
    }
}

pub fn current_personality() -> u8 {
    // SAFETY: single-threaded; `CURRENT` names a running context, and its group is in range.
    unsafe {
        let group = (*process(crate::cpu::percpu::current())).group as usize;
        (*process(group)).personality
    }
}

/// Sets the ABI the running process speaks, which only `execve` may do.
pub fn set_current_personality(personality: u8) {
    // SAFETY: as above.
    unsafe {
        let group = (*process(crate::cpu::percpu::current())).group as usize;
        (*process(group)).personality = personality;
    }
}

/// The application the running process belongs to, as the store's table indexes it.
///
/// Read by the enforcement point, which asks whose capability list it should consult
/// (`specs/sandbox.md` §4). Zero means "not an installed application", which is a refusal and
/// not a permission.
/// The slot of the group the running context belongs to, which is the unit a per-process fact
/// is indexed by.
pub fn current_slot() -> usize {
    // SAFETY: single-threaded; `CURRENT` names a running context, and its group is in range.
    unsafe { (*process(crate::cpu::percpu::current())).group as usize }
}

pub fn current_app() -> u8 {
    // SAFETY: single-threaded; `CURRENT` names a running context, and its group is in range.
    unsafe {
        let group = (*process(crate::cpu::percpu::current())).group as usize;
        (*process(group)).app
    }
}

/// Sets the application the running process belongs to, which `exec` does for a path inside
/// an app view. A process that execs something outside one becomes an ordinary program again.
pub fn set_current_app(app: u8) {
    // SAFETY: as above.
    unsafe {
        let group = (*process(crate::cpu::percpu::current())).group as usize;
        (*process(group)).app = app;
    }
}

/// How many handles every process in the table currently holds open.
pub fn open_handles() -> u64 {
    let mut open = 0;
    for index in 0..MAX_PROCESSES {
        // SAFETY: single-threaded; `index` is in range.
        let handles = unsafe { &(*process(index)).handles };
        open += handles.iter().filter(|handle| handle.is_open()).count() as u64;
    }
    open
}

/// Writes one 16-byte record per live process, and says how many bytes it wrote
/// (`specs/shell.md` S10, S11).
///
/// A thread is not a process, so a group appears once however many contexts it
/// has, and the state reported is the process's: running when any of its threads
/// is running (`specs/threads.md` T16, T17).
///
/// The states are numbered here and not shared with `State`, so that the ABI's
/// numbers are a decision written down rather than an enum's order that any
/// reordering would silently change.
pub fn list_processes(dst: &mut [u8]) -> usize {
    const RECORD: usize = 16;
    let mut written = 0;
    for index in 0..MAX_PROCESSES {
        if written + RECORD > dst.len() {
            break;
        }
        // SAFETY: single-threaded; `index` is in range.
        let process = unsafe { &*process(index) };
        // A leader is the only slot with a pid: a thread has none, and reporting
        // its slot would be reporting a process that does not exist.
        if process.pid == 0 {
            continue;
        }
        let state: u32 = if group_is_running(index) {
            2
        } else {
            match process.state {
                State::Free => continue,
                State::Ready => 1,
                State::Running => 2,
                State::Waiting => 3,
                State::Dead | State::Zombie => 4,
            }
        };
        let record = &mut dst[written..written + RECORD];
        record[0..4].copy_from_slice(&(process.pid as u32).to_le_bytes());
        record[4..8].copy_from_slice(&(process.parent as u32).to_le_bytes());
        record[8..12].copy_from_slice(&state.to_le_bytes());
        record[12..16].copy_from_slice(&0u32.to_le_bytes());
        written += RECORD;
    }
    written
}

/// Runs the filesystem program and asserts what a program cannot.
///
/// Requirements: `specs/ramfs.md` F9, F20, F21, §5.
pub fn fs_self_test() {
    console::println("[ofs-kernel] fs self test");

    // SAFETY: single-threaded, and the previous test has finished.
    unsafe {
        OUTCOME_COUNT = 0;
    }

    if create(user::FS_IMAGE, false).is_none() {
        crate::panic::panic_now("cannot create the filesystem test process");
    }

    run();

    let outcomes = outcomes();
    for outcome in outcomes {
        console::print("[ofs-kernel] fs: pid ");
        console::print_dec(outcome.pid);
        console::print(" exited with status ");
        console::print_dec(outcome.value);
        if outcome.faulted {
            console::print(" (faulted)");
        }
        console::println("");
        if outcome.faulted {
            crate::panic::panic_now("the filesystem test process was killed by a fault");
        }
        if outcome.value != 0 {
            crate::panic::panic_now("the filesystem test process reported a failed check");
        }
    }
    if outcomes.is_empty() {
        crate::panic::panic_now("the filesystem test process did not report an outcome");
    }

    // F9: a process that has ended holds nothing open. The table lives in the slot,
    // and a slot reused with a handle still in it hands the next process a file it
    // never opened.
    let open = open_handles();
    let (inodes, owned) = crate::fs::inode_stats();
    console::print("[ofs-kernel] fs: ");
    console::print_dec(open);
    console::print(" handles open, ");
    console::print_dec(inodes);
    console::print(" inodes, ");
    console::print_dec(owned);
    console::println(" bytes owned");

    if open != 0 {
        crate::panic::panic_now("the filesystem test left a handle open");
    }
    // F20: the program filled the table, so sixteen inodes is the limit reached and
    // not the limit assumed. F21: the bytes are exactly what it wrote -- eighteen
    // for `hello.txt` and six for `shared.txt` -- so no failed call added any, and
    // F22 says nothing will take them back.
    if inodes != 16 || owned != 24 {
        crate::panic::panic_now("the filesystem test did not fill the table as expected");
    }

    console::println("[ofs-kernel] fs self test passed");
}

/// One collected child: what the parent's `proc_wait` reports.
pub struct Child {
    pub pid: u64,
    pub value: u64,
    pub faulted: bool,
}

/// Takes a collectable child out of the table.
///
/// `target == 0` means any child. Collecting is what ends a zombie: the slot goes
/// back to the pool, and with it the pid, which must not be reused before this
/// moment (`specs/process-lifecycle.md` L12). The frames are already gone — they
/// were returned when the child ended (L11).
pub fn collect_child(target: u64, parent: u64) -> Option<Child> {
    // SAFETY: single-threaded; every index is in range.
    unsafe {
        for index in 0..MAX_PROCESSES {
            let process = &mut *process(index);
            if process.state != State::Zombie
                || process.parent != parent
                || (target != 0 && process.pid != target)
            {
                continue;
            }
            let child = Child {
                pid: process.pid,
                value: process.exit_value,
                faulted: process.exit_faulted,
            };
            process.release();
            return Some(child);
        }
    }
    None
}

/// True when `parent` has a child it can still wait for.
///
/// Called after [`collect_child`] has taken anything collectable, so anything
/// found here is still alive. No child at all is `-ECHILD`, not a wait that can
/// never finish (`specs/process-lifecycle.md` L13).
pub fn has_child(target: u64, parent: u64) -> bool {
    // SAFETY: single-threaded; every index is in range.
    unsafe {
        (0..MAX_PROCESSES).any(|index| {
            let process = &*process(index);
            process.parent == parent
                && process.pid != 0
                && process.state != State::Free
                && (target == 0 || process.pid == target)
        })
    }
}

/// Gives up the CPU inside a syscall and returns when another process wakes this
/// one (`specs/process-lifecycle.md` L10, L16).
///
/// This is the second kind of switch, and it exists because there is no interrupt
/// frame to save: the process is one Rust call deep on its own kernel stack, and
/// that is the state that has to come back. `ofs_switch` saves the callee-saved
/// registers and the stack pointer and enters the next process; the return from
/// this call happens when some other process's switch resumes the image saved
/// here.
pub fn block_until(reason: WaitFor) {
    // SAFETY: single-threaded, interrupts off (this is a syscall), and every index
    // is in range.
    unsafe {
        let current = crate::cpu::percpu::current();
        // The group's pid, so a thread that blocks says which process it is
        // blocking for rather than "pid 0".
        let pid = (*process((*process(current)).group as usize)).pid;
        {
            let cpu = crate::cpu::percpu::this() as u8;
            let process = &mut *process(current);
            if process.cpu != cpu {
                panic::panic_now("a blocking context is not on this CPU");
            }
            process.state = State::Waiting;
            process.cpu = NONE_CPU;
            process.wait = reason;
            // The ring-3 stack pointer of the call in flight is per CPU, and this
            // context may be resumed on another one. Saving it here, while this
            // CPU still has it, is what lets the syscall return to the right user
            // stack after a move (`specs/smp.md` M3).
            process.user_rsp = crate::cpu::percpu::user_rsp();
        }
        match reason {
            WaitFor::Child(target) => {
                console::print("[ofs-kernel] sched: pid ");
                console::print_dec(pid);
                if target == 0 {
                    console::println(" blocked in proc_wait for any child");
                } else {
                    console::print(" blocked in proc_wait for pid ");
                    console::print_dec(target);
                    console::println("");
                }
            }
            WaitFor::Input => {
                let process = &mut *process(current);
                if !process.blocked_reported {
                    process.blocked_reported = true;
                    console::print("[ofs-kernel] tty: pid ");
                    console::print_dec(pid);
                    console::println(" blocked on input");
                }
            }
            // A pipe wait is ordinary rather than remarkable -- the test's writer
            // waits several times by design -- so it prints nothing. The counters
            // in `block_stats` are its evidence (`specs/pipe.md` P18).
            WaitFor::Pipe => {}
        }

        BLOCKS += 1;

        // Waiting is not a critical section. Save this context's continuation,
        // release the lock, and return to this CPU's scheduler loop; the loop
        // picks a ready context or idles on its own stack. Ending the wait is
        // somebody else's doing -- a parent reaps its child, a writer fills the
        // pipe, the tick finds a character -- and any CPU may resume this context
        // once it is `Ready` (`specs/smp.md` M8, M16).
        //
        // The stack pointer is stored while the lock is still held, inside
        // `ofs_park`; releasing the lock is the last thing before control returns
        // to the loop. If the lock were released first, a wake on another CPU
        // could pick a context whose saved stack pointer was not written yet, and
        // the old halt-in-place loop did exactly that: its context stayed
        // physically on this CPU's stack while another CPU was free to resume it
        // (`specs/smp.md` M4).
        let process = &mut *process(current);
        process.resume = Resume::Kernel;
        crate::cpu::percpu::set_running(false);
        crate::cpu::percpu::set_current(0);
        ofs_park(&mut process.rsp);
        // Resumed: `prepare` made this context `Running` and the resumer left the
        // lock free for the continuation's syscall to take again.
        KERNEL_LOCK.enter();
    }
}

/// How much room the argument block must leave below it, so a program that is
/// handed arguments still has a stack to use (`specs/exec.md` E9).
const EXEC_STACK_HEADROOM: u64 = 4096;

/// Writes `bytes` at a user address, filling promised pages as it crosses them.
///
/// The kernel writes through the direct map, so the entry's permission does not
/// matter here; what matters is that the frame exists, which a promised page does
/// not until it is filled (`specs/cow.md` D2). A page that is neither present nor
/// promised is an address the process does not own, and the write fails rather
/// than allocating something for a caller that got its arithmetic wrong.
fn write_user(space: &mut AddressSpace, address: u64, bytes: &[u8]) -> bool {
    let mut done = 0usize;
    while done < bytes.len() {
        let at = address + done as u64;
        let Some((region, page)) = space.locate(at) else {
            return false;
        };
        let frame = match space.page(region, page) {
            Page::Promise => match space.fill_page(region, page) {
                Some(frame) => {
                    // The argument block of an `exec` is written before the
                    // program exists, so this is the one fill that no process
                    // asks for; it is still a page the kernel gave a process, and
                    // `specs/cow.md` D5 wants every one of those on the record.
                    report_page(false, at, current_pid(), frame);
                    frame
                }
                None => return false,
            },
            Page::Private | Page::Shared => {
                match space.page_phys(region, page) {
                    Some(frame) => frame,
                    None => return false,
                }
            }
            Page::Absent => return false,
        };
        let page = paging::page_base(at);
        let chunk = ((page + paging::PAGE_SIZE - at) as usize).min(bytes.len() - done);
        // SAFETY: the frame belongs to this process and the direct map covers it,
        // so this writes inside one page of memory nothing else owns.
        unsafe {
            core::ptr::copy_nonoverlapping(
                bytes.as_ptr().add(done),
                (paging::phys_to_virt(frame) + (at - page)) as *mut u8,
                chunk,
            );
        }
        done += chunk;
    }
    true
}

/// Writes one string into the new stack, below `top`, and records its address.
///
/// `false` means the string would not fit in the stack the window leaves, and the
/// caller turns that into `-EINVAL`.
fn place_string(
    space: &mut AddressSpace,
    top: &mut u64,
    text: &[u8],
    addresses: &mut [u64],
    index: usize,
) -> bool {
    let size = text.len() as u64 + 1;
    if *top < user::STACK_BASE + size + EXEC_STACK_HEADROOM {
        return false;
    }
    *top -= size;
    // The terminator is part of what the kernel promises, so it is written rather
    // than left to a zeroed frame: a promise is zeroed when it is filled, and a
    // frame that was already there is not.
    if !write_user(space, *top, text) || !write_user(space, *top + text.len() as u64, &[0]) {
        return false;
    }
    addresses[index] = *top;
    true
}

/// Writes one 8-byte word of the argument block.
fn write_word(space: &mut AddressSpace, address: u64, value: u64) -> bool {
    write_user(space, address, &value.to_le_bytes())
}

/// `proc_exec`: replaces the running process's image and never returns.
///
/// The order here is the whole slice. The arguments have already been copied out of
/// the caller's memory by the syscall layer, because after the switch there is no
/// such memory to read (`specs/exec.md` E6). What remains is: build a new space,
/// load into it, lay out the argument block on its stack, build the entry frame,
/// **then** load the new space, **then** free the old one — never the other way
/// round, or the kernel frees the tables `%cr3` still points at (`E5`).
///
/// Returns only on failure, which is why the return value is a `u64` and every
/// success path ends in `ofs_resume_frame`.
pub fn exec_current(
    name: &[u8],
    image: &'static [u8],
    argv: &[&[u8]],
    envp: &[&[u8]],
) -> u64 {
    // Reaching this line at all means the image was not replaced; the attempt was
    // already counted by the syscall layer.
    exec_replace(name, image, argv, envp)
}

/// Counts a `proc_exec` call, successful or not.
///
/// Called by the syscall layer before it looks at anything, so the number a log
/// reader compares against the success count is every call a program made.
pub fn note_exec_attempt() {
    // SAFETY: single-threaded.
    unsafe { EXEC_ATTEMPTS += 1 };
}

/// The body of [`exec_current`].
fn exec_replace(
    name: &[u8],
    image: &'static [u8],
    argv: &[&[u8]],
    envp: &[&[u8]],
) -> u64 {
    // SAFETY: single-threaded, and the caller runs with interrupts off.
    unsafe {
        let current = crate::cpu::percpu::current();
        let pid = match (*process(current)).pid {
            // `exec` would replace the address space the other threads of this
            // process are standing in, which is a decision for the slice that has
            // thread groups of its own (`specs/threads.md` T11).
            0 => return EINVAL,
            pid => pid,
        };

        let Some(mut space) = AddressSpace::new() else {
            return ENOMEM;
        };
        let loaded = match user::elf::load(image, &mut space, pid, false) {
            Ok(loaded) => loaded,
            Err(error) => {
                console::print("[ofs-kernel] sched: cannot exec pid ");
                console::print_dec(pid);
                console::print(": ");
                console::println(error.message());
                space.destroy();
                // An image compiled into the kernel was validated at build time, so
                // a structural failure is a bug in the kernel, not in the program
                // that asked for the image. Running out of frames is the one
                // failure that is about the machine, and it is reportable.
                return match error {
                    crate::user::elf::LoadError::OutOfMemory => ENOMEM,
                    _ => panic::panic_now("an image compiled into the kernel did not load"),
                };
            }
        };

        // D1 again: `exec` promises the stack and lets the argument block fill
        // only the pages it is actually written into.
        if space.promise_stack().is_none() {
            space.destroy();
            return ENOMEM;
        }

        // --- the argument block --------------------------------------------
        //
        // Strings at the top of the stack, then the pointer arrays that address
        // them, then `%rsp`. Linux's layout, so a Linux-ABI `_start` reads it
        // without a translation layer (`E8`).
        let mut top = user::STACK_TOP;
        let mut argument_addresses = [0u64; user::MAX_EXEC_ARGS];
        let mut environment_addresses = [0u64; user::MAX_EXEC_ARGS];

        for (index, text) in envp.iter().enumerate() {
            if !place_string(&mut space, &mut top, text, &mut environment_addresses, index) {
                space.destroy();
                return EINVAL;
            }
        }
        for (index, text) in argv.iter().enumerate() {
            if !place_string(&mut space, &mut top, text, &mut argument_addresses, index) {
                space.destroy();
                return EINVAL;
            }
        }

        let words = 1 + argv.len() as u64 + 1 + envp.len() as u64 + 1;
        let block = top.checked_sub(words * 8);
        let rsp = match block {
            Some(block) => block & !0xF,
            None => {
                space.destroy();
                return EINVAL;
            }
        };
        if rsp < user::STACK_BASE + EXEC_STACK_HEADROOM {
            space.destroy();
            return EINVAL;
        }

        let mut at = rsp;
        let mut written = write_word(&mut space, at, argv.len() as u64);
        at += 8;
        for index in 0..argv.len() {
            written &= write_word(&mut space, at, argument_addresses[index]);
            at += 8;
        }
        written &= write_word(&mut space, at, 0);
        at += 8;
        for index in 0..envp.len() {
            written &= write_word(&mut space, at, environment_addresses[index]);
            at += 8;
        }
        written &= write_word(&mut space, at, 0);
        if !written {
            space.destroy();
            return EINVAL;
        }

        // --- the entry frame ------------------------------------------------
        //
        // The same constructor the kernel uses for a process it creates: zeroed
        // registers, `%rip` at the entry point, `%rsp` at the argument block. No
        // value the old program held survives (`E7`).
        //
        // It is built in a static rather than on this process's kernel stack, where
        // every other entry frame lives. The caller *is* that process, so the top
        // of that stack is the frame the syscall that got us here is running on:
        // writing 176 bytes over it and then returning into code whose locals may
        // have been in that range is a self-inflicted overwrite. One frame per CPU
        // is enough because only its own CPU enters `exec` for it, and the frame is
        // dead the moment `iretq` has popped it.
        let cpu = crate::cpu::percpu::this() as usize;
        let frames = &raw mut EXEC_FRAMES;
        let frame_address = &raw mut (*frames)[cpu] as u64;
        let entry = InterruptFrame::user_entry(loaded.entry, rsp, gdt::USER_CODE, gdt::USER_DATA);
        core::ptr::write(frame_address as *mut InterruptFrame, entry);

        console::print("[ofs-kernel] sched: pid ");
        console::print_dec(pid);
        console::print(" exec ");
        console::print_bytes(name);
        console::print(": entry ");
        console::print_hex(loaded.entry);
        console::print(", ");
        console::print_dec(loaded.segments);
        // The slot, not the pid again: `E2` says the slot survives `exec`, and a line
        // that repeats the pid would not show it.
        console::print(" segment(s), slot ");
        console::print_dec(current as u64);
        console::println("");
        console::print("[ofs-kernel] sched: pid ");
        console::print_dec(pid);
        console::print(" exec: stack ");
        console::print_hex(rsp);
        console::print(", argc ");
        console::print_dec(argv.len() as u64);
        console::print(", envc ");
        console::print_dec(envp.len() as u64);
        console::println("");

        // `specs/signals.md` F26: caught dispositions are reset to default, ignored ones stay
        // ignored, and the blocked mask survives the image. The close-on-exec handles close
        // here, the only place that knows the image is being replaced.
        for action in (*process(current)).sig_actions.iter_mut() {
            if action.handler != 0 && action.handler != 1 {
                *action = SigAction::DEFAULT;
            }
        }
        crate::fs::close_cloexec(&mut (*process(current)).handles);

        // New space first, old space second (`E5`).
        space.activate();
        if let Some(old) = (*process(current)).space.replace(space) {
            old.destroy();
        }

        // The process stays `Running` and keeps its slot, its pid, its parent and its
        // kernel stack (`E2`). Neither `resume` nor `rsp` is written: those describe a
        // process that is *not* on the CPU, and this one is about to be, until an
        // interrupt or a blocking call makes it stop and record them.
        EXECS += 1;

        // The only way out. `ofs_resume_frame` pops the frame just written and
        // `iretq`s into ring 3, which is the same path a process the kernel created
        // takes (`E10`). It never returns to the syscall dispatcher, so the lock
        // has to be released here: otherwise this CPU would carry the kernel lock
        // into ring 3 with no kernel frame left that would ever release it
        // (`specs/smp.md` M5, M8).
        KERNEL_LOCK.release_all();
        ofs_resume_frame(frame_address)
    }
}

/// `proc_fork`: copies the running process and returns the child's pid in the
/// parent. The child does not return from here at all — it is entered through the
/// frame built below, with 0 in `%rax` (`specs/process-lifecycle.md` L1–L7).
pub fn fork_current(args: &syscall::SyscallArgs) -> u64 {
    // SAFETY: single-threaded, interrupts off (called from the syscall path).
    unsafe {
        let current = crate::cpu::percpu::current();
        let parent_pid = match (*process(current)).pid {
            // A thread cannot fork: the copy would be of an address space another
            // context is standing in, and the child would inherit one context's
            // stack as if it were the whole process (`specs/threads.md` T11).
            0 => return EINVAL,
            pid => pid,
        };

        let Some(index) = (0..MAX_PROCESSES).find(|index| (*process(*index)).state == State::Free)
        else {
            return ENOMEM;
        };

        // The copy first: it is the only step that can fail part-way, and it
        // cleans up after itself.
        let Some(parent_space) = (*process(current)).space.as_ref() else {
            return ENOMEM;
        };
        let free_before = frame::stats().1;
        let space = {
            let parent = &mut *process(current);
            let Some(parent) = parent.space.as_mut() else {
                return ENOMEM;
            };
            let Some(space) = parent.clone_space() else {
                return ENOMEM;
            };
            space
        };
        let tables_taken = free_before.wrapping_sub(frame::stats().1);

        // C2, stated as an assertion: a fork that copied a page is a fork that paid
        // the price this slice removes. The only frames it may take are the three
        // tables of the new space and one page table per slot that has pages.
        let tables_allowed = 3 + parent_space.regions().len() as u64;
        if tables_taken > tables_allowed {
            space.destroy();
            panic::panic_now("fork took a frame that is not a page table");
        }

        // C3, stated as an assertion because a writable shared page is a fork that
        // is wrong only until someone writes: every page two spaces now map must be
        // read-only in both, and its count must say how many spaces that is.
        for region in 0..parent_space.regions().len() {
            for page in 0..parent_space.regions()[region].pages() as usize {
                let (parent_page, child_page) = (
                    parent_space.page(region, page),
                    space.page(region, page),
                );
                let (parent_phys, child_phys) = match (parent_page, child_page) {
                    (Page::Shared, Page::Shared) => {
                        let (Some(a), Some(b)) =
                            (parent_space.page_phys(region, page), space.page_phys(region, page))
                        else {
                            space.destroy();
                            panic::panic_now("fork shared a page with no frame behind it");
                        };
                        (a, b)
                    }
                    (Page::Private, _) => {
                        space.destroy();
                        panic::panic_now("fork left the parent's page writable");
                    }
                    (Page::Absent, Page::Absent) | (Page::Promise, Page::Promise) => continue,
                    _ => {
                        space.destroy();
                        panic::panic_now("fork copied the parent's memory instead of sharing it");
                    }
                };
                if parent_phys != child_phys {
                    space.destroy();
                    panic::panic_now("fork shared a page and gave the child another frame");
                }
                if frame::refs(parent_phys) < 2 {
                    space.destroy();
                    panic::panic_now("fork shared a frame without taking a reference to it");
                }
            }
        }

        let pid = NEXT_PID;
        NEXT_PID += 1;

        let top = kernel_top(index);
        let rsp = top - core::mem::size_of::<InterruptFrame>() as u64;
        let frame = InterruptFrame::forked(args, 0, gdt::USER_CODE, gdt::USER_DATA);
        core::ptr::write(rsp as *mut InterruptFrame, frame);

        let child = &mut *process(index);
        child.state = State::Ready;
        broadcast_wake();
        child.cpu = NONE_CPU;
        child.pid = pid;
        // A forked child is a process, not a thread of its parent: its own tid (the
        // pid it was given) and its own group (`specs/threads.md` §3).
        child.tid = pid;
        child.group = index as u8;
        child.parent = parent_pid;
        child.exit_value = 0;
        child.exit_faulted = false;
        child.wait = WaitFor::Child(0);
        child.resume = Resume::Frame;
        child.kernel_top = top;
        child.rsp = rsp;
        child.user_rsp = 0;
        child.blocked_reported = false;
        child.app = (*process(current)).app;
        child.brk = (*process(current)).brk;
        child.fs_base = (*process(current)).fs_base;
        child.tid_address = (*process(current)).tid_address;
        child.robust_list = (*process(current)).robust_list;
        child.robust_length = (*process(current)).robust_length;
        // L7a: the same entries at the same offsets, in the child's own table. The
        // body is shared, the position in it is not.
        child.handles = (*process(current)).handles;
        // A copied handle is one more holder: a pipe stays open until every copy
        // has closed or ended (`specs/pipe.md` P11).
        crate::fs::inherit_handles(&child.handles);
        // `specs/signals.md` F25: dispositions and the blocked mask cross a fork; pending
        // signals do not, because the child has not been sent anything yet.
        child.sig_actions = (*process(current)).sig_actions;
        child.sig_mask = (*process(current)).sig_mask;
        child.sig_pending = 0;
        child.sig_group_pending = 0;
        child.personality = (*process(current)).personality;
        child.space = Some(space);
        FORKS += 1;

        console::print("[ofs-kernel] sched: pid ");
        console::print_dec(parent_pid);
        console::print(" forked: pid ");
        console::print_dec(pid);
        console::print(" in slot ");
        console::print_dec(index as u64);
        let child_space = (*process(index)).space.as_ref().unwrap();
        let mut shared = 0u64;
        for region in 0..child_space.regions().len() {
            let mut pages = 0u64;
            for page in 0..child_space.regions()[region].pages() as usize {
                if let (Some(a), Some(b)) = (
                    parent_space.page_phys(region, page),
                    child_space.page_phys(region, page),
                ) {
                    debug_assert_eq!(a, b, "fork gave the child a different frame");
                    pages += 1;
                }
            }
            shared += pages;
            let base = child_space.regions()[region].base();
            console::print(", ");
            match region_label(base) {
                Some(label) => console::print(label),
                // A mapping the kernel did not place has no name, and inventing
                // one would be worse than printing the address the process asked
                // for (`specs/vma.md` §3.10).
                None => console::print_hex(base),
            }
            console::print(" ");
            console::print_dec(pages);
            console::print(" page(s)");
        }
        console::println("");
        console::print("[ofs-kernel] sched: pid ");
        console::print_dec(pid);
        console::print(" shares ");
        console::print_dec(shared);
        console::print(" frame(s) with pid ");
        console::print_dec(parent_pid);
        console::println("");
        COW_SHARED += shared;
        FORK_FRAMES = tables_taken;
        // The parent is the one that keeps running, and its entries just lost their
        // writable bit: a stale writable translation would let it write the frame
        // the child is now looking at.
        (*process(current)).space.as_ref().unwrap().activate();

        pid
    }
}

/// Counts and reports a page the kernel gave a process.
///
/// The fault path and the syscall path both go through here. A page that arrived
/// without a line in the log is a page a reader of the log cannot account for, and
/// the counters are only worth reading if each count has a line behind it
/// (`specs/cow.md` D5).
fn report_page(copied: bool, address: u64, pid: u64, frame: u64) {
    // SAFETY: single-threaded.
    unsafe {
        if copied {
            COW_COPIED += 1;
        } else {
            COW_FILLED += 1;
        }
    }
    console::print("[ofs-kernel] sched: cow: page ");
    console::print_hex(address & !(paging::PAGE_SIZE - 1));
    console::print(if copied {
        " copied for pid "
    } else {
        " filled for pid "
    });
    console::print_dec(pid);
    console::print(" -> ");
    console::print_hex(frame);
    console::println("");
}

/// Serves a ring-3 page fault the window can answer, returning whether the
/// faulting instruction may be resumed (`specs/cow.md` §3.3).
///
/// Two states are servable: a promised page that is not present yet, and a shared
/// page that someone tried to write. Everything else is a pointer the process does
/// not own, or a permission it does not have, and `false` sends it to the caller,
/// which ends the process the way any other fault does.
///
/// The error code and `%cr2` are passed in because the dispatcher already has
/// them; reading `%cr2` twice would be two chances to read it after something
/// else has run.
pub fn serve_page_fault(error: u64, address: u64) -> bool {
    let present = error & 1 != 0;
    let write = error & 2 != 0;

    // SAFETY: single-threaded; the fault came from the running context, and its
    // group is the slot that owns the address space.
    let (group, pid) = unsafe {
        (
            (*process(crate::cpu::percpu::current())).group as usize,
            current_pid(),
        )
    };
    // SAFETY: single-threaded, and `group` is an index into the table.
    let space = unsafe { (*process(group)).space.as_mut() };
    let Some(space) = space else {
        return false;
    };
    // The region owns the address, or the fault is a wild pointer and the process
    // dies (`specs/vma.md` V9). This is asked of the *space*, not of a static list
    // of slots: a mapping the process made with `mmap` is a region like any other.
    let Some((region, page)) = space.locate(address) else {
        return false;
    };

    match space.page(region, page) {
        Page::Promise if !present => match space.fill_page(region, page) {
            Some(frame) => {
                report_page(false, address, pid, frame);
                // The page was not present a moment ago and the CPU may have
                // cached that translation.
                paging::flush_tlb_current();
                true
            }
            // Out of frames, or a page table that could not be allocated: the
            // process dies rather than resuming an instruction that faults again.
            None => false,
        },
        Page::Shared if present && write => {
            match space.copy_page(region, page) {
                Some(frame) => {
                    report_page(true, address, pid, frame);
                    paging::flush_tlb_current();
                    true
                }
                None => false,
            }
        }
        // A write to read-only private memory is a permission violation, not a
        // copy: the promise a page holds is about who wrote it first, not about
        // what the segment may do (`specs/cow.md` C4).
        _ => false,
    }
}

/// Makes every page of a user range present, and private when the kernel is about
/// to write it.
///
/// The kernel reads user memory through the direct map, so a promised page has to
/// exist before the kernel can look at it — the CPU would fault at CPL 0, which is
/// a panic, on memory the process is perfectly entitled to. A write goes further:
/// a shared page is read-only in the table, so the kernel makes the same private
/// copy the fault path would, in the process's own space, and only then writes
/// (`specs/cow.md` C4, D2).
///
/// `false` means the range is not entirely inside the window or a page is absent,
/// which the callers turn into `-EFAULT` (`specs/cow.md` P3).
pub fn touch_user_range(start: u64, end: u64, for_write: bool) -> bool {
    // SAFETY: single-threaded; the caller is the running context's process.
    unsafe {
        let group = (*process(crate::cpu::percpu::current())).group as usize;
        let Some(space) = (*process(group)).space.as_mut() else {
            return false;
        };
        let mut address = paging::page_base(start);
        while address < end {
            let Some((region, page)) = space.locate(address) else {
                return false;
            };
            let pid = current_pid();
            match space.page(region, page) {
                Page::Absent => return false,
                Page::Promise => {
                    let Some(frame) = space.fill_page(region, page) else {
                        return false;
                    };
                    report_page(false, address, pid, frame);
                    // Nothing is loaded differently, but the current space's TLB
                    // may hold the not-present translation for a page its own
                    // process is about to read through a syscall.
                    paging::flush_tlb_current();
                }
                Page::Private => {}
                Page::Shared if for_write && space.regions()[region].write() => {
                    let Some(frame) = space.copy_page(region, page) else {
                        return false;
                    };
                    report_page(true, address, pid, frame);
                    paging::flush_tlb_current();
                }
                // Read-only for this process: the caller's writability check
                // turns the write into `-EFAULT`, which is the answer a program
                // that tried to have the kernel write to its code should get.
                Page::Shared => {}
            }
            address += paging::PAGE_SIZE;
        }
    }
    true
}

/// `mem_map`: an anonymous region in the running process's own space.
///
/// The arguments are already decoded; the rules live in
/// `specs/syscall-ofs.md` §7.7 and `specs/vma.md` §3.5, and the space refuses
/// anything it cannot honour with a [`MapError`] the syscall layer turns into
/// `-errno`.
pub fn mem_map(hint: u64, len: u64, write: bool, execute: bool, fixed: bool) -> Result<u64, MapError> {
    // SAFETY: single-threaded under the kernel lock; the caller is the running
    // context's process.
    unsafe {
        let group = (*process(crate::cpu::percpu::current())).group as usize;
        let Some(space) = (*process(group)).space.as_mut() else {
            return Err(MapError::NoMemory);
        };
        let address = space.map_anonymous(hint, len, write, execute, fixed)?;
        MAPS += 1;
        console::print("[ofs-kernel] sched: pid ");
        console::print_dec(current_pid());
        console::print(" mmap ");
        console::print_hex(address);
        console::print(": ");
        console::print_dec(space.regions().len() as u64);
        console::print(" region(s), ");
        console::print_dec(space.table_count());
        console::println(" page table(s)");
        Ok(address)
    }
}

/// `mem_unmap`: takes a range away from the running process's space.
///
/// The entries the range had are gone from the tables, so the TLB is flushed here
/// rather than inside the space: this is the one caller that unmaps the space the
/// CPU is currently using, and a stale translation would let a program read a frame
/// that is already back in the allocator (`specs/vma.md` V6, V7).
pub fn mem_unmap(address: u64, len: u64) -> Result<(), MapError> {
    // SAFETY: single-threaded under the kernel lock; the caller is the running
    // context's process.
    unsafe {
        let group = (*process(crate::cpu::percpu::current())).group as usize;
        let Some(space) = (*process(group)).space.as_mut() else {
            return Err(MapError::Invalid);
        };
        space.unmap(address, len)?;
        UNMAPS += 1;
        console::print("[ofs-kernel] sched: pid ");
        console::print_dec(current_pid());
        console::print(" munmap ");
        console::print_hex(address);
        console::print(": ");
        console::print_dec(space.regions().len() as u64);
        console::print(" region(s), ");
        console::print_dec(space.table_count());
        console::println(" page table(s)");
    }
    paging::flush_tlb_current();
    Ok(())
}

/// Called by the exception dispatcher when the fault came from ring 3. Ends only
/// the process that took it (`specs/scheduler.md` S15).
pub fn fault_current(vector: u64) -> ! {
    exit_current(vector, true)
}

/// The pid of the running process, whoever is asking.
///
/// A thread is not a process: `proc_getpid` in a thread answers with the pid the
/// leader was given, which is also the number a log line from a thread is prefixed
/// with (`specs/threads.md` T3).
/// The pid of the process that forked the running one, or 0 when the kernel created it.
///
/// `getppid`'s answer, and the reason it is a process and not a context: a thread's parent is the
/// parent of the process it belongs to (`specs/linux-abi.md` §3, process group).
pub fn current_parent_pid() -> u64 {
    // SAFETY: single-threaded; `CURRENT` names a running context, and its group is in range.
    unsafe {
        let group = (*process(crate::cpu::percpu::current())).group as usize;
        (*process(group)).parent
    }
}

/// The tid of the running context, which is the caller's own identifier and not the process's.
pub fn current_tid() -> u64 {
    // SAFETY: single-threaded, and the running context is in range.
    unsafe {
        let context = &*process(crate::cpu::percpu::current());
        if context.tid != 0 {
            context.tid
        } else {
            (*process(context.group as usize)).tid
        }
    }
}

pub fn current_pid() -> u64 {
    // SAFETY: single-threaded, and the group of the running context is in range.
    unsafe {
        let context = &*process(crate::cpu::percpu::current());
        if context.pid != 0 {
            context.pid
        } else {
            (*process(context.group as usize)).pid
        }
    }
}

// --- Signal state (`specs/signals.md`) -------------------------------------
//
// The disposition table is per process (the group leader's), the blocked mask and the
// thread-directed pending set are per context, and the process-directed pending set lives on
// the leader where every thread reads it.

/// The disposition of `signum`, 1..=64.
pub fn sig_action(signum: u64) -> SigAction {
    // SAFETY: single-threaded; the running context and its group are in range.
    unsafe {
        let group = (*process(crate::cpu::percpu::current())).group as usize;
        (*process(group)).sig_actions[(signum - 1) as usize]
    }
}

/// Replaces the disposition of `signum`, 1..=64.
pub fn set_sig_action(signum: u64, action: SigAction) {
    // SAFETY: as above.
    unsafe {
        let group = (*process(crate::cpu::percpu::current())).group as usize;
        (*process(group)).sig_actions[(signum - 1) as usize] = action;
    }
}

/// The blocked mask of the running context.
pub fn current_sig_mask() -> u64 {
    // SAFETY: single-threaded; the running context is in range.
    unsafe { (*process(crate::cpu::percpu::current())).sig_mask }
}

/// Replaces the blocked mask of the running context.
pub fn set_current_sig_mask(mask: u64) {
    // SAFETY: as above.
    unsafe {
        (*process(crate::cpu::percpu::current())).sig_mask = mask;
    }
}

/// Every signal pending for the running context: its own thread-directed bits and its process's.
pub fn current_pending_signals() -> u64 {
    // SAFETY: single-threaded; the running context and its group are in range.
    unsafe {
        let current = crate::cpu::percpu::current();
        let context = &*process(current);
        context.sig_pending | (*process(context.group as usize)).sig_group_pending
    }
}

/// Clears `signum`'s bit from both pending sets the running context reads.
pub fn clear_current_pending(signum: u64) {
    // SAFETY: as above.
    unsafe {
        let current = crate::cpu::percpu::current();
        let context = &mut *process(current);
        let bit = 1u64 << (signum - 1);
        context.sig_pending &= !bit;
        let leader = &mut *process(context.group as usize);
        leader.sig_group_pending &= !bit;
    }
}

/// Marks `signum` pending on the running process's group: a process-directed signal.
pub fn raise_current_group(signum: u64) {
    // SAFETY: single-threaded; the running context and its group are in range.
    unsafe {
        let group = (*process(crate::cpu::percpu::current())).group as usize;
        (*process(group)).sig_group_pending |= 1u64 << (signum - 1);
    }
}

/// `kill(pid, sig)`: marks `signum` pending on the live process `pid`, or `Err(20)` (`ESRCH`).
pub fn raise_pid(pid: u64, signum: u64) -> Result<(), i64> {
    // SAFETY: single-threaded; every slot is in range.
    unsafe {
        for index in 0..MAX_PROCESSES {
            let target = &mut *process(index);
            if target.state == State::Free
                || target.state == State::Dead
                || target.pid == 0
                || target.pid != pid
            {
                continue;
            }
            target.sig_group_pending |= 1u64 << (signum - 1);
            return Ok(());
        }
    }
    Err(20)
}

/// True when `pid` names a process that has not been reaped — what `kill(pid, 0)` asks.
pub fn pid_exists(pid: u64) -> bool {
    // SAFETY: single-threaded; every slot is in range.
    unsafe {
        (0..MAX_PROCESSES).any(|index| {
            let target = &*process(index);
            target.state != State::Free
                && target.state != State::Dead
                && target.pid != 0
                && target.pid == pid
        })
    }
}

/// True when `tid` names a live context whose process is `tgid` — what `tgkill(tgid, tid, 0)`
/// asks before a signal is sent.
pub fn tid_owned_by(tgid: u64, tid: u64) -> bool {
    // SAFETY: single-threaded; every slot is in range and a group names a leader slot.
    unsafe {
        (0..MAX_PROCESSES).any(|index| {
            let target = &*process(index);
            if target.state == State::Free || target.state == State::Dead || target.tid != tid {
                return false;
            }
            (*process(target.group as usize)).pid == tgid
        })
    }
}

/// `tgkill(tgid, tid, sig)`: marks `signum` pending on the context `tid` of process `tgid`, or
/// `Err(20)` (`ESRCH`) when no such context belongs to that process.
pub fn raise_tid(tgid: u64, tid: u64, signum: u64) -> Result<(), i64> {
    // SAFETY: single-threaded; every slot is in range and a group names a leader slot.
    unsafe {
        for index in 0..MAX_PROCESSES {
            let target = &mut *process(index);
            if target.state == State::Free || target.state == State::Dead || target.tid != tid {
                continue;
            }
            let owner = (*process(target.group as usize)).pid;
            if owner != tgid {
                continue;
            }
            target.sig_pending |= 1u64 << (signum - 1);
            return Ok(());
        }
    }
    Err(20)
}

/// True when any context of the group led by `index` is running.
fn group_is_running(leader: usize) -> bool {
    // SAFETY: single-threaded; every index is in range.
    unsafe {
        (0..MAX_PROCESSES).any(|other| {
            let process = &*process(other);
            process.state == State::Running && process.group as usize == leader
        })
    }
}

/// How many contexts the process led by `leader` has, including its own.
fn group_threads(leader: usize) -> u64 {
    // SAFETY: single-threaded; every index is in range.
    unsafe {
        (0..MAX_PROCESSES)
            .filter(|index| {
                let process = &*process(*index);
                process.state != State::Free && process.group as usize == leader
            })
            .count() as u64
    }
}

/// `thread_create`: a second context in the running process
/// (`specs/threads.md` T4–T6).
///
/// The arguments have already been read out of the caller's memory by the syscall
/// layer, so everything that can fail here is a decision about the values: they are
/// all made before a slot is touched, and a refused call creates nothing (`T5`).
pub fn thread_create(entry: u64, stack: u64, argument: u64, flags: u64) -> u64 {
    if flags != 0 {
        return EINVAL;
    }
    // The code window is one huge page the loader mapped executable, so any entry
    // inside it runs; anything outside it would fault on the first instruction,
    // which is a program asking for a thread it cannot have rather than a thread
    // that dies.
    if entry < user::CODE_BASE || entry >= user::DATA_BASE {
        return EINVAL;
    }
    // The stack must be inside the window every process's stack lives in, and
    // 16-byte aligned, because that is the alignment `call` puts an argument block
    // at (`T5`).
    if stack < user::STACK_BASE || stack > user::STACK_TOP || stack & 0xF != 0 {
        return EINVAL;
    }

    // SAFETY: single-threaded; every index is in range.
    unsafe {
        let current = crate::cpu::percpu::current();
        let group = (*process(current)).group as usize;
        let pid = (*process(group)).pid;

        let mut slot = None;
        for index in 0..MAX_PROCESSES {
            if (*process(index)).state == State::Free {
                slot = Some(index);
                break;
            }
        }
        let Some(index) = slot else {
            return ENOMEM;
        };

        // One counter for both kinds, so a live context never shares an identifier
        // with another (`§3`).
        let tid = NEXT_PID;
        NEXT_PID += 1;

        let top = kernel_top(index);
        let rsp = entry_frame(top, entry, stack, argument);

        let process = &mut *process(index);
        process.state = State::Ready;
        broadcast_wake();
        process.cpu = NONE_CPU;
        // No pid: a thread is not a process, and this is the one field the rest of
        // the kernel reads to tell the two apart.
        process.pid = 0;
        process.tid = tid;
        process.group = group as u8;
        process.parent = 0;
        process.exit_value = 0;
        process.exit_faulted = false;
        process.wait = WaitFor::Child(0);
        process.resume = Resume::Frame;
        // No address space of its own: the group's is the one it runs in
        // (`T1`).
        process.space = None;
        process.kernel_top = top;
        process.rsp = rsp;
        process.user_rsp = 0;
        // No handles either: the group's table is the process's table, and a
        // thread reaches it through `handles()` (`T2`).
        process.handles = [OpenFile::EMPTY; MAX_HANDLES];
        process.blocked_reported = false;

        THREADS_CREATED += 1;

        console::print("[ofs-kernel] sched: thread tid ");
        console::print_dec(tid);
        console::print(" created in slot ");
        console::print_dec(index as u64);
        console::print(" of pid ");
        console::print_dec(pid);
        console::print(", entry ");
        console::print_hex(entry);
        console::print(", stack ");
        console::print_hex(stack);
        console::println("");

        console::print("[ofs-kernel] sched: pid ");
        console::print_dec(pid);
        console::print(" now has ");
        console::print_dec(group_threads(group));
        console::println(" thread(s)");

        tid
    }
}

/// `thread_yield`: gives the CPU to another ready context, if there is one
/// (`specs/threads.md` T13).
///
/// The same switch `block_until` uses, without a wait: this context stays ready, so
/// the next turn of the scan finds it. A yield that switched is counted, because
/// from ring 3 a yield that switched and a yield that returned at once both look
/// like zero.
pub fn thread_yield() -> u64 {
    // SAFETY: single-threaded, interrupts off (this is a syscall).
    unsafe {
        let current = crate::cpu::percpu::current();

        let Some(next) = next_ready(current) else {
            // Nothing is ready, so there is nothing to give the CPU to. Not
            // counted: the counter exists to compare against the switches, and a
            // yield with nowhere to go is not evidence about a yield that had
            // somewhere.
            return 0;
        };
        YIELDS += 1;

        {
            let cpu = crate::cpu::percpu::this() as u8;
            let process = &mut *process(current);
            if process.cpu != cpu {
                panic::panic_now("a yield left a context that is not on this CPU");
            }
            process.state = State::Ready;
            process.cpu = NONE_CPU;
            process.resume = Resume::Kernel;
        }

        prepare(next);
        SWITCHES += 1;
        YIELD_SWITCHES += 1;

        // The call returns here when this context is resumed; `ofs_switch` writes
        // this call's kernel stack pointer into `rsp` and releases the lock on the
        // way out. The release is inside the switch because this context is already
        // `Ready`: another CPU may resume it the moment the lock is free, and it
        // must find the stack pointer written first (`specs/smp.md` M4).
        ofs_switch(
            &mut (*process(current)).rsp,
            (*process(next)).rsp,
            (*process(next)).resume.code(),
        );
        KERNEL_LOCK.enter();
        0
    }
}

/// `thread_setaffinity(tid, mask)`: with one CPU there is nothing to store
/// (`specs/threads.md` T15).
///
/// The call answers anyway, because a program that sets an affinity and is refused
/// has to be able to tell that from one that was accepted; when there is a second
/// CPU the mask becomes a real constraint and the answer does not change.
pub fn thread_setaffinity(tid: u64, mask: u64) -> u64 {
    if mask & 1 == 0 {
        return EINVAL;
    }
    // SAFETY: single-threaded; every index is in range.
    unsafe {
        let group = (*process(crate::cpu::percpu::current())).group as usize;
        for index in 0..MAX_PROCESSES {
            let process = &*process(index);
            if process.state == State::Free || process.group as usize != group {
                continue;
            }
            if process.tid == tid {
                return 0;
            }
        }
    }
    ESRCH
}

/// Threads created, threads ended, yields that had somewhere to go, and the ones
/// that switched (`T18`).
pub fn thread_stats() -> (u64, u64, u64, u64) {
    // SAFETY: single-threaded.
    unsafe { (THREADS_CREATED, THREADS_ENDED, YIELDS, YIELD_SWITCHES) }
}

/// Forgets the thread counters, so a test reports on its own threads.
pub fn reset_thread_stats() {
    // SAFETY: single-threaded, and the previous test has finished.
    unsafe {
        THREADS_CREATED = 0;
        THREADS_ENDED = 0;
        YIELDS = 0;
        YIELD_SWITCHES = 0;
    }
}

/// Measures what an idle CPU costs, and that it can still be woken.
///
/// `specs/tickless.md` T10, T11, T13, T20. Every AP is parked in its scheduler loop
/// with nothing to run, which is the state the whole slice is about: before it, each
/// of them took a hundred timer interrupts a second describing the passage of a time
/// nobody was waiting for. The assertion is a number -- the APs' timer counts before
/// and after a hundred milliseconds in which the boot CPU's clock runs -- and then a
/// second number, the wake IPIs they answered afterwards, because a CPU that sleeps
/// through everything is a CPU this machine no longer has.
fn idle_silence_test(online: u32) {
    let aps = online as usize - 1;

    // Let the APs reach their loops.
    crate::time::enable_interrupts();
    crate::time::sleep_millis(30);

    let mut timers_before = [0u64; crate::cpu::percpu::MAX_CPUS];
    let mut wakes_before = [0u64; crate::cpu::percpu::MAX_CPUS];
    let mut parked = 0usize;
    let mut masked = 0usize;
    for index in 1..online as usize {
        timers_before[index] = crate::cpu::percpu::timer_ticks_of(index);
        wakes_before[index] = crate::cpu::percpu::wakes_of(index);
        if crate::cpu::percpu::is_parked(index) {
            parked += 1;
            if crate::cpu::percpu::parked_masked(index) {
                masked += 1;
            }
        }
    }
    if parked != aps || masked != aps {
        crate::panic::panic_now("an application processor is idle with its timer armed");
    }

    // A hundred milliseconds of a machine with nothing to do.
    let start = crate::time::ticks();
    crate::time::sleep_millis(100);
    let elapsed = crate::time::ticks().saturating_sub(start);
    let mut noisy = 0usize;
    for index in 1..online as usize {
        if crate::cpu::percpu::timer_ticks_of(index) > timers_before[index] {
            noisy += 1;
        }
    }
    console::print("[ofs-kernel] timer: ");
    console::print_dec(elapsed);
    console::print(" tick(s) idle, ");
    console::print_dec(noisy as u64);
    console::print(" of ");
    console::print_dec(aps as u64);
    console::print(" parked cpu(s) took a timer interrupt, ");
    console::print_dec(masked as u64);
    console::println(" parked with the timer masked");
    if noisy != 0 {
        crate::panic::panic_now("an idle cpu took a timer interrupt it had no deadline for");
    }
    // And the sleep was the hundred milliseconds it asked for. Ten ticks at 100 Hz.
    // This is the assertion that catches a `sleep_millis` whose conversion is off by
    // the tick length: the silence above would still look perfect, because the wait
    // would still have been a wait (`specs/tickless.md` T15).
    if elapsed < 10 {
        crate::panic::panic_now("a sleep of a hundred milliseconds returned before ten ticks");
    }

    // And they are still CPUs: one IPI each, answered.
    for index in 1..online as usize {
        crate::cpu::apic::send_wake(crate::cpu::percpu::apic_id(index));
    }
    let deadline = crate::time::ticks() + 50;
    let mut answered = 0usize;
    while crate::time::ticks() < deadline {
        answered = 0;
        for index in 1..online as usize {
            if crate::cpu::percpu::wakes_of(index) > wakes_before[index] {
                answered += 1;
            }
        }
        if answered == aps {
            break;
        }
        crate::time::sleep_millis(1);
    }
    console::print("[ofs-kernel] timer: ");
    console::print_dec(answered as u64);
    console::print(" of ");
    console::print_dec(aps as u64);
    console::println(" parked cpu(s) answered a wake ipi");
    if answered != aps {
        crate::panic::panic_now("a parked cpu did not answer its wake ipi");
    }
}

/// Brings up the other CPUs and reports what happened.
///
/// This is the last process test on purpose: everything before it runs on one
/// CPU, so a failure here is a failure in the SMP code and not in a scheduler
/// that suddenly has four of them (`specs/smp.md` §5).
pub fn smp_self_test(bi: &crate::bootinfo::BootInfo) {
    console::println("[ofs-kernel] smp self test");

    let info = match crate::acpi::apic_info(bi.acpi_rsdp) {
        Ok(info) => info,
        Err(_) => {
            crate::console::println("[ofs-kernel] smp: no madt, staying on one cpu");
            return;
        }
    };

    // Every counter read by this test is cleared before any AP exists, so what
    // the summary reports happened with the other CPUs online and not in the
    // single-CPU tests above (`specs/smp.md` §5).
    crate::time::disable_interrupts();
    KERNEL_LOCK.enter();
    crate::cpu::percpu::reset_evidence();
    KERNEL_LOCK.leave();

    let online = crate::cpu::smp::start_aps(&info);
    let enumerated = (info.apic_id_count as u32).min(crate::cpu::percpu::MAX_CPUS as u32);
    if online != enumerated || online < 2 {
        crate::panic::panic_now("not every CPU the firmware described came online");
    }

    // M1/M2 on the boot CPU: each AP checks the same two facts about itself
    // before it marks itself online in `ap_main`. The boot CPU's `%gs` base is
    // its own block too, not the one an AP left in the MSR.
    if crate::cpu::percpu::gs_base() != crate::cpu::percpu::block_addr(0) {
        crate::panic::panic_now("the boot CPU's %gs base is not its own block");
    }

    // --- idle is silent, and still reachable ---------------------------------
    idle_silence_test(online);

    // --- the lock, under load -------------------------------------------------
    //
    // `user/smp.asm` is four contexts of one process writing sixteen-byte blocks
    // into one pipe at once, plus a fifth context spinning so the table stays
    // oversubscribed. The pipe's ring is shared kernel state whose head is read,
    // changed and written back, so two CPUs inside `pipe_write` together lose or
    // duplicate bytes unless the kernel lock keeps them apart (`specs/smp.md` §5).
    //
    // Create the process and take the retirement baseline in the same critical
    // section: once the lock is released an AP may pick the context up, and the
    // run has to count it from zero (`specs/smp.md` M4, M13).
    KERNEL_LOCK.enter();
    reset_outcomes();
    if create(user::SMP_IMAGE, false).is_none() {
        crate::panic::panic_now("cannot create the smp test process");
    }
    let before = finished_count();
    KERNEL_LOCK.leave();
    let finished = run_since(before);

    // M14: the boot CPU halts through the same idle stack path as an AP once, so
    // every CPU has executed it before the counters are read. The APs reach it
    // from their scheduler loops; the tick window below gives all of them time to.
    //
    // The timer is armed for it, because it is one-shot now and this halt is not
    // inside the scheduler loop: a bare `hlt` with no deadline and no sleeper is a
    // halt nothing would ever end (`specs/tickless.md` T11, T13).
    crate::cpu::apic::arm_quantum();
    idle_wait();

    // M17, in the form a one-shot timer leaves it. Wall time used to *be* CPU 0's
    // timer count, so the old assertion ("the wall delta equals CPU 0's delta")
    // was a comparison of a number with itself; and while the timer was periodic
    // the two agreed because both counted the same interrupts. Neither is true now:
    // the clock is the TSC, and a one-shot timer armed for a 200 ms deadline fires
    // once, at the deadline. What the window still shows is that the deadline was
    // met and that every CPU's timer fired while its contexts were preempted
    // (`specs/tickless.md` T2, T11, T17). The rate itself is measured in the timer
    // self test, where one quantum is timed against the clock.
    let ticks_before = crate::time::ticks();
    let mut timers_before = [0u64; crate::cpu::percpu::MAX_CPUS];
    for index in 0..online as usize {
        timers_before[index] = crate::cpu::percpu::timer_ticks_of(index);
    }
    crate::time::enable_interrupts();
    crate::time::wait_until(ticks_before + 20);
    crate::time::disable_interrupts();
    let wall_delta = crate::time::ticks() - ticks_before;
    let cpu0_delta = crate::cpu::percpu::timer_ticks_of(0) - timers_before[0];
    let mut idle_timers = 0u32;
    for index in 1..online as usize {
        if crate::cpu::percpu::timer_ticks_of(index) > timers_before[index] {
            idle_timers += 1;
        }
    }
    console::print("[ofs-kernel] timer: ");
    console::print_dec(wall_delta);
    console::print(" tick(s) of wall time, ");
    console::print_dec(cpu0_delta);
    console::print(" timer interrupt(s) on cpu 0, ");
    console::print_dec(idle_timers as u64);
    console::print(" on ");
    console::print_dec(online as u64 - 1);
    console::println(" idle cpu(s)");
    // The deadline the wait armed must have been met, this CPU must have taken the
    // interrupt that ended it, and a CPU with no deadline must have taken none.
    //
    // That last one is what a one-shot timer buys and the reason this assertion
    // had to be rewritten: with a periodic tick every CPU took twenty interrupts
    // for twenty ticks of wall time whether it had anything to do or not, and the
    // old form of this check asserted exactly that. The APs have been idle since
    // the test program ended, so the only correct count for them is zero -- and a
    // periodic timer restored anywhere would fail here as well as in the idle test
    // (`specs/tickless.md` T11, T13, T17).
    if wall_delta < 20 {
        crate::panic::panic_now("the wait for twenty ticks returned early");
    }
    if cpu0_delta == 0 {
        crate::panic::panic_now("the timer armed for this wait never fired");
    }
    // One deadline, one interrupt. A one-shot timer programmed for the instant the
    // wait is waiting for fires there; the same timer programmed for a quantum
    // fires every 10 ms, which is what twenty ticks of wall time would show as
    // twenty interrupts on this CPU (`specs/tickless.md` T14). Two is the tolerance
    // for a quantum left armed by the halt just above, whose deadline had not yet
    // passed when the window opened.
    if cpu0_delta > 2 {
        crate::panic::panic_now("the timer fired once per tick instead of once for the deadline");
    }
    if idle_timers != 0 {
        crate::panic::panic_now("an idle cpu took a timer interrupt during the tick window");
    }

    // --- read and report one snapshot under the lock -------------------------
    KERNEL_LOCK.enter();

    let outcomes = outcomes();
    let mut clean = 0;
    for outcome in outcomes {
        console::print("[ofs-kernel] sched: pid ");
        console::print_dec(outcome.pid);
        if outcome.faulted {
            console::print(" faulted, vector ");
            console::println("");
            crate::panic::panic_now("the smp test process faulted instead of exiting");
        }
        console::print(" exited with status ");
        console::print_dec(outcome.value);
        console::println("");
        if outcome.value != 0 {
            crate::panic::panic_now("the smp test reported a failed check");
        }
        clean += 1;
    }
    // One process, five contexts: the leader, three writers and the spinner.
    if clean != 1 || finished != 5 {
        console::print("[ofs-kernel] sched: ");
        console::print_dec(finished as u64);
        console::println(" context(s) retired");
        crate::panic::panic_now("the smp test did not retire five contexts");
    }

    // --- per-CPU setup: one block, one AP stack, one TSS and three IST stacks -
    //
    // Every address is checked to be non-zero and distinct from the earlier
    // CPUs' before the marker claims the count: two CPUs sharing a stack or a
    // TSS is exactly the bug M12 forbids.
    let mut seen_blocks = [0u64; crate::cpu::percpu::MAX_CPUS];
    let mut seen_tss = [0u64; crate::cpu::percpu::MAX_CPUS];
    let mut seen_ist = [0u64; 3 * crate::cpu::percpu::MAX_CPUS];
    let mut seen_ist_count = 0usize;
    for index in 0..online as usize {
        let block = crate::cpu::percpu::block_addr(index);
        if block == 0 || seen_blocks[..index].contains(&block) {
            crate::panic::panic_now("two CPUs share a per-CPU block");
        }
        seen_blocks[index] = block;

        let tss = gdt::tss_base(index);
        if tss == 0 || seen_tss[..index].contains(&tss) {
            crate::panic::panic_now("two CPUs share a TSS");
        }
        seen_tss[index] = tss;

        for slot in 0..3 {
            let top = gdt::ist_stack_top(index, slot);
            if top == 0 || seen_ist[..seen_ist_count].contains(&top) {
                crate::panic::panic_now("two CPUs share an IST stack");
            }
            seen_ist[seen_ist_count] = top;
            seen_ist_count += 1;
        }
    }
    let mut seen_ap_stacks = [0u64; crate::cpu::percpu::MAX_CPUS];
    let mut ap_stacks = 0usize;
    for index in 1..online as usize {
        let top = crate::cpu::smp::ap_stack_top(index);
        if top == 0 || seen_ap_stacks[..ap_stacks].contains(&top) {
            crate::panic::panic_now("two application processors share a bring-up stack");
        }
        seen_ap_stacks[ap_stacks] = top;
        ap_stacks += 1;
    }
    console::print("[ofs-kernel] smp: per-cpu: ");
    console::print_dec(online as u64);
    console::print(" block(s), gs base ok, ");
    console::print_dec(ap_stacks as u64);
    console::print(" ap stack(s), ");
    console::print_dec(online as u64);
    console::print(" tss, ");
    console::print_dec(online as u64);
    console::println(" ist set");

    // --- how much of the machine actually took part ---------------------------
    //
    // `contexts` is the scheduler's: a context ran on that CPU. `contended` is
    // the lock's: two CPUs were in the kernel at the same time, which is the
    // only way a missing lock can lose a byte. `timer`, `preempted` and `halted`
    // are the per-CPU tick evidence: this CPU's timer fired, this CPU's own
    // running context was preempted, and this CPU halted rather than spinning.
    let mut used = 0u32;
    let mut preempted_total = 0u64;
    let mut preempted_cpus = 0u32;
    for index in 0..online as usize {
        let contexts = crate::cpu::percpu::contexts_of(index);
        if contexts > 0 {
            used += 1;
        }
        let interrupts = crate::cpu::percpu::interrupts_of(index);
        let timer = crate::cpu::percpu::timer_ticks_of(index);
        let preempted = crate::cpu::percpu::preemptions_of(index);
        let halted = crate::cpu::percpu::halts_of(index);
        if interrupts == 0 {
            crate::panic::panic_now("a CPU took no interrupt at all: its timer is not running");
        }
        if timer == 0 {
            crate::panic::panic_now("a CPU counted no timer interrupt of its own");
        }
        if halted == 0 {
            crate::panic::panic_now("a CPU never halted while it had nothing to run");
        }
        preempted_total += preempted;
        if preempted > 0 {
            preempted_cpus += 1;
        }
        console::print("[ofs-kernel] smp: cpu ");
        console::print_dec(index as u64);
        console::print(" ran ");
        console::print_dec(contexts);
        console::print(" context(s), took ");
        console::print_dec(interrupts);
        console::print(" interrupt(s), timer ");
        console::print_dec(timer);
        console::print(" tick(s), preempted ");
        console::print_dec(preempted);
        console::print(" context(s), halted ");
        console::print_dec(halted);
        console::print(" time(s), apic id ");
        console::print_dec(crate::cpu::percpu::apic_id(index) as u64);
        console::println("");
    }
    console::print("[ofs-kernel] smp: ");
    console::print_dec(preempted_total);
    console::print(" preemption(s) over ");
    console::print_dec(preempted_cpus as u64);
    console::println(" cpu(s)");

    let contended = crate::cpu::percpu::contended();
    let takes = crate::cpu::percpu::takes();
    console::print("[ofs-kernel] smp: ");
    console::print_dec(takes);
    console::print(" lock take(s), ");
    console::print_dec(contended);
    console::println(" contended");
    if used < 2 {
        crate::panic::panic_now("only one CPU ran a context: the test proved nothing about smp");
    }
    if contended == 0 {
        crate::panic::panic_now("the kernel lock was never contended: no two CPUs met");
    }
    if takes == 0 {
        crate::panic::panic_now("the kernel lock was never taken");
    }
    if preempted_total == 0 {
        crate::panic::panic_now("the timer never preempted a context while more than one CPU was online");
    }
    if preempted_cpus < 2 {
        crate::panic::panic_now("the timer only preempted on one CPU: preemption was not per CPU");
    }

    // M7: take the lock the summary already holds twice more, then release one
    // level at a time. The depth has to count 3, 2, 1 on the way out and the
    // last release has to leave it unlocked; a design that spun on itself would
    // never get past the second take.
    KERNEL_LOCK.enter();
    KERNEL_LOCK.enter();
    if crate::cpu::percpu::lock_depth() != 3 {
        crate::panic::panic_now("a nested kernel lock take did not count the depth");
    }
    KERNEL_LOCK.leave();
    if crate::cpu::percpu::lock_depth() != 2 {
        crate::panic::panic_now("releasing a nested kernel lock take unlocked too early");
    }
    KERNEL_LOCK.leave();
    if crate::cpu::percpu::lock_depth() != 1 {
        crate::panic::panic_now("releasing the inner lock takes left the outer one unlocked");
    }
    // The window seen from the other side: one CPU had a deadline and one CPU
    // fired. Under a periodic tick this said four, because the timer was an
    // interrupt every CPU took whether it had work or not (`specs/tickless.md`
    // T11, T13).
    let mut fired = 0u32;
    for index in 0..online as usize {
        if crate::cpu::percpu::timer_ticks_of(index) > timers_before[index] {
            fired += 1;
        }
    }
    console::print("[ofs-kernel] smp: timer(s) fired on ");
    console::print_dec(fired as u64);
    console::print(" of ");
    console::print_dec(online as u64);
    console::print(" cpu(s) during the tick window, ");
    console::print_dec(online as u64 - fired as u64);
    console::println(" with no deadline");
    KERNEL_LOCK.leave();
    if crate::cpu::percpu::lock_depth() != 0 {
        crate::panic::panic_now("the last kernel lock release left the lock held");
    }
    console::println("[ofs-kernel] smp: nested lock depth 3 -> 2 -> 1 -> 0, last release unlocked");

    // The other half of the same property, counted from the other side: every
    // interrupt this machine took from ring 3 found the lock free. The guard in the
    // dispatcher panics on the first one that does not, so a number here is the
    // evidence that the guard was reached at all -- an invariant nothing can violate
    // and nothing exercises is not a test (`specs/smp.md` M5).
    let mut ring3 = 0u64;
    for index in 0..online as usize {
        ring3 += crate::cpu::percpu::ring3_entries(index);
    }
    console::print("[ofs-kernel] smp: ");
    console::print_dec(ring3);
    console::print(" interrupt(s) from ring 3 found the kernel lock free on ");
    console::print_dec(online as u64);
    console::println(" cpu(s)");
    if ring3 == 0 {
        crate::panic::panic_now("no interrupt was ever taken from ring 3: the guard proved nothing");
    }
    console::println("[ofs-kernel] smp self test passed");
}

/// The scheduler loop an application processor runs after bring-up.
///
/// An AP has no work of its own: it takes contexts from the shared table when
/// there are any and halts when there are not, so an idle CPU costs no power and
/// contends for no lock (`specs/smp.md` M14). It never leaves the loop: the boot
/// CPU decides when the machine is done, and powers it off with every AP still
/// idling.
pub fn ap_run() -> ! {
    scheduler_loop(true);
    // Only the boot CPU's loop returns, and only for the `run` that asked for it.
    panic::panic_now("an application processor left the scheduler loop");
}

/// Contexts retired so far. The caller must hold the kernel lock, so the number
/// is one instant and can be paired with [`run_since`].
pub fn finished_count() -> u64 {
    // SAFETY: every write is under the lock, which the caller holds.
    unsafe { FINISHED }
}

/// Runs processes until every context ends, and returns how many retired since
/// `before`, which must have been read with the lock held in the same critical
/// section that made the work ready.
///
/// Keeping the baseline outside the run is what makes an SMP test count
/// contexts that another CPU picked up before the boot CPU reached this loop.
pub fn run_since(before: u64) -> usize {
    scheduler_loop(false);
    KERNEL_LOCK.enter();
    // SAFETY: every write is under the lock, which is held here.
    let after = unsafe { FINISHED };
    KERNEL_LOCK.leave();
    (after - before) as usize
}

/// Runs processes until the last one ends.
///
/// Returns how many processes ran to completion; their outcomes are available
/// through [`outcomes`].
pub fn run() -> usize {
    crate::time::disable_interrupts();
    KERNEL_LOCK.enter();
    let before = finished_count();
    KERNEL_LOCK.leave();
    run_since(before)
}

/// Where a CPU stands while it has nothing to run.
///
/// One stack per CPU, used only by the halt in [`scheduler_loop`]. It exists
/// because the interrupt that ends the wait pushes a frame, and a frame pushed on
/// the loop's own stack lands on the slot holding the return address the loop
/// needs when the next context ends (`specs/smp.md` M15). Standing somewhere else
/// keeps the loop's frame exactly as `ofs_sched_start` left it.
const IDLE_STACK_SIZE: usize = 16 * 1024;

#[repr(C, align(16))]
struct IdleStack([u8; IDLE_STACK_SIZE]);

const EMPTY_IDLE_STACK: IdleStack = IdleStack([0; IDLE_STACK_SIZE]);

static mut IDLE_STACKS: [IdleStack; crate::cpu::percpu::MAX_CPUS] =
    [EMPTY_IDLE_STACK; crate::cpu::percpu::MAX_CPUS];

fn idle_stack_top(cpu: usize) -> u64 {
    // SAFETY: `cpu` is this CPU's own number and the array is a static.
    unsafe {
        let stacks = &raw mut IDLE_STACKS;
        (*stacks)[cpu].0.as_mut_ptr() as u64 + IDLE_STACK_SIZE as u64
    }
}

/// Points this CPU at its idle stack. Called once per CPU, before its scheduler
/// loop can wait for anything.
pub fn init_idle_stack() {
    let top = idle_stack_top(crate::cpu::percpu::this() as usize);
    crate::cpu::percpu::set_idle_rsp(top);
}

/// Waits for the next interrupt standing on this CPU's idle stack.
///
/// Returns with interrupts off, which is the state the loop's next pass wants: it
/// takes the kernel lock and reads the table, and a tick arriving in between would
/// see a CPU that is halfway through deciding what to run.
fn idle_wait() {
    let top = crate::cpu::percpu::idle_rsp();
    if top == 0 {
        panic::panic_now("a CPU waited for work before it had an idle stack");
    }
    crate::cpu::percpu::count_halt();
    // SAFETY: `%rsp` is moved to this CPU's own idle stack for the duration of the
    // halt and restored before the block ends. The interrupt handler runs on the
    // idle stack, exactly as it would on a busy CPU, and no other code here touches
    // the memory the loop's frame occupies.
    unsafe {
        core::arch::asm!(
            "mov {saved}, rsp",
            "mov rsp, {top}",
            "sti",
            "hlt",
            "cli",
            "mov rsp, {saved}",
            saved = out(reg) _,
            top = in(reg) top,
            options(nostack, preserves_flags),
        );
    }
}

/// The loop every CPU runs between contexts, and the only way a context is
/// entered.
///
/// One entry point per CPU is what makes the way out a fixed thing: a context ends
/// or blocks, `leave` hands this CPU's saved continuation back, and the loop picks
/// the next one. A CPU that picked a context up in its interrupt handler instead
/// would have no continuation to come back to, because the frame it was standing on
/// when it made the decision belongs to the context it left
/// (`specs/smp.md` M15, M16).
///
/// The loop is also where "nothing to run" is decided, once, for every CPU: idle
/// and let the tick look again, or report that the machine is done, or name the
/// deadlock it found. An idle CPU halts with the lock released, so it costs no
/// power and keeps no other CPU out of the kernel.
pub fn scheduler_loop(is_ap: bool) {
    // A tick must not be able to arrive between "this process is running" and
    // "this process's address space is loaded". `on_tick` would then see a
    // process in the `Running` state while the CPU is still in the kernel's
    // tables, pick a different one, and resume it in the wrong address space.
    // The path into ring 3 carries `RFLAGS.IF` in the fabricated frame, so
    // interrupts come back on by themselves at the `iretq`.
    loop {
        crate::time::disable_interrupts();
        // A context that ended or blocked must have released the lock before it
        // returned to the loop. A leaked depth would otherwise turn every later
        // take on this CPU into a nested one and keep every other CPU waiting on
        // a ticket this CPU would never release (`specs/smp.md` M8).
        if crate::cpu::percpu::lock_depth() != 0 {
            panic::panic_now("a context entered the scheduler holding the kernel lock");
        }
        KERNEL_LOCK.enter();
        // Anything this CPU ended since the last turn is returned to the pool now,
        // on the loop's own stack rather than the stack the dying context was
        // standing on (`specs/resilience.md` §5.3).
        release_pending();
        if let Some(index) = pick_ready() {
            // SAFETY: `index` is in range, the lock is held, and this CPU is the
            // only one that will touch the context from here.
            unsafe {
                crate::cpu::percpu::set_running(true);
                prepare(index);
                let process = &*process(index);
                let (rsp, resume) = (process.rsp, process.resume);
                // A context is about to run on this CPU, so this CPU has a
                // deadline: the quantum it loses the CPU after. The timer is
                // one-shot and a previous decision may have masked it, so it is
                // armed here rather than assumed (`specs/tickless.md` T10, T11).
                crate::cpu::apic::arm_quantum();
                KERNEL_LOCK.leave();
                // Interrupts stay off across the entry: the fabricated ring-3
                // frame carries `RFLAGS.IF`, so they come back at the `iretq`.
                //
                // One entry point, and its return lands here: a context that ends
                // or blocks comes back through `ofs_sched_leave`, and the loop
                // looks at the table again (`specs/smp.md` M15).
                ofs_sched_enter(rsp, resume.code());
            }
            // Here when this CPU's last context ended or blocked.
            continue;
        }

        // Nothing ready on this CPU, so the lock goes back: what follows is the
        // pump, which writes to the console, and then a fresh decision.
        KERNEL_LOCK.leave();

        // No context runs on this CPU now: drop the address space it last loaded,
        // before its owner can end elsewhere and free it. Returning to the boot
        // code must leave the kernel's tables active.
        // SAFETY: interrupts are off and the kernel's tables map code and stack.
        unsafe { paging::load_cr3(paging::kernel_pml4()) };

        // A scripted keystroke is offered before the decision to sleep: this is
        // the moment the machine has nothing to run, which is exactly when a test
        // waiting for input should be answered (`specs/resilience.md` R8).
        crate::tty::pump();

        // What the rest of the machine is doing decides whether this is the end, a
        // wait, or a bug -- and it is decided under the lock, together with the
        // decision to park. That is the whole correctness of a tickless idle: a CPU
        // that read the table, released the lock, and only then halted could miss
        // the last context ending on another CPU, because that CPU would have found
        // it not yet parked and sent it nothing. One critical section, no gap.
        KERNEL_LOCK.enter();
        if pick_ready().is_some() {
            // Work appeared while the pump ran. Look again rather than park.
            KERNEL_LOCK.leave();
            continue;
        }
        // SAFETY: the lock is held, so the scan is one instant.
        let machine = machine_scan();

        // Every context has ended. On the boot CPU that is the end of the run its
        // caller asked for. An application processor stays in the loop instead:
        // "nothing has ended" is not "nothing will ever run again", because the
        // boot CPU creates the next test's process after the last one has been
        // reaped, and an AP that parked on that moment would sleep through every
        // later test and prove nothing about four CPUs pulling work
        // (`specs/smp.md` M16).
        if !is_ap && machine.finished() {
            KERNEL_LOCK.leave();
            return;
        }

        // Nothing is runnable, nothing is running, and what is left is waiting for
        // another context to wake it -- a child, or a pipe with no writer. No such
        // context exists, and no tick will make one (`specs/smp.md` M16). An input
        // waiter is not this case: the keyboard can wake it on its own.
        if machine.running == 0 && machine.waiting > 0 && machine.waiting_input == 0 {
            KERNEL_LOCK.leave();
            panic::panic_now("deadlock: every remaining context is blocked");
        }

        // Park: arm the timer if anything a tick could serve is still waiting, or
        // mask it and rely on the wake IPI (`specs/tickless.md` T11, T13, T20).
        let masked = park_timer(&machine);
        crate::cpu::percpu::set_parked(masked);
        KERNEL_LOCK.leave();
        idle_wait();
        crate::cpu::percpu::clear_parked();
    }
}

/// Decides this CPU's next deadline before it halts, and says whether it parked
/// with the timer masked.
///
/// A tick has two reasons to exist on an idle CPU: it wakes input waiters and it
/// runs the tty pump. With no input waiter there is no reason, and the timer is
/// masked -- the CPU halts until an IPI, the keyboard, or an arm from another CPU
/// (`specs/tickless.md` T13). This is the whole of "tickless": a machine waiting
/// for a keystroke takes no timer interrupt at all.
fn park_timer(machine: &Machine) -> bool {
    if machine.waiting_input > 0 {
        crate::cpu::apic::arm_quantum();
        false
    } else {
        crate::cpu::apic::mask_timer();
        true
    }
}


/// Process slots in use, and how many of those are zombies.
///
/// The stress test's account of what its loop left behind
/// (`specs/resilience.md` R12): a slot in use is a context nobody ended, and a
/// zombie is a child nobody waited for.
pub fn table_stats() -> (u64, u64) {
    let mut used = 0;
    let mut zombies = 0;
    for index in 0..MAX_PROCESSES {
        // SAFETY: single-threaded; the caller is a self test running before the
        // scheduler has any process of its own.
        let process = unsafe { &*process(index) };
        match process.state {
            State::Free => {}
            State::Zombie => {
                used += 1;
                zombies += 1;
            }
            _ => used += 1,
        }
    }
    (used, zombies)
}

/// Context switches made, and how many of them came from the timer.
///
/// The second number is the one that matters: a switch that happens because a
/// process called `proc_exit` proves nothing about preemption.
pub fn stats() -> (u64, u64) {
    // SAFETY: single-threaded.
    unsafe { (SWITCHES, PREEMPTIONS) }
}

/// Blocks that gave up the CPU inside a syscall, and input waits the timer ended.
///
/// A reader that spun instead of blocking would leave the first number still and a
/// wait that never happened would leave the second at zero (`specs/tty.md` T14).
pub fn block_stats() -> (u64, u64) {
    // SAFETY: single-threaded.
    unsafe { (BLOCKS, WAKES) }
}

/// Forgets the block and wake counts, so a test reports on its own processes.
pub fn reset_block_stats() {
    // SAFETY: single-threaded, and the previous test has finished.
    unsafe {
        BLOCKS = 0;
        WAKES = 0;
    }
}

/// Forgets the recorded outcomes, so a test reports on its own processes.
pub fn reset_outcomes() {
    // SAFETY: single-threaded, and the previous test has finished.
    unsafe {
        OUTCOME_COUNT = 0;
    }
}

/// The last process that ended, whether or not the array had room for it.
pub fn last_outcome() -> Outcome {
    // SAFETY: written under the same single-threaded rule as the array.
    unsafe { LAST_OUTCOME }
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

/// The self test for `fork` and `wait` (`specs/process-lifecycle.md` §6).
///
/// One process runs `user/fork.asm`, which forks, checks what each side can see,
/// waits, and exits 0. Everything a program cannot check is asserted here: that
/// no frame is shared, that the parent really blocked instead of spinning, and
/// that the fork left no frame behind.
pub fn fork_self_test() {
    console::println("[ofs-kernel] sched: fork and wait self test");

    // The first test's outcomes are still in the array; this one reports on its
    // own two processes, and a reader of the log wants them counted separately.
    // SAFETY: single-threaded, and the previous test has finished.
    unsafe {
        OUTCOME_COUNT = 0;
        BLOCKS = 0;
        WAKES = 0;
        FORKS = 0;
        EXECS = 0;
        EXEC_ATTEMPTS = 0;
    }

    let free_before = frame::stats().1;
    if create(user::FORK_IMAGE, false).is_none() {
        crate::panic::panic_now("cannot create the fork test process");
    }

    run();

    let outcomes = outcomes();
    let blocks = unsafe { BLOCKS };
    let forks = unsafe { FORKS };

    console::print("[ofs-kernel] sched: ");
    console::print_dec(forks);
    console::print(" fork(s), ");
    console::print_dec(blocks);
    console::println(" block(s)");

    if forks != 1 {
        crate::panic::panic_now("the fork test did not fork exactly once");
    }
    if outcomes.len() != 2 {
        crate::panic::panic_now("the fork test did not report two outcomes");
    }

    let mut parent = None;
    let mut child = None;
    for outcome in outcomes {
        console::print("[ofs-kernel] sched: pid ");
        console::print_dec(outcome.pid);
        console::print(" exited with status ");
        console::print_dec(outcome.value);
        if outcome.faulted {
            console::print(" (faulted)");
        }
        console::println("");

        if outcome.faulted {
            crate::panic::panic_now("a fork test process was killed by a fault");
        }
        match outcome.value {
            0 => parent = Some(outcome.pid),
            0x42 => child = Some(outcome.pid),
            _ => crate::panic::panic_now("a fork test process reported a failed check"),
        }
    }

    let (Some(parent), Some(child)) = (parent, child) else {
        crate::panic::panic_now("the fork test did not report a parent and a child");
    };
    if parent == child {
        crate::panic::panic_now("the child reported the parent's pid");
    }

    // L10: the child spins for several ticks, so the parent cannot have reached
    // its wait after the child had already ended. Zero blocks here means the wait
    // returned without ever giving up the CPU.
    if blocks == 0 {
        crate::panic::panic_now("the parent collected its child without ever blocking");
    }

    // L7, L11 and scheduler.md S19: the child's window and tables are back before
    // its status is collected, so the count is already even.
    let free_after = frame::stats().1;
    if free_after != free_before {
        console::print("[ofs-kernel] sched: frame count went from ");
        console::print_dec(free_before);
        console::print(" to ");
        console::print_dec(free_after);
        console::println("");
        crate::panic::panic_now("the fork test leaked frames");
    }

    console::print("[ofs-kernel] sched: frames returned, ");
    console::print_dec(free_after);
    console::println(" free");
    console::println("[ofs-kernel] sched: fork and wait self test passed");
}

/// Runs the `exec` test program and asserts what a program cannot.
///
/// The program proves the parts that need to be seen from ring 3: the arguments
/// arrived, the pid survived, the marker the previous image wrote is gone and the
/// registers it held are zero (`specs/exec.md` §5). What is left for the kernel is
/// arithmetic: one image was replaced, one attempt was refused, two processes
/// ended, and every frame they used came back.
pub fn exec_self_test() {
    console::println("[ofs-kernel] sched: exec self test");

    // SAFETY: single-threaded, and the previous test has finished.
    unsafe {
        OUTCOME_COUNT = 0;
        FORKS = 0;
        EXECS = 0;
        EXEC_ATTEMPTS = 0;
    }

    // Nothing here asserts that the parent blocked. Whether it did is timing: this
    // child has no reason to run long, so on a fast machine it has already ended
    // when its parent reaches `proc_wait`, and the wait returns without giving up
    // the CPU. That is a correct wait, not a missed one, and asserting otherwise
    // fails on the machine that is faster than the one it was written on -- which
    // is exactly what the first CI run of this slice did. Blocking is asserted
    // where it is deterministic: `fork_self_test`, whose child spins for several
    // timer ticks on purpose.

    // E16: the count before the first process exists. Every frame the test uses --
    // the parent's, the child's, and every frame of both address spaces -- has to be
    // free again when both have ended, or something was handed out and never asked
    // for back.
    let free_before = frame::stats().1;
    if create(user::EXEC_IMAGE, false).is_none() {
        crate::panic::panic_now("cannot create the exec test process");
    }

    run();

    let outcomes = outcomes();
    let execs = unsafe { EXECS };
    let attempts = unsafe { EXEC_ATTEMPTS };

    // E1 and E12: one image replaced, one attempt that named nothing refused. The
    // total is what a reader of the log can check against the program's own output.
    console::print("[ofs-kernel] sched: ");
    console::print_dec(execs);
    console::print(" exec(s), ");
    console::print_dec(attempts);
    console::println(" attempted");

    // The outcomes are printed before any counter is judged, so a failing run says
    // what the processes did before it says what the kernel expected them to do.
    let mut parent = None;
    let mut child = None;
    for outcome in outcomes {
        console::print("[ofs-kernel] sched: pid ");
        console::print_dec(outcome.pid);
        console::print(" exited with status ");
        console::print_dec(outcome.value);
        if outcome.faulted {
            console::print(" (faulted)");
        }
        console::println("");

        if outcome.faulted {
            crate::panic::panic_now("an exec test process was killed by a fault");
        }
        match outcome.value {
            0 => parent = Some(outcome.pid),
            // The image the child became, not the one it was: 0x42 is only reachable
            // through the new image's exit path.
            0x42 => child = Some(outcome.pid),
            _ => crate::panic::panic_now("an exec test process reported a failed check"),
        }
    }

    let (Some(parent), Some(child)) = (parent, child) else {
        crate::panic::panic_now("the exec test did not report a parent and a child");
    };
    if parent == child {
        crate::panic::panic_now("the exec test reported one pid for both processes");
    }

    if execs != 1 {
        crate::panic::panic_now("the exec test did not replace exactly one image");
    }
    // E12: the parent's refused call is the second attempt, and it happens after the
    // child's frames are back -- so a frame it allocated and did not return would
    // still be missing from the final count.
    if attempts != 2 {
        crate::panic::panic_now("the exec test did not report exactly two exec attempts");
    }

    let free_after = frame::stats().1;
    if free_after != free_before {
        console::print("[ofs-kernel] sched: frame count went from ");
        console::print_dec(free_before);
        console::print(" to ");
        console::print_dec(free_after);
        console::println("");
        crate::panic::panic_now("the exec test leaked frames");
    }

    console::print("[ofs-kernel] sched: frames returned, ");
    console::print_dec(free_after);
    console::println(" free");
    console::println("[ofs-kernel] sched: exec self test passed");
}

/// The self test for shared pages and demand fills (`specs/cow.md` §5).
///
/// The program proves what two processes can see of each other. What it cannot see
/// is asserted here: that the fork took no page frame, that the counters agree with
/// what the program did, and that every page came back when the last space died.
/// The stress run: the whole lifecycle in a loop, and an account of what it left.
///
/// `user/stress.asm` does the work and counts the iterations; this function takes
/// the five baselines of `specs/resilience.md` §3.4 before the loop and compares
/// them after it. That division is the point: a program cannot see the frame
/// allocator, the heap, the process table or the keystroke script, and a loop with
/// no observer can only report that it did not crash.
///
/// It runs last, after `P1 slice complete`, because the boot budget is a statement
/// about booting and a run of an hour is not a boot.
pub fn stress_self_test() {
    // The target the image was built with. Printed here, by the kernel, because the
    // program cannot say what it was assembled for in a way a reader could check
    // (`specs/resilience.md` R13).
    console::print("[ofs-kernel] stress: target ");
    console::print_dec(crate::user::stress_seconds());
    console::println(" s");

    // SAFETY: single-threaded, and every earlier test has finished.
    unsafe {
        OUTCOME_COUNT = 0;
        FORKS = 0;
        EXECS = 0;
        EXEC_ATTEMPTS = 0;
        BLOCKS = 0;
        WAKES = 0;
    }
    // The keystroke script is cleared rather than counted: nothing in the loop arms
    // one, so a count of what is left could only ever read zero, and a counter that
    // cannot move is not evidence (`specs/resilience.md` §5.1).
    crate::tty::disarm();

    let (_, free_before) = frame::stats();
    let heap_before = crate::mem::heap::check();
    let (slots_before, zombies_before) = table_stats();

    let leader = match create(user::STRESS_IMAGE, false) {
        Some(pid) => pid,
        None => crate::panic::panic_now("cannot create the stress test process"),
    };
    run();

    let (_, free_after) = frame::stats();
    let heap_after = crate::mem::heap::check();
    let (slots_after, zombies_after) = table_stats();

    // The loop ends a process per iteration, and only the last few of those fit in
    // the outcome array, so what is checked is the one process this test created:
    // it exits 0 only if every iteration it ran was clean. A fault is a different
    // matter and is checked wherever it appears, because a fault is never part of
    // the loop.
    let outcomes = outcomes();
    let mut found = false;
    for outcome in outcomes {
        if outcome.faulted {
            console::print("[ofs-kernel] sched: pid ");
            console::print_dec(outcome.pid);
            console::print(" faulted on vector ");
            console::print_dec(outcome.value);
            console::println("");
            crate::panic::panic_now("a process in the stress run faulted");
        }
    }
    // The array holds one record per slot, so a loop that ends hundreds of
    // processes stops being described by it almost at once. The last process to
    // end is the one this test created, and it is kept separately for exactly this
    // question (`specs/resilience.md` R12).
    let last = last_outcome();
    console::print("[ofs-kernel] sched: pid ");
    console::print_dec(last.pid);
    console::print(" exited with status ");
    console::print_dec(last.value);
    console::println("");
    if last.pid == leader && last.value == 0 && !last.faulted {
        found = true;
    }
    if !found {
        crate::panic::panic_now("the stress test's own process did not exit cleanly");
    }

    console::print("[ofs-kernel] stress: frames ");
    console::print_dec(free_before);
    console::print(" -> ");
    console::print_dec(free_after);
    console::print(", heap ");
    console::print_dec(heap_before.0);
    console::print("/");
    console::print_dec(heap_before.1);
    console::print(" -> ");
    console::print_dec(heap_after.0);
    console::print("/");
    console::print_dec(heap_after.1);
    console::print(", slots ");
    console::print_dec(slots_before);
    console::print("/");
    console::print_dec(slots_after);
    console::print(", zombies ");
    console::print_dec(zombies_before);
    console::print("/");
    console::print_dec(zombies_after);
    console::println("");

    // R12: four counters, compared one at a time, so a difference names itself.
    if free_after != free_before {
        console::print("[ofs-kernel] stress: frames went from ");
        console::print_dec(free_before);
        console::print(" to ");
        console::print_dec(free_after);
        console::println(" free");
        crate::panic::panic_now("the stress run leaked frames");
    }
    if heap_after != heap_before {
        crate::panic::panic_now("the stress run changed the heap");
    }
    if slots_after != 0 || zombies_after != 0 {
        crate::panic::panic_now("the stress run left a process slot or a zombie behind");
    }
    console::println("[ofs-kernel] stress self test passed");
}

pub fn cow_self_test() {
    console::println("[ofs-kernel] sched: cow self test");

    // The previous test's outcomes stay in the array; this one reports on its own.
    // SAFETY: single-threaded, and the previous test has finished.
    unsafe {
        OUTCOME_COUNT = 0;
        FORKS = 0;
        BLOCKS = 0;
        WAKES = 0;
        COW_SHARED = 0;
        COW_COPIED = 0;
        COW_FILLED = 0;
        FORK_FRAMES = 0;
    }

    let free_before = frame::stats().1;
    if create(user::COW_IMAGE, false).is_none() {
        crate::panic::panic_now("cannot create the cow test process");
    }
    run();

    let (shared, copied, filled) = cow_stats();
    let outcomes = outcomes();
    let forks = unsafe { FORKS };
    let fork_frames = unsafe { FORK_FRAMES };

    console::print("[ofs-kernel] sched: ");
    console::print_dec(shared);
    console::print(" frame(s) shared, ");
    console::print_dec(copied);
    console::print(" copied, ");
    console::print_dec(filled);
    console::println(" filled");
    console::print("[ofs-kernel] sched: fork took ");
    console::print_dec(fork_frames);
    console::print(" frame(s), all of them tables");
    console::println("");

    let mut outcomes_clean = 0;
    for outcome in outcomes {
        console::print("[ofs-kernel] sched: pid ");
        console::print_dec(outcome.pid);
        console::print(" exited with status ");
        console::print_dec(outcome.value);
        if outcome.faulted {
            console::print(" (faulted)");
        }
        console::println("");
        if outcome.faulted || outcome.value != 0 {
            crate::panic::panic_now("the cow test process reported a failed check");
        }
        outcomes_clean += 1;
    }

    // Two: the parent and the child it forked.
    if outcomes_clean != 2 || forks != 1 {
        crate::panic::panic_now("the cow test did not fork once and report two clean exits");
    }

    // C2: a fork shares what the parent has and takes nothing else. The tables are
    // the three of the new space and one page table per slot that has pages, which
    // for this program is two.
    if fork_frames > 6 {
        crate::panic::panic_now("the fork test took a frame that is not a page table");
    }
    if fork_frames < 3 {
        crate::panic::panic_now("the fork test took fewer frames than an address space needs");
    }

    // C1/C2: the fork shared the pages the program had, and no more.
    if shared == 0 {
        crate::panic::panic_now("the fork shared no pages at all");
    }
    // C4: both sides wrote the same cell, so the same page must have been copied
    // for each of them, and no other page was written by anybody.
    if copied != 2 {
        crate::panic::panic_now("the cow test did not copy one page for each side");
    }
    // D2/D5: every fill this program can account for, and no more. Three pages:
    // the parent's call frame and its 8 KiB probe (0x9ff000 and 0x9fe000), and the
    // child's 12 KiB probe (0x9fd000), which it inherited as a promise and first
    // touches through a syscall. A kernel that counted a page it did not fill, or
    // filled a page twice, or filled one without saying so, would move this number.
    if filled != 3 {
        console::print("[ofs-kernel] sched: the cow test filled ");
        console::print_dec(filled);
        console::println(" page(s), not 3");
        crate::panic::panic_now("the cow test did not fill exactly the pages it touched");
    }

    // C5, C6: every page the test took came back when the last space was destroyed.
    let free_after = frame::stats().1;
    if free_after != free_before {
        console::print("[ofs-kernel] sched: frame count went from ");
        console::print_dec(free_before);
        console::print(" to ");
        console::print_dec(free_after);
        console::println("");
        crate::panic::panic_now("the cow test leaked frames");
    }

    console::print("[ofs-kernel] sched: frames returned, ");
    console::print_dec(free_after);
    console::println(" free");

    // --- the faults the window must not answer ----------------------------
    // A program that is killed cannot report anything, so the only witness is the
    // kernel: these two print a line, fault, and a line they must never reach.
    // One faults past every segment of a slot, the other outside every slot; the
    // first is an absent page and the second is not the process's at all, and both
    // must end the process (`specs/cow.md` P2, P3).
    // SAFETY: single-threaded, and the previous phase has finished.
    unsafe {
        OUTCOME_COUNT = 0;
        COW_SHARED = 0;
        COW_COPIED = 0;
        COW_FILLED = 0;
    }

    let free_before = frame::stats().1;
    if create(user::PAGEGAP_IMAGE, false).is_none() {
        crate::panic::panic_now("cannot create the page gap test process");
    }
    if create(user::PAGEOUTSIDE_IMAGE, false).is_none() {
        crate::panic::panic_now("cannot create the outside window test process");
    }

    run();

    let mut faulted = 0;
    for outcome in crate::sched::outcomes() {
        console::print("[ofs-kernel] sched: pid ");
        console::print_dec(outcome.pid);
        if !outcome.faulted {
            console::print(" exited with status ");
            console::print_dec(outcome.value);
            console::println("");
            crate::panic::panic_now("a page the window does not cover did not end the process");
        }
        console::print(" faulted, vector ");
        console::print_dec(outcome.value);
        console::println("");
        // A page fault, and only a page fault: any other vector would mean the
        // read never happened and the process died of something else.
        if outcome.value != 14 {
            crate::panic::panic_now("a page the window does not cover ended a process with the wrong vector");
        }
        faulted += 1;
    }
    if faulted != 2 {
        crate::panic::panic_now("the two faulting programs did not both end");
    }

    // A fault the window cannot answer must not allocate anything: no page was
    // filled and no page was copied for either process (`P2`, `P3`).
    let (shared, copied, filled) = cow_stats();
    if shared != 0 || copied != 0 {
        crate::panic::panic_now("a fault the window cannot answer shared or copied a page");
    }
    // Their own stack pages are the only fills: each program called `say` once
    // before the fault.
    if filled != 2 {
        crate::panic::panic_now("a fault the window cannot answer filled a page it should not have");
    }

    let free_after = frame::stats().1;
    if free_after != free_before {
        crate::panic::panic_now("the faulting programs leaked frames");
    }

    console::println("[ofs-kernel] cow self test passed");
}

/// The self test for regions, `mmap` and `munmap` (`specs/vma.md` §5).
///
/// Two runs of `user/vm.asm`, and the second is the one that counts. The first run
/// is what makes the heap big enough to hold 131 072 page states — the arena never
/// gives a frame back (`specs/heap.md`) — so a frame count compared across it would
/// be a measurement of the allocator's first growth, not of the mappings. The
/// second run makes the same requests against an arena that already has room, and
/// only there does "the frames came back" mean the ranges gave theirs back.
///
/// Everything the program cannot see is asserted here: how many mappings were
/// created and removed, how many pages were filled, and that each run ended with
/// one clean parent and two children killed by a page fault.
pub fn vm_self_test() {
    console::println("[ofs-kernel] sched: vm self test");

    let mut after_first = None;
    for run_index in 0..2 {
        // SAFETY: single-threaded, and the previous run has finished.
        unsafe {
            OUTCOME_COUNT = 0;
            MAPS = 0;
            UNMAPS = 0;
            COW_SHARED = 0;
            COW_COPIED = 0;
            COW_FILLED = 0;
        }

        let free_before = frame::stats().1;
        let heap_before = crate::mem::heap::check();

        if create(user::VM_IMAGE, false).is_none() {
            crate::panic::panic_now("cannot create the vm test process");
        }
        run();

        let free_after = frame::stats().1;
        let heap_after = crate::mem::heap::check();
        let (shared, copied, filled) = cow_stats();
        let (maps, unmaps) = unsafe { (MAPS, UNMAPS) };

        console::print("[ofs-kernel] sched: vm run ");
        console::print_dec(run_index + 1);
        console::print(": ");
        console::print_dec(maps);
        console::print(" mapping(s), ");
        console::print_dec(unmaps);
        console::print(" removed, ");
        console::print_dec(filled);
        console::print(" page(s) filled, ");
        console::print_dec(copied);
        console::print(" copied, ");
        console::print_dec(shared);
        console::print(" shared, frames ");
        console::print_dec(free_before);
        console::print(" -> ");
        console::print_dec(free_after);
        console::print(", heap ");
        console::print_dec(heap_before.0);
        console::print("/");
        console::print_dec(heap_before.1);
        console::print(" -> ");
        console::print_dec(heap_after.0);
        console::print("/");
        console::print_dec(heap_after.1);
        console::println("");

        // --- the outcomes ---------------------------------------------------
        let outcomes = outcomes();
        let mut parent_clean = 0u64;
        let mut killed = 0u64;
        for outcome in outcomes {
            console::print("[ofs-kernel] sched: pid ");
            console::print_dec(outcome.pid);
            if outcome.faulted {
                console::print(" faulted, vector ");
                console::print_dec(outcome.value);
                console::println("");
                if outcome.value != 14 {
                    crate::panic::panic_now("a vm test process died of something other than a page fault");
                }
                killed += 1;
            } else {
                console::print(" exited with status ");
                console::print_dec(outcome.value);
                console::println("");
                if outcome.value != 0 {
                    crate::panic::panic_now("the vm test process reported a failed check");
                }
                parent_clean += 1;
            }
        }
        // One program that exited cleanly, and the two children it forked: the
        // hole reader and the one that exec'd (`specs/vma.md` V6, V9, V11).
        if parent_clean != 1 || killed != 2 {
            crate::panic::panic_now("the vm test did not end with one clean exit and two faults");
        }

        // --- the counters ---------------------------------------------------
        // Four mappings the program made: three it placed itself or asked for, and
        // the half-gigabyte promise. The five refusals are not mappings and must not
        // be counted, which is also what makes this number a check on the refusals.
        if maps != 4 {
            crate::panic::panic_now("the vm test did not make exactly four mappings");
        }
        // Six ranges given back: the middle page of the first mapping, its two
        // halves, the second mapping, the fixed one and the big one. The seventh
        // `munmap` names a range that is already gone and must be refused.
        if unmaps != 6 {
            crate::panic::panic_now("the vm test did not remove exactly six ranges");
        }
        // Four pages the program asked for, filled on first touch, and one the
        // kernel wrote for `exec`: its argument block, on the child's new stack. A
        // mapping that filled its pages eagerly would move this number by 131 072.
        if filled != 5 {
            crate::panic::panic_now("the vm test did not fill exactly the pages it touched");
        }
        // Exactly one page copied: the parent's `.bss`, the first time the kernel
        // stores a child's status into it. The fork shared that page read-only, and
        // the store is the write that separates them -- the same path the cow test
        // proves, reached here because a `proc_wait` writes into the caller's memory
        // (`specs/cow.md` C4). Neither child wrote to a shared page before it died,
        // so a second copy would be a write nobody asked for.
        if copied != 1 {
            crate::panic::panic_now("the vm test did not copy exactly the page a wait wrote into");
        }
        if shared == 0 {
            crate::panic::panic_now("the vm test forked and shared nothing");
        }

        if run_index == 1 {
            // V6, V7, V12: the same requests against an arena that already has the
            // room, so both counters must land exactly where the first run left
            // them. A range that kept a frame, or a page table that was emptied and
            // not freed, moves one of the two.
            let (free_first, heap_first) = after_first.expect("the first run recorded itself");
            if free_after != free_first {
                console::print("[ofs-kernel] sched: frames went from ");
                console::print_dec(free_first);
                console::print(" to ");
                console::print_dec(free_after);
                console::println(" free between two identical runs");
                crate::panic::panic_now("the vm test leaked frames");
            }
            if heap_after != heap_first {
                console::print("[ofs-kernel] sched: heap went from ");
                console::print_dec(heap_first.0);
                console::print("/");
                console::print_dec(heap_first.1);
                console::print(" to ");
                console::print_dec(heap_after.0);
                console::print("/");
                console::print_dec(heap_after.1);
                console::println(" between two identical runs");
                crate::panic::panic_now("the vm test changed the heap");
            }
        } else {
            after_first = Some((free_after, heap_after));
        }
    }

    console::println("[ofs-kernel] vm self test passed");
}

/// Runs the user-mode Linux ABI test (`user/linux.asm`) and checks its outcomes.
///
/// The program exits 0 on success, and its six children end with deterministic statuses:
/// one terminated by SIGTERM (143, faulted), one caught-SIGSEGV child exiting 77, one
/// uncaught-SIGSEGV child (139, faulted), one fork-inheritance child exiting 0, one
/// bad-rt_sigreturn child (139, faulted), and one SIGKILL child (137, faulted).
pub fn linux_abi_self_test() {
    console::println("[ofs-kernel] linux: user-mode self test");

    // SAFETY: single-threaded, and previous tests have finished.
    unsafe {
        OUTCOME_COUNT = 0;
    }

    if create_linux(user::LINUX_IMAGE, false).is_none() {
        crate::panic::panic_now("cannot create the Linux ABI test process");
    }
    run();

    let outcomes = outcomes();
    for outcome in outcomes {
        console::print("[ofs-kernel] linux: pid ");
        console::print_dec(outcome.pid);
        if outcome.faulted {
            console::print(" faulted, value ");
            console::print_dec(outcome.value);
            console::println("");
        } else {
            console::print(" exited with status ");
            console::print_dec(outcome.value);
            console::println("");
        }
    }

    let expected: [(u64, bool); 7] = [
        (143, true),
        (77, false),
        (139, true),
        (0, false),
        (139, true),
        (137, true),
        (0, false),
    ];
    if outcomes.len() != expected.len() {
        crate::panic::panic_now("the Linux ABI test produced the wrong number of outcomes");
    }
    for (index, outcome) in outcomes.iter().enumerate() {
        let (value, faulted) = expected[index];
        if outcome.value != value || outcome.faulted != faulted {
            console::print("[ofs-kernel] linux: outcome ");
            console::print_dec(index as u64);
            console::print(" was ");
            console::print_dec(outcome.value);
            console::print(" faulted ");
            console::print_dec(outcome.faulted as u64);
            console::print(", expected ");
            console::print_dec(value);
            console::print(" faulted ");
            console::print_dec(faulted as u64);
            console::println("");
            crate::panic::panic_now("the Linux ABI test reported a failed check");
        }
    }
    console::print("[ofs-kernel] linux: user-mode self test passed: ");
    console::print_dec(outcomes.len() as u64);
    console::println(" processes ended as expected");
}

/// How many pages the last cow test shared, copied and filled.
pub fn cow_stats() -> (u64, u64, u64) {
    // SAFETY: single-threaded, and the counts are only read after the test.
    unsafe { (COW_SHARED, COW_COPIED, COW_FILLED) }
}

/// The self test for threads (`specs/threads.md` §5).
///
/// Two processes run: `user/thread.asm`, whose leader creates four threads for what
/// only two contexts at a time can check, and `user/threadfault.asm`, whose thread
/// executes an invalid instruction. Everything a program cannot see is asserted
/// here: that every thread created also ended, that every yield that had somewhere
/// to go switched, that the fault ended the process rather than the thread, and that
/// each process reported one outcome however many contexts it had.
pub fn thread_self_test() {
    console::println("[ofs-kernel] thread self test");
    reset_outcomes();
    reset_thread_stats();

    let free_before = frame::stats().1;

    if create(user::THREAD_IMAGE, false).is_none() {
        crate::panic::panic_now("cannot create the thread test process");
    }
    // And one whose thread faults, which has to end the process that owns it rather
    // than the thread alone (`T10`).
    if create(user::THREADFAULT_IMAGE, false).is_none() {
        crate::panic::panic_now("cannot create the faulting thread test process");
    }

    run();

    let (created, ended, yields, switched) = thread_stats();
    console::print("[ofs-kernel] sched: ");
    console::print_dec(created);
    console::print(" thread(s) created, ");
    console::print_dec(ended);
    console::print(" ended, ");
    console::print_dec(yields);
    console::print(" yield(s), ");
    console::print_dec(switched);
    console::println(" switched");

    let outcomes = outcomes();
    console::print("[ofs-kernel] sched: ");
    console::print_dec(outcomes.len() as u64);
    console::println(" outcome(s) from the thread tests");
    let mut clean = 0;
    let mut faulted = 0;
    let mut vector = 0;
    for outcome in outcomes {
        console::print("[ofs-kernel] sched: pid ");
        console::print_dec(outcome.pid);
        if outcome.faulted {
            console::print(" faulted, vector ");
            console::print_dec(outcome.value);
            faulted += 1;
            vector = outcome.value;
        } else {
            console::print(" exited with status ");
            console::print_dec(outcome.value);
            clean += 1;
        }
        console::println("");
        if !outcome.faulted && outcome.value != 0 {
            crate::panic::panic_now("the thread test reported a failed check");
        }
    }
    // Three: the thread test's child (which the test forks to have something to
    // wait for), the thread test itself, and the process whose thread faults.
    if outcomes.len() != 3 || clean != 2 {
        crate::panic::panic_now("the thread tests did not report two clean exits and one fault");
    }
    // #UD, and the whole process with it: a fault in a thread is the process's
    // fault, and the recorded vector says so (`T10`).
    if faulted != 1 || vector != 6 {
        crate::panic::panic_now("a fault in a thread did not end its process with vector 6");
    }

    // A thread that ended and a thread that never ended are the same number if
    // nothing counts them separately.
    if created != ended {
        crate::panic::panic_now("a thread was created and never ended");
    }
    if created != 5 {
        crate::panic::panic_now("the thread tests did not create five threads");
    }
    // The worker's yields are all made while the main thread is spinning on a flag,
    // so each of them has somewhere to go and each of them must switch. A yield that
    // returned without switching would leave the two numbers different.
    if yields == 0 || switched != yields {
        crate::panic::panic_now("a yield returned without switching to a ready context");
    }

    let free_after = frame::stats().1;
    if free_after != free_before {
        console::print("[ofs-kernel] sched: frame count went from ");
        console::print_dec(free_before);
        console::print(" to ");
        console::print_dec(free_after);
        console::println("");
        crate::panic::panic_now("the thread test leaked frames");
    }

    console::print("[ofs-kernel] sched: frames returned, ");
    console::print_dec(free_after);
    console::println(" free");
    console::println("[ofs-kernel] thread self test passed");
}
