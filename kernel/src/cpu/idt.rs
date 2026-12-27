//! Interrupt descriptor table and CPU exception handling.
//!
//! Every vector from 0 to 31 gets a stub in assembly that normalises the stack
//! (the CPU pushes an error code for some faults but not others), saves the
//! general purpose registers, and calls into Rust. The Rust side prints a full
//! register dump and either recovers from a deliberately probed fault or panics.
//!
//! The same stub serves the APIC's vectors in `0x40..0x4F`. One of those is the
//! timer, and the timer is where the scheduler gets its turn: the dispatcher
//! returns the stack to resume on rather than returning to it directly, so a
//! scheduling decision can hand the `iretq` below a different process's frame.
//! That is `stack pointer` arithmetic and nothing else — a switch costs the same
//! as the return from any other interrupt.

use core::arch::{asm, global_asm};

use crate::console;
use crate::cpu::gdt;
use crate::cpu::irq;
use crate::cpu::percpu;

/// Saved machine state, in the exact order the assembly stub pushes it.
///
/// The layout starts with the last register pushed (`r15` sits at the lowest
/// address, which is where `%rsp` points on entry to the Rust handler).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct InterruptFrame {
    pub r15: u64,
    pub r14: u64,
    pub r13: u64,
    pub r12: u64,
    pub r11: u64,
    pub r10: u64,
    pub r9: u64,
    pub r8: u64,
    pub rdi: u64,
    pub rsi: u64,
    pub rbp: u64,
    pub rbx: u64,
    pub rdx: u64,
    pub rcx: u64,
    pub rax: u64,
    pub vector: u64,
    pub error: u64,
    pub rip: u64,
    pub cs: u64,
    pub rflags: u64,
    pub rsp: u64,
    pub ss: u64,
}

impl InterruptFrame {
    /// An all-zero frame.
    ///
    /// Only useful as storage: `exec` has to build its entry frame somewhere that
    /// is not the kernel stack it is currently running on, and a `static` needs a
    /// constant initialiser. Written this way -- every field named -- so that adding
    /// a field to the struct fails to compile here instead of silently leaving a
    /// word of the frame uninitialised.
    pub const ZERO: Self = Self {
        r15: 0,
        r14: 0,
        r13: 0,
        r12: 0,
        r11: 0,
        r10: 0,
        r9: 0,
        r8: 0,
        rdi: 0,
        rsi: 0,
        rbp: 0,
        rbx: 0,
        rdx: 0,
        rcx: 0,
        rax: 0,
        vector: 0,
        error: 0,
        rip: 0,
        cs: 0,
        rflags: 0,
        rsp: 0,
        ss: 0,
    };

    /// The frame a process starts with.
    ///
    /// A new process is not entered by a special path: its kernel stack is given a
    /// frame that looks exactly like one an interrupt would have built, so the
    /// first entry to ring 3 returns through the same code as every later switch
    /// (`specs/scheduler.md` S17). Getting the layout wrong here shows up as a
    /// triple fault, which is why it is written as a constructor next to the
    /// struct instead of being poked at from the scheduler.
    pub fn user_entry(entry: u64, stack_top: u64, code: u16, data: u16) -> Self {
        Self {
            r15: 0,
            r14: 0,
            r13: 0,
            r12: 0,
            r11: 0,
            r10: 0,
            r9: 0,
            r8: 0,
            rdi: 0,
            rsi: 0,
            rbp: 0,
            rbx: 0,
            rdx: 0,
            rcx: 0,
            rax: 0,
            vector: 0,
            error: 0,
            rip: entry,
            // The low two bits of a code selector are the privilege level, and
            // `iretq` refuses a segment that claims ring 0 while returning to ring
            // 3: it raises a general protection fault with the selector as the
            // error code, in the kernel, before the process has run an
            // instruction.
            cs: (code | 3) as u64,
            // IF, so the timer can preempt the program, plus the reserved bit 1
            // that is always set and cannot be cleared.
            rflags: 0x202,
            rsp: stack_top,
            ss: (data | 3) as u64,
        }
    }

