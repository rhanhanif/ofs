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
use core::sync::atomic::{AtomicBool, Ordering};

use crate::console;
use crate::fs::{OpenFile, MAX_HANDLES};
use crate::cpu::gdt;
use crate::cpu::idt::InterruptFrame;
use crate::mem::address_space::{
    slot_name, AddressSpace, Page, SLOT_PAGES, TABLE_SLOTS, WINDOW_SLOTS,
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

struct Process {
    state: State,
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
    /// This process's open files. The handle owns the offset, the entry owns the
    /// bytes, so `fork` copies the table and both processes keep reading where they
    /// were (`specs/ramfs.md` F7).
    handles: [OpenFile; MAX_HANDLES],
    /// Whether the first block on input has been printed. A shell blocks for every
    /// character it reads, and a log line per keystroke buries the transcript that
    /// line is meant to sit beside; the counter is the per-block evidence
    /// (`specs/tty.md` T4).
    blocked_reported: bool,
}

impl Process {
    const EMPTY: Self = Self {
        state: State::Free,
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
        handles: [OpenFile::EMPTY; MAX_HANDLES],
        blocked_reported: false,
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
///
/// Atomic, not a plain flag: it is written immediately before a wait loop that
/// halts, and a store the compiler is free to sink past that loop is a storm of
/// switches taken out of a process that has already ended (`specs/tty.md` T4).
static RUNNING: AtomicBool = AtomicBool::new(false);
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
/// Frames the last fork took, which must all be page tables (`specs/cow.md` C2).
static mut FORK_FRAMES: u64 = 0;

/// The frame `exec` enters a new image through.
///
/// Not on the process's own kernel stack, where every other entry frame lives: the
/// caller *is* that process, and the top of its kernel stack is the frame the
/// syscall that reached `exec` is still running on (`specs/exec.md` E10).
static mut EXEC_FRAME: InterruptFrame = InterruptFrame::ZERO;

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

    /*
     * Saves the current kernel continuation into `*%rdi`, then enters another
     * process. `%rsi` is the stack to enter and `%rdx` says how: zero means an
     * interrupt frame, which is handed to `ofs_isr_return`, and anything else
     * means a kernel continuation, which is popped here.
     *
     * The call returns only when this process is resumed: someone else's
     * `ofs_resume_kernel` pops this image and `ret`s to the instruction after
     * this call. On the first pass that instruction never runs, because control
     * has already left for the next process.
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
    mov rsp, rsi
    test rdx, rdx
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

    /* Enters a kernel continuation saved by `ofs_switch`. Never returns. */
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
    /// Saves the current kernel continuation and enters another process. Returns
    /// only when this process is resumed.
    fn ofs_switch(save: *mut u64, next: u64, kind: u64);
    fn ofs_resume_kernel(rsp: u64) -> !;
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
        CURRENT = 0;
        RUNNING.store(false, Ordering::SeqCst);
    }

    // The MSRs the syscall instruction uses are configured once; which stack the
    // stub lands on is per process and set on every switch.
    syscall::init();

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

    // D1: the stack is a promise, not a frame. A program touches the few pages at
    // the top of it, and the pages it never touches cost nothing at all
    // (`specs/cow.md` D1).
    for page in 0..SLOT_PAGES {
        space.promise_page(2, page, true, false);
    }

    let top = kernel_top(index);
    let rsp = entry_frame(top, loaded.entry, user::STACK_TOP, 0);

    // SAFETY: single-threaded; the slot was Free and `index` is in range.
    unsafe {
        let process = &mut *process(index);
        process.state = State::Ready;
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
        let (top, group) = {
            let process = &mut *process(index);
            process.state = State::Running;
            CURRENT = index;
            (process.kernel_top, process.group as usize)
        };

        // Both paths into the kernel from ring 3 use this stack: the interrupt
        // gate through the TSS, and the syscall stub through its own global. It is
        // per context, so a thread's syscall cannot land on another thread's
        // stack (`specs/threads.md` T7).
        gdt::set_kernel_stack(top);
        syscall::set_kernel_stack(top);

        // The address space belongs to the group, not to the context: a thread
        // shares the one its process built, and the only thing the switch has to
        // decide is which table to load (`T1`).
        if let Some(space) = (*process(group)).space.as_ref() {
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

impl Process {
    /// Returns the slot to the pool, holding nothing of the context that used it.
    ///
    /// The kernel stack is not freed, because it was never allocated per context:
    /// the arena holds one for every slot for the whole run, and a slot that comes
    /// back is a stack the next `entry_frame` writes from the top again.
    fn release(&mut self) {
        self.state = State::Free;
        self.pid = 0;
        self.tid = 0;
        self.group = 0;
        self.parent = 0;
        self.exit_value = 0;
        self.exit_faulted = false;
        self.wait = WaitFor::Child(0);
        self.resume = Resume::Frame;
        self.rsp = 0;
        self.handles = [OpenFile::EMPTY; MAX_HANDLES];
        self.blocked_reported = false;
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
    // SAFETY: single-threaded; every index is in range.
    unsafe {
        let leader = match retire {
            Retire::Thread => {
                // A thread owns a stack and nothing else: no space to free, no
                // parent to tell, no children to hand over. Its slot is free the
                // moment the CPU has left it (`specs/threads.md` T8).
                (*process(dying)).release();
                THREADS_ENDED += 1;
                return;
            }
            Retire::Process { leader } => leader,
        };

        if dying != leader {
            // The context that faulted was a thread: the process it was part of is
            // what ends, but this thread ended too (`specs/threads.md` T10).
            (*process(dying)).release();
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
                child.release();
            } else if child.state != State::Free {
                child.parent = 0;
            }
        }

        let process = &mut *process(leader);
        if parent == 0 {
            process.release();
        } else {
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
/// The caller has already marked it `Dead`; this picks the next context, loads it,
/// retires the dead one, and never returns (`specs/scheduler.md` S16).
fn leave(dying: usize, retire: Retire) -> ! {
    // SAFETY: called with interrupts off on a single CPU, and every index is in
    // range.
    unsafe {
        // A context blocked on input is woken by the scheduler, not by another
        // context ending, so an empty ready set is not necessarily a deadlock: idle
        // until a reader can run (`specs/tty.md` T5). `RUNNING` is cleared first so
        // the tick does not also try to switch away from a context that is already
        // dead.
        if next_ready(dying).is_none() && input_waiter_exists() {
            // The scheduler is out of the way until a reader exists to run.
            RUNNING.store(false, Ordering::SeqCst);
            loop {
                if next_ready(dying).is_some() {
                    break;
                }
                if crate::kbd::pending() > 0 {
                    // A character exists, so the reading context can be made
                    // runnable right here. Waiting for the tick instead would be a
                    // wait on a tick that cannot arrive: the loop below halts with
                    // interrupts on, but a character that is *already* in the ring
                    // leaves this loop spinning with them off
                    // (`specs/tty.md` T5).
                    wake_input_waiters();
                    if next_ready(dying).is_none() {
                        panic::panic_now("deadlock: a character is waiting and no reader can take it");
                    }
                    break;
                }
                // Nothing to hand over: sleep until a key raises the keyboard's
                // line or the tick comes round. The count is atomic, so this test
                // cannot be hoisted out of the loop.
                crate::time::enable_interrupts();
                // SAFETY: halting with interrupts enabled returns on the next
                // interrupt, and a key raises the keyboard's line as the byte is
                // queued in the controller.
                core::arch::asm!("hlt", options(nomem, nostack));
                crate::time::disable_interrupts();
            }
            RUNNING.store(true, Ordering::SeqCst);
        }

        match next_ready(dying) {
            Some(index) => {
                // Load the next address space first, then free the one we are
                // leaving.
                prepare(index);
                finish(dying, retire);
                SWITCHES += 1;
                // SAFETY: `index` was just made running, and this call does not
                // return.
                resume_saved(index)
            }
            None => {
                // Every other context has ended too. A blocked one left here could
                // never be woken, so it is a deadlock and saying so is better than
                // returning to a kernel that thinks it is done.
                if any_waiting() {
                    panic::panic_now("deadlock: every remaining context is blocked");
                }
                // Return to the kernel through its own address space, so the dying
                // process's tables can be freed safely. Interrupts are still off
                // here, which is what `finish` needs; they are switched back on
                // before leaving, because the kernel code that called `run` was
                // running with them on and did not agree to give them up.
                RUNNING.store(false, Ordering::SeqCst);
                CURRENT = 0;
                paging::load_cr3(paging::kernel_pml4());
                finish(dying, retire);
                crate::time::enable_interrupts();
                ofs_sched_leave()
            }
        }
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
            }
        }
    }
}

/// True when some process is blocked on input, which the timer can still wake.
///
/// The state matters as much as the reason: a process that has ended keeps the
/// reason it last blocked with, and counting that as a waiter would make the
/// scheduler idle for a reader that is itself dead.
fn input_waiter_exists() -> bool {
    // SAFETY: single-threaded; every index is in range.
    unsafe {
        (0..MAX_PROCESSES).any(|index| {
            let process = &*process(index);
            process.state == State::Waiting && process.wait == WaitFor::Input
        })
    }
}

/// True when some process is blocked and could still be woken.
fn any_waiting() -> bool {
    // SAFETY: single-threaded; every index is in range.
    unsafe {
        (0..MAX_PROCESSES).any(|index| (*process(index)).state == State::Waiting)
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
        if !RUNNING.load(Ordering::SeqCst) {
            return None;
        }
        let current = CURRENT;
        // Only a process that was actually running is preempted. A waiting one
        // can be standing on this very stack -- the idle loop that blocks inside
        // a call halts with its own frame on it -- and marking that process ready
        // would make a wait that has no character behind it schedulable, which is
        // the spin T4 forbids wearing a delay. Such a process is resumed by a
        // wake and by nothing else.
        if (*process(current)).state != State::Running {
            return None;
        }
        let next = next_ready(current)?;

        let running = &mut *process(current);
        running.state = State::Ready;
        running.resume = Resume::Frame;
        running.rsp = frame;

        PREEMPTIONS += 1;
        SWITCHES += 1;
        prepare(next);
        match (*process(next)).resume {
            Resume::Frame => Some((*process(next)).rsp),
            // The blocked syscall resumes on its own kernel stack; the interrupt
            // frame this handler is standing on belongs to the process that was
            // interrupted and stays saved on that process's stack.
            Resume::Kernel => resume_saved(next),
        }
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
        let process = &*process(CURRENT);
        (CURRENT, process.group as usize)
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
            thread.release();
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
        let current = CURRENT;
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
        let group = (*process(CURRENT)).group as usize;
        &mut (*process(group)).handles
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
        let current = CURRENT;
        // The group's pid, so a thread that blocks says which process it is
        // blocking for rather than "pid 0".
        let pid = (*process((*process(current)).group as usize)).pid;
        let next = {
            let process = &mut *process(current);
            process.state = State::Waiting;
            process.wait = reason;
            match next_ready(current) {
                Some(next) => Some(next),
                None => {
                    // Nothing else can run. For a child that is a deadlock worth
                    // naming; an input waiter, though, is woken by the timer, so
                    // this process idles on its own kernel stack instead
                    // (`specs/tty.md` T4). A parent waiting for a child that is
                    // itself waiting for input is the same case.
                    if !input_waiter_exists() {
                        panic::panic_now("deadlock: nothing can run while a context waits");
                    }
                    None
                }
            }
        };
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

        let Some(next) = next else {
            // Idle rather than switch: there is no one to switch to, and the one
            // thing that can end this wait is a character arriving. The condition
            // is the ring's own atomic count, not this process's state: a plain
            // read of `state` in a loop is a read the compiler may hoist out of
            // the loop, which turns the wait into a spin that never notices its
            // own end (`specs/tty.md` T4).
            while crate::kbd::pending() == 0 {
                crate::time::enable_interrupts();
                // SAFETY: halting with interrupts enabled returns on the next
                // interrupt; the timer arrives at least every 10 ms and a key
                // raises the keyboard's line as soon as one is pressed.
                core::arch::asm!("hlt", options(nomem, nostack));
                crate::time::disable_interrupts();
            }
            (*process(current)).state = State::Running;
            return;
        };

        prepare(next);

        let current_process = &mut *process(current);
        current_process.resume = Resume::Kernel;
        // The call returns here when this process is resumed; see the doc comment.
        //
        // The last argument is the *next* process's kind, not this one's: the next
        // process may be an ordinary ready process with an interrupt frame, and
        // resuming a frame as if it were a continuation pops the frame as
        // registers and returns to whatever the stack happens to hold.
        ofs_switch(
            &mut current_process.rsp,
            (*process(next)).rsp,
            (*process(next)).resume.code(),
        );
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
        let Some((slot, index)) = AddressSpace::locate(at) else {
            return false;
        };
        let frame = match space.page(slot, index) {
            Page::Promise { .. } => match space.fill_page(slot, index) {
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
            Page::Private { .. } | Page::Shared { .. } => {
                match space.page_phys(slot, index) {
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
        let current = CURRENT;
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
        for page in 0..SLOT_PAGES {
            space.promise_page(2, page, true, false);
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
        // have been in that range is a self-inflicted overwrite. One static is
        // enough because one CPU can only have one process inside `exec`, and the
        // frame is dead the moment `iretq` has popped it.
        let frame_address = (&raw mut EXEC_FRAME) as u64;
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
        // takes (`E10`).
        ofs_resume_frame(frame_address)
    }
}

/// `proc_fork`: copies the running process and returns the child's pid in the
/// parent. The child does not return from here at all — it is entered through the
/// frame built below, with 0 in `%rax` (`specs/process-lifecycle.md` L1–L7).
pub fn fork_current(args: &syscall::SyscallArgs) -> u64 {
    // SAFETY: single-threaded, interrupts off (called from the syscall path).
    unsafe {
        let current = CURRENT;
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
        let tables_allowed = (TABLE_SLOTS + WINDOW_SLOTS) as u64;
        if tables_taken > tables_allowed {
            space.destroy();
            panic::panic_now("fork took a frame that is not a page table");
        }

        // C3, stated as an assertion because a writable shared page is a fork that
        // is wrong only until someone writes: every page two spaces now map must be
        // read-only in both, and its count must say how many spaces that is.
        for slot in 0..WINDOW_SLOTS {
            for index in 0..SLOT_PAGES {
                let (parent_page, child_page) = (parent_space.page(slot, index), space.page(slot, index));
                let (parent_phys, child_phys) = match (parent_page, child_page) {
                    (Page::Shared { .. }, Page::Shared { .. }) => {
                        let (Some(a), Some(b)) =
                            (parent_space.page_phys(slot, index), space.page_phys(slot, index))
                        else {
                            space.destroy();
                            panic::panic_now("fork shared a page with no frame behind it");
                        };
                        (a, b)
                    }
                    (Page::Private { .. }, _) => {
                        space.destroy();
                        panic::panic_now("fork left the parent's page writable");
                    }
                    (Page::Absent, Page::Absent) | (Page::Promise { .. }, Page::Promise { .. }) => {
                        continue
                    }
                    _ => {
                        space.destroy();
                        panic::panic_now("fork copied the parent's window instead of sharing it");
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
        // L7a: the same entries at the same offsets, in the child's own table. The
        // body is shared, the position in it is not.
        child.handles = (*process(current)).handles;
        // A copied handle is one more holder: a pipe stays open until every copy
        // has closed or ended (`specs/pipe.md` P11).
        crate::fs::inherit_handles(&child.handles);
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
        for slot in 0..WINDOW_SLOTS {
            let mut pages = 0u64;
            for page_index in 0..SLOT_PAGES {
                if let (Some(a), Some(b)) = (
                    parent_space.page_phys(slot, page_index),
                    child_space.page_phys(slot, page_index),
                ) {
                    debug_assert_eq!(a, b, "fork gave the child a different frame");
                    pages += 1;
                }
            }
            shared += pages;
            console::print(", ");
            console::print(slot_name(slot));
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
    let (group, pid) = unsafe { ((*process(CURRENT)).group as usize, current_pid()) };
    let Some((slot, index)) = AddressSpace::locate(address) else {
        return false;
    };
    // SAFETY: single-threaded, and `group` is an index into the table.
    let space = unsafe { (*process(group)).space.as_mut() };
    let Some(space) = space else {
        return false;
    };

    match space.page(slot, index) {
        Page::Promise { .. } if !present => match space.fill_page(slot, index) {
            Some(frame) => {
                report_page(false, address, pid, frame);
                // The page was not present a moment ago and the CPU may have
                // cached that translation.
                paging::flush_tlb_current();
                true
            }
            // Out of frames, or a slot table that could not be allocated: the
            // process dies rather than resuming an instruction that faults again.
            None => false,
        },
        Page::Shared { writable: true, .. } if present && write => {
            match space.copy_page(slot, index) {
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
        let group = (*process(CURRENT)).group as usize;
        let Some(space) = (*process(group)).space.as_mut() else {
            return false;
        };
        let mut address = paging::page_base(start);
        while address < end {
            let Some((slot, index)) = AddressSpace::locate(address) else {
                return false;
            };
            let pid = current_pid();
            match space.page(slot, index) {
                Page::Absent => return false,
                Page::Promise { .. } => {
                    let Some(frame) = space.fill_page(slot, index) else {
                        return false;
                    };
                    report_page(false, address, pid, frame);
                    // Nothing is loaded differently, but the current space's TLB
                    // may hold the not-present translation for a page its own
                    // process is about to read through a syscall.
                    paging::flush_tlb_current();
                }
                Page::Private { .. } => {}
                Page::Shared { writable, .. } if for_write && writable => {
                    let Some(frame) = space.copy_page(slot, index) else {
                        return false;
                    };
                    report_page(true, address, pid, frame);
                    paging::flush_tlb_current();
                }
                // Read-only for this process: the caller's writability check
                // turns the write into `-EFAULT`, which is the answer a program
                // that tried to have the kernel write to its code should get.
                Page::Shared { .. } => {}
            }
            address += paging::PAGE_SIZE;
        }
    }
    true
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
pub fn current_pid() -> u64 {
    // SAFETY: single-threaded, and the group of the running context is in range.
    unsafe {
        let context = &*process(CURRENT);
        if context.pid != 0 {
            context.pid
        } else {
            (*process(context.group as usize)).pid
        }
    }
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
        let current = CURRENT;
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
        let current = CURRENT;

        let Some(next) = next_ready(current) else {
            // Nothing is ready, so there is nothing to give the CPU to. Not
            // counted: the counter exists to compare against the switches, and a
            // yield with nowhere to go is not evidence about a yield that had
            // somewhere.
            return 0;
        };
        YIELDS += 1;

        {
            let process = &mut *process(current);
            process.state = State::Ready;
            process.resume = Resume::Kernel;
        }

        prepare(next);
        SWITCHES += 1;
        YIELD_SWITCHES += 1;

        // The call returns here when this context is resumed; `ofs_switch` writes
        // this call's kernel stack pointer into `rsp` on the way out.
        ofs_switch(
            &mut (*process(current)).rsp,
            (*process(next)).rsp,
            (*process(next)).resume.code(),
        );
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
        let group = (*process(CURRENT)).group as usize;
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
        RUNNING.store(true, Ordering::SeqCst);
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
    if fork_frames > (TABLE_SLOTS + WINDOW_SLOTS) as u64 {
        crate::panic::panic_now("the fork test took a frame that is not a page table");
    }
    if fork_frames < TABLE_SLOTS as u64 {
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