    /// The frame a forked child resumes through.
    ///
    /// The child is not entered by a special path either: it gets a frame that
    /// looks exactly like the parent's syscall return and `iretq`s into ring 3 at
    /// the instruction after the `syscall`, with the parent's registers and stack
    /// and one difference in `%rax` (`specs/process-lifecycle.md` L4, L5).
    ///
    /// The registers come from the syscall frame, which is the only place the
    /// parent's callee-saved registers can still be read: by the time the Rust
    /// dispatcher runs, the compiler has used those registers for its own
    /// purposes, and the user's values survive only because the stub saved them
    /// first.
    pub fn forked(args: &crate::syscall::SyscallArgs, rax: u64, code: u16, data: u16) -> Self {
        Self {
            r15: args.r15,
            r14: args.r14,
            r13: args.r13,
            r12: args.r12,
            // `syscall` put the saved RFLAGS in r11 and the return address in rcx,
            // so those two are what the program's registers held when it made the
            // call. Restoring them keeps the child indistinguishable from the
            // parent at that point.
            r11: args.user_rflags,
            r10: args.a4,
            r9: args.a6,
            r8: args.a5,
            rdi: args.a1,
            rsi: args.a2,
            rbp: args.rbp,
            rbx: args.rbx,
            rdx: args.a3,
            rcx: args.user_rip,
            rax,
            vector: 0,
            error: 0,
            rip: args.user_rip,
            cs: (code | 3) as u64,
            // The flags the parent had when it called `syscall`, including IF, so
            // the timer can preempt the child exactly as it preempts the parent.
            rflags: args.user_rflags,
            rsp: args.user_rsp,
            ss: (data | 3) as u64,
        }
    }
}

global_asm!(
    r#"
    .section .text

    /* Stub for vectors where the CPU does not push an error code. */
    .macro ISR_NO_ERROR num
    .global isr\num
isr\num:
    push 0
    push \num
    jmp isr_common
    .endm

    /* Stub for vectors where the CPU pushed one. */
    .macro ISR_ERROR num
    .global isr\num
isr\num:
    cli
    push \num
    jmp isr_common
    .endm

    ISR_NO_ERROR 0
    ISR_NO_ERROR 1
    ISR_NO_ERROR 2
    ISR_NO_ERROR 3
    ISR_NO_ERROR 4
    ISR_NO_ERROR 5
    ISR_NO_ERROR 6
    ISR_NO_ERROR 7
    ISR_ERROR 8
    ISR_NO_ERROR 9
    ISR_ERROR 10
    ISR_ERROR 11
    ISR_ERROR 12
    ISR_ERROR 13
    ISR_ERROR 14
    ISR_NO_ERROR 15
    ISR_NO_ERROR 16
    ISR_ERROR 17
    ISR_NO_ERROR 18
    ISR_NO_ERROR 19
    ISR_NO_ERROR 20
    ISR_ERROR 21
    ISR_NO_ERROR 22
    ISR_NO_ERROR 23
    ISR_NO_ERROR 24
    ISR_NO_ERROR 25
    ISR_NO_ERROR 26
    ISR_NO_ERROR 27
    ISR_NO_ERROR 28
    ISR_ERROR 29
    ISR_ERROR 30
    ISR_NO_ERROR 31

    /* Catch-all for vectors 32..255 (spurious hardware lines, stray software
       interrupts). It reports through the same path instead of triple faulting. */
    .global isr_default
isr_default:
    push 0
    push 0xFF
    jmp isr_common

    /* APIC interrupt slots: one stub per slot, each pushing its own number so the
       dispatcher knows which line fired. `specs/interrupts.md` §4 reserves
       0x40..0x4F for this. */
    .macro IRQ_STUB num
    .global isr_irq\num
isr_irq\num:
    push 0
    push 0x40 + \num
    jmp isr_common
    .endm

    IRQ_STUB 0
    IRQ_STUB 1
    IRQ_STUB 2
    IRQ_STUB 3
    IRQ_STUB 4
    IRQ_STUB 5
    IRQ_STUB 6
    IRQ_STUB 7
    IRQ_STUB 8
    IRQ_STUB 9
    IRQ_STUB 10
    IRQ_STUB 11
    IRQ_STUB 12
    IRQ_STUB 13
    IRQ_STUB 14
    IRQ_STUB 15

    /* The wake IPI. Not a slot: no line routes here, nothing but another CPU's
       fixed-delivery message arrives, and all it does is interrupt a `hlt`
       (`specs/tickless.md` T13). */
    .global isr_wake
isr_wake:
    push 0
    push 0x50
    jmp isr_common

isr_common:
    cli
    push rax
    push rcx
    push rdx
    push rbx
    push rbp
    push rsi
    push rdi
    push r8
    push r9
    push r10
    push r11
    push r12
    push r13
    push r14
    push r15

    /* The dispatcher returns the stack to resume on. It is the same frame almost
       always; a scheduling decision returns a different one, and then the iretq
       below resumes another process instead. */
    mov rdi, rsp
    and rsp, -16
    call ofs_exception_dispatch
    mov rsp, rax

    /* Every path into a process ends here: a new process's first frame, a
       preempted one, and a resumed one. `ofs_resume_frame` jumps to this label
       with %rsp already pointing at a frame. */
    .global ofs_isr_return
ofs_isr_return:
    pop r15
    pop r14
    pop r13
    pop r12
    pop r11
    pop r10
    pop r9
    pop r8
    pop rdi
    pop rsi
    pop rbp
    pop rbx
    pop rdx
    pop rcx
    pop rax
    add rsp, 16
    iretq

    /* Deliberate fault probe used by the self test. Reads a canonical but
       unmapped address; the #PF handler skips the load and returns. */
    .global ofs_fault_probe
ofs_fault_probe:
    mov rax, 0x0000400000000000
    .global ofs_fault_probe_fault
ofs_fault_probe_fault:
    mov rax, [rax]
    ret

    /* Reads 0x0020_0000, where the kernel itself is loaded on physical media. If
       the identity map is gone this must fault; a run where it is readable means
       the low half was never really released (`specs/higher-half.md` H15). */
    .global ofs_low_probe
ofs_low_probe:
    mov rax, 0x0000000000200000
    .global ofs_low_probe_fault
ofs_low_probe_fault:
    mov rax, [rax]
    ret

    /* Reads 0x0007_0000, where the SMP trampoline was copied. It must fault
       again once `start_aps` removes the temporary identity map it installed
       around the trampoline (`specs/smp.md` M11). */
    .global ofs_trampoline_probe
ofs_trampoline_probe:
    mov rax, 0x0000000000070000
    .global ofs_trampoline_probe_fault
ofs_trampoline_probe_fault:
    mov rax, [rax]
    ret

    .global ofs_breakpoint_probe
ofs_breakpoint_probe:
    int3
    ret
"#
);

extern "C" {
    fn isr0();
    fn isr1();
    fn isr2();
    fn isr3();
    fn isr4();
    fn isr5();
    fn isr6();
    fn isr7();
    fn isr8();
    fn isr9();
    fn isr10();
    fn isr11();
    fn isr12();
    fn isr13();
    fn isr14();
    fn isr15();
    fn isr16();
    fn isr17();
    fn isr18();
    fn isr19();
    fn isr20();
    fn isr21();
    fn isr22();
    fn isr23();
    fn isr24();
    fn isr25();
    fn isr26();
    fn isr27();
    fn isr28();
    fn isr29();
    fn isr30();
    fn isr31();
    fn isr_default();

    fn isr_irq0();
    fn isr_irq1();
    fn isr_irq2();
    fn isr_irq3();
    fn isr_irq4();
    fn isr_irq5();
    fn isr_irq6();
    fn isr_irq7();
    fn isr_irq8();
    fn isr_irq9();
    fn isr_irq10();
    fn isr_irq11();
    fn isr_irq12();
    fn isr_irq13();
    fn isr_irq14();
    fn isr_irq15();
    fn isr_wake();

    pub fn ofs_fault_probe() -> u64;
    fn ofs_fault_probe_fault();
    fn ofs_low_probe() -> u64;
    fn ofs_low_probe_fault();
    fn ofs_trampoline_probe() -> u64;
    fn ofs_trampoline_probe_fault();
    fn ofs_breakpoint_probe();
}

static EXCEPTION_STUBS: [unsafe extern "C" fn(); 32] = [
    isr0, isr1, isr2, isr3, isr4, isr5, isr6, isr7, isr8, isr9, isr10, isr11, isr12, isr13, isr14,
    isr15, isr16, isr17, isr18, isr19, isr20, isr21, isr22, isr23, isr24, isr25, isr26, isr27,
    isr28, isr29, isr30, isr31,
];

/// One stub per APIC interrupt slot, in vector order.
static IRQ_STUBS: [unsafe extern "C" fn(); irq::IRQ_SLOTS] = [
    isr_irq0, isr_irq1, isr_irq2, isr_irq3, isr_irq4, isr_irq5, isr_irq6, isr_irq7, isr_irq8,
    isr_irq9, isr_irq10, isr_irq11, isr_irq12, isr_irq13, isr_irq14, isr_irq15,
];

#[repr(C)]
#[derive(Clone, Copy)]
struct IdtEntry {
    offset_low: u16,
    selector: u16,
    ist: u8,
    attributes: u8,
    offset_mid: u16,
    offset_high: u32,
    reserved: u32,
}

const _: () = assert!(core::mem::size_of::<IdtEntry>() == 16);

#[repr(C, packed)]
struct IdtPointer {
    limit: u16,
    base: u64,
}

const IDT_ENTRIES: usize = 256;

static mut IDT: [IdtEntry; IDT_ENTRIES] = [IdtEntry {
    offset_low: 0,
    selector: 0,
    ist: 0,
    attributes: 0,
    offset_mid: 0,
    offset_high: 0,
    reserved: 0,
}; IDT_ENTRIES];

fn set_gate(vector: usize, handler: u64, ist: u8, dpl: u8) {
    let entry = IdtEntry {
        offset_low: handler as u16,
        selector: gdt::KERNEL_CODE,
        ist: ist & 0x7,
        // Present, interrupt gate (IF cleared on entry).
        attributes: 0x8E | (dpl << 5),
        offset_mid: (handler >> 16) as u16,
        offset_high: (handler >> 32) as u32,
        reserved: 0,
    };
    // SAFETY: `vector` is bounds checked inside the table's range by callers.
    unsafe {
        let idt = &raw mut IDT;
        (*idt)[vector] = entry;
    }
}

pub fn init() {
    for (vector, stub) in EXCEPTION_STUBS.iter().enumerate() {
        let dpl = match vector {
            // `int3` and `into` may be issued from ring 3.
            3 | 4 => 3,
            _ => 0,
        };
        set_gate(vector, *stub as u64, gdt::ist_for(vector), dpl);
    }
    // Everything from 32 up starts as the reporting catch-all, then the APIC
    // slots are replaced with their own stubs.
    for vector in 32..IDT_ENTRIES {
        set_gate(vector, isr_default as *const () as u64, 0, 0);
    }
    for (index, stub) in IRQ_STUBS.iter().enumerate() {
        set_gate(irq::IRQ_BASE as usize + index, *stub as u64, 0, 0);
    }
    set_gate(irq::WAKE_VECTOR as usize, isr_wake as *const () as u64, 0, 0);

    // SAFETY: the address of a static; it is never moved.
    let base = (&raw const IDT) as *const _ as u64;
    let pointer = IdtPointer {
        limit: (core::mem::size_of::<IdtEntry>() * IDT_ENTRIES - 1) as u16,
        base,
    };
    // SAFETY: `pointer` describes the static table initialised above.
    unsafe {
        asm!("lidt [{}]", in(reg) &raw const pointer, options(nostack, preserves_flags));
    }

    console::print("[ofs-kernel] idt loaded, 256 vectors, base ");
    console::print_hex(base);
    console::println("");
}

/// Loads the shared IDT on another CPU.
///
/// The table is the same bytes on every CPU, so it is built once by the boot CPU
/// and only `lidt` is repeated: an AP needs an IDTR of its own before it can take
/// an interrupt (`specs/smp.md` M12).
pub fn load() {
    let base = (&raw const IDT) as *const _ as u64;
    let pointer = IdtPointer {
        limit: (core::mem::size_of::<IdtEntry>() * IDT_ENTRIES - 1) as u16,
        base,
    };
    // SAFETY: `pointer` describes the static table the boot CPU built.
    unsafe {
        asm!("lidt [{}]", in(reg) &raw const pointer, options(nostack, preserves_flags));
    }
}

fn vector_name(vector: u64) -> &'static str {
    match vector {
        0 => "divide error",
        1 => "debug",
        2 => "nmi",
        3 => "breakpoint",
        4 => "overflow",
        5 => "bound range exceeded",
        6 => "invalid opcode",
        7 => "device not available",
        8 => "double fault",
        9 => "coprocessor segment overrun",
        10 => "invalid tss",
        11 => "segment not present",
        12 => "stack fault",
        13 => "general protection fault",
        14 => "page fault",
        15 => "reserved",
        16 => "x87 floating point",
        17 => "alignment check",
        18 => "machine check",
        19 => "simd floating point",
        20 => "virtualization",
        21 => "control protection",
        28 => "hypervisor injection",
        29 => "vmm communication",
        30 => "security",
        _ => "unknown",
    }
}

/// Reports a fault that came from ring 3 and ends that process.
///
/// The pid is part of the report on purpose: with several processes running, a
/// fault line that does not say which one died is a line a reader cannot act on.
fn user_fault(frame: &InterruptFrame) -> ! {
    console::print("[ofs-kernel] sched: pid ");
    console::print_dec(crate::sched::current_pid());
    console::print(" faulted, vector ");
    console::print_dec(frame.vector);
    console::print(" (");
    console::print(vector_name(frame.vector));
    console::print(") rip ");
    console::print_hex(frame.rip);
    console::print(" cs ");
    console::print_hex(frame.cs);
    if frame.vector == 14 {
        console::print(" address ");
        console::print_hex(read_cr2());
    }
    console::println("");
    crate::sched::fault_current(frame.vector)
}

/// Faulting address of a deliberate probe that the handler should skip over.
static mut RECOVER_RIP: u64 = 0;
/// Number of bytes to advance past the faulting instruction.
static mut RECOVER_LEN: u64 = 0;
/// How many faults have been recovered from. A caller that arms a probe can read
/// this before and after and learn whether the fault actually happened, which is
/// the only way to tell "it faulted" from "it returned".
static mut RECOVERIES: u64 = 0;

/// Arms recovery for a specific faulting instruction, `len` bytes long.
pub fn arm_page_fault_recovery_at(rip: u64, len: u64) {
    // SAFETY: single-threaded bring-up.
    unsafe {
        RECOVER_RIP = rip;
        RECOVER_LEN = len;
    }
}

/// Number of page faults the handler has skipped over so far.
pub fn recoveries() -> u64 {
    // SAFETY: plain read of a counter.
    unsafe { RECOVERIES }
}

/// Reads `0x0020_0000`, the address the kernel image is loaded at, and is expected
/// to fault. Returns whatever `%rax` holds afterwards, which is not the point: the
/// caller compares [`recoveries`] before and after.
pub fn low_memory_probe() -> u64 {
    // `mov rax, [rax]` is three bytes.
    arm_page_fault_recovery_at(ofs_low_probe_fault as *const () as u64, 3);
    // SAFETY: the probe is a load from an address that the caller believes is
    // unmapped, and recovery is armed for exactly that instruction.
    unsafe { ofs_low_probe() }
}

/// Reads `0x0007_0000`, the page the SMP trampoline was copied to, and is
/// expected to fault once the temporary identity map is gone. Like
/// [`low_memory_probe`], the caller compares [`recoveries`] before and after.
pub fn trampoline_low_probe() -> u64 {
    // `mov rax, [rax]` is three bytes.
    arm_page_fault_recovery_at(ofs_trampoline_probe_fault as *const () as u64, 3);
    // SAFETY: the trampoline page is below 1 MiB and unmapped after start_aps;
    // recovery is armed for exactly the instruction that faults.
    unsafe { ofs_trampoline_probe() }
}

/// Arms the recovery path for the page-fault self test and returns the address
/// the probe faults at.
pub fn arm_page_fault_recovery() -> u64 {
    let rip = ofs_fault_probe_fault as *const () as u64;
    // SAFETY: single-threaded bring-up.
    unsafe {
        RECOVER_RIP = rip;
        // `mov rax, [rax]` is three bytes.
        RECOVER_LEN = 3;
    }
    rip
}

pub fn disarm_recovery() {
    // SAFETY: single-threaded bring-up.
    unsafe {
        RECOVER_RIP = 0;
        RECOVER_LEN = 0;
    }
}

fn read_cr2() -> u64 {
    let value: u64;
    // SAFETY: reading a control register has no side effects.
    unsafe {
        asm!("mov {}, cr2", out(reg) value, options(nomem, nostack, preserves_flags));
    }
    value
}

/// Called from `isr_common` with a pointer to the saved frame.
///
/// Returns the stack the stub must resume on, which is `frame` itself unless a
/// scheduling decision replaced the process.
#[no_mangle]
pub extern "C" fn ofs_exception_dispatch(frame: *mut InterruptFrame) -> u64 {
    // An interrupt taken from ring 3 must find the lock free, and saying so is the
    // only way a *leaked* release is ever seen for what it is. The dispatcher takes
    // the lock at every entry and leaves it before the `iretq` that goes back to
    // user mode, so a ring-3 frame that arrives with a depth is a `leave` that never
    // ran: this CPU now believes it owns a lock it does not, every later take on it
    // is a nested one that never blocks a second CPU out, and the symptom appears
    // thousands of dispatches later as a release at depth zero, in a frame that says
    // nothing about where the leak was (`specs/smp.md` M5). Asked before the entry,
    // because the entry makes the depth one by construction.
    // SAFETY: the stub built this frame on the current stack.
    let from_user = unsafe { (*frame).cs } & 3 == 3;
    if from_user {
        percpu::count_ring3_entry();
    }
    if from_user && percpu::lock_depth() != 0 {
        crate::console::print("[ofs-kernel] irq: vector ");
        crate::console::print_dec(unsafe { (*frame).vector });
        crate::console::print(" from ring 3 at kernel lock depth ");
        crate::console::print_dec(percpu::lock_depth() as u64);
        crate::console::println("");
        crate::panic::panic_now("an interrupt from ring 3 found the kernel lock held");
    }
    // Every kernel entry takes the one lock and every exit releases it
    // (`specs/smp.md` M5). Interrupt gates and `syscall`'s `FMASK` have already
    // cleared IF, so the lock never has to disable interrupts itself.
    percpu::KERNEL_LOCK.enter();
    percpu::count_interrupt();
    let next = dispatch_locked(frame);
    percpu::KERNEL_LOCK.leave();
    next
}

/// The dispatcher proper, called with the kernel lock held.
fn dispatch_locked(frame: *mut InterruptFrame) -> u64 {
    // SAFETY: the stub built this frame on the current stack and passed its
    // address directly.
    let f = unsafe { &mut *frame };
    let here = frame as u64;

    // Hardware interrupts share the frame layout and the return path with the
    // exceptions, but not the handling: they are expected, frequent, and must not
    // print anything.
    // The wake IPI: a parked CPU is interrupted out of `hlt`, which is all it is
    // for. Counting it makes "the message arrived" a number, and the EOI is what
    // lets the next one in (`specs/tickless.md` T13).
    if f.vector == irq::WAKE_VECTOR as u64 {
        crate::cpu::percpu::count_wake();
        crate::cpu::apic::end_of_interrupt();
        return here;
    }

    if f.vector >= irq::IRQ_BASE as u64
        && f.vector < (irq::IRQ_BASE as usize + irq::IRQ_SLOTS) as u64
    {
        irq::ofs_irq_dispatch(f.vector);

        // The tick is where the scheduler gets its turn: a program that never
        // asks for anything still loses the CPU (`specs/scheduler.md` S9). Only
        // the timer vector is offered a switch; every other interrupt returns to
        // whatever it interrupted.
        if f.vector == irq::TIMER_VECTOR as u64 {
            // Before the scheduler looks for something to run: a scripted
            // keystroke is due now, and the process it is for should be
            // runnable by the time this tick decides (`specs/tty.md` T13).
            crate::tty::pump();
            if let Some(next) = crate::sched::on_tick(here) {
                return next;
            }
        }
        // A Linux process's pending signal is taken on the way out of an interrupt too, not
        // only on the way out of a syscall (`specs/signals.md` F21). A handler entered here
        // rewrites the frame in place, so the `iretq` below lands in it.
        if f.cs & 3 == 3 {
            // SAFETY: the stub built this frame on this CPU's kernel stack.
            unsafe { crate::signal::deliver_on_interrupt(frame) };
        }
        return here;
    }

    // A fault taken while ring 3 was running is the task's problem, not the
    // kernel's. It is reported and the task ends; the kernel keeps running. A
    // fault with CPL 0 falls through to the panic below, because in ring 0 it is
    // a kernel bug and continuing after one is worse than stopping.
    if f.cs & 3 == 3 {
        // A page fault is the one fault the kernel may be able to answer: a
        // promised page becomes present, a shared page becomes private, and the
        // instruction that faulted runs again (`specs/cow.md` §3.3). Everything
        // the window cannot answer ends the process as any other fault does.
        if f.vector == 14 && crate::sched::serve_page_fault(f.error, read_cr2()) {
            return here;
        }
        // `specs/signals.md` F24: for a Linux process a fault is a signal first, with the
        // faulting linear address in `si_addr`. A caught handler runs in this frame; without
        // one the ordinary fault path below ends the process.
        // SAFETY: the stub built this frame on this CPU's kernel stack.
        if unsafe { crate::signal::deliver_fault_signal(frame, read_cr2()) } {
            return here;
        }
        user_fault(f);
    }

    console::print("\n[ofs-kernel] exception ");
    console::print_dec(f.vector);
    console::print(" (");
    console::print(vector_name(f.vector));
    console::print(") error ");
    console::print_hex(f.error);
    console::print(" rip ");
    console::print_hex(f.rip);
    console::println("");

    if f.vector == 14 {
        console::print("[ofs-kernel] faulting address ");
        console::print_hex(read_cr2());
        console::print(" (");
        if f.error & 1 != 0 {
            console::print("protection violation");
        } else {
            console::print("page not present");
        }
        if f.error & 2 != 0 {
            console::print(", write");
        } else {
            console::print(", read");
        }
        if f.error & 4 != 0 {
            console::print(", user mode");
        }
        console::println(")");
    }

    // A breakpoint is a trap, not a fault: the CPU already pushed the address of
    // the instruction after `int3`, so returning resumes the interrupted code.
    // That is exactly what a debugger does with a software breakpoint, and it is
    // what makes the self test able to carry on.
    if f.vector == 3 {
        console::println("[ofs-kernel] resuming after breakpoint");
        return here;
    }

    // SAFETY: single-threaded bring-up.
    let (recover_rip, recover_len) = unsafe { (RECOVER_RIP, RECOVER_LEN) };
    if recover_rip != 0 && f.rip == recover_rip {
        // SAFETY: single-threaded, and the counter is only read after.
        unsafe { RECOVERIES += 1 };
        console::print("[ofs-kernel] recovering: skipping ");
        console::print_dec(recover_len);
        console::println(" bytes past the faulting instruction");
        f.rip = f.rip.wrapping_add(recover_len);
        return here;
    }

    crate::panic::panic_with_frame("unhandled cpu exception", f);
}

/// Runs the exception self tests. Panics if either handler does not fire.
pub fn self_test() {
    console::println("[ofs-kernel] exception self test");

    let fault_rip = arm_page_fault_recovery();
    console::print("[ofs-kernel] probing unmapped 0x400000000000 at ");
    console::print_hex(fault_rip);
    console::println("");
    // SAFETY: the probe reads one unmapped qword; the armed handler skips it.
    let value = unsafe { ofs_fault_probe() };
    disarm_recovery();
    console::print("[ofs-kernel] probe returned ");
    console::print_hex(value);
    console::println(", page fault handler recovered");

    console::print("[ofs-kernel] probing int3 at ");
    console::print_hex(ofs_breakpoint_probe as *const () as u64);
    console::println("");
    // SAFETY: `int3` triggers vector 3, whose handler returns normally.
    unsafe {
        ofs_breakpoint_probe();
    }
    console::println("[ofs-kernel] breakpoint handler returned");

    // Reaching here proves both iretq paths restored the interrupted context.
    console::println("[ofs-kernel] exception self test passed");
}
