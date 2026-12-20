//! User mode: the first task, the first transition to ring 3, and the ways back.
//!
//! One task, one address space, no scheduling. What this slice establishes is that
//! the CPU can be moved to ring 3 and brought back under control in both ways it
//! can come back — a syscall that ends the task, and a fault the task causes.
//!
//! Requirements: `specs/user-mode.md`.

pub mod elf;

use core::arch::global_asm;

use crate::console;
use crate::cpu::gdt;
use crate::mem::frame;
use crate::mem::paging;
use crate::syscall;

// --- The user window -------------------------------------------------------

/// Where the image's executable segment is loaded. 2 MiB aligned, so it is exactly
/// one page-table entry.
pub const CODE_BASE: u64 = 0x0040_0000;
/// Where writable segments are loaded. A different 2 MiB page, because one page
/// cannot be both writable and read-only.
pub const DATA_BASE: u64 = 0x0060_0000;
/// The task's stack.
pub const STACK_BASE: u64 = 0x0080_0000;
pub const STACK_TOP: u64 = 0x00A0_0000;
/// One past the last address in the window. Segments must end below it.
pub const WINDOW_END: u64 = STACK_TOP;
/// Highest address a user pointer may name.
pub const LIMIT: u64 = 0x0000_8000_0000_0000;

/// Bit set in the status of a task that ended by faulting, so the caller can tell
/// it apart from a program that chose its own exit status.
pub const FAULT_STATUS: u64 = 0x8000_0000_0000_0000;

const INTERRUPT_STACK_SIZE: usize = 16 * 1024;

#[repr(C, align(16))]
struct Stack([u8; INTERRUPT_STACK_SIZE]);

/// The stack the CPU switches to when an interrupt arrives while ring 3 is
/// running. It is not the stack `kmain` is using: that one has a live frame on it.
static mut INTERRUPT_STACK: Stack = Stack([0; INTERRUPT_STACK_SIZE]);

/// The physical frame behind the task's stack, mapped once and reused.
static mut STACK_FRAME: u64 = 0;

global_asm!(
    r#"
    .text

    /*
     * Enters ring 3. Returns here when the task ends.
     *
     *   %rdi = entry point
     *   %rsi = user stack top
     *   %rdx = user code selector
     *   %rcx = user data selector
     *
     * The callee-saved registers are pushed so that the kernel's own values are
     * restored when the task ends. They also make the resume point a fixed stack
     * address, which is what `ofs_user_exit` returns to.
     */
    .global ofs_user_enter
ofs_user_enter:
    push rbx
    push rbp
    push r12
    push r13
    push r14
    push r15
    mov qword ptr [rip + KERNEL_RESUME_RSP], rsp

    /* From here the CPU runs on the user's stack, so every push below builds the
       frame `iretq` pops: SS, RSP, RFLAGS, CS, RIP -- in that order. */
    mov rsp, rsi
    push rcx
    push rsi
    push 0x202            /* RFLAGS: IF, plus the reserved bit 1 */
    push rdx
    push rdi
    iretq

    /*
     * Ends the current task from inside the kernel and returns its status to
     * whoever called `ofs_user_enter`.
     *
     * It cannot `ret`: the frame it is called from belongs to the syscall or the
     * exception that is being abandoned. Resetting the stack to the resume point
     * discards that whole chain, which is exactly right.
     */
    .global ofs_user_exit
ofs_user_exit:
    mov rsp, qword ptr [rip + KERNEL_RESUME_RSP]
    pop r15
    pop r14
    pop r13
    pop r12
    pop rbp
    pop rbx
    mov rax, rdi
    ret

    .bss
    .align 8
KERNEL_RESUME_RSP:
    .quad 0
"#
);

extern "C" {
    fn ofs_user_enter(entry: u64, stack_top: u64, code_selector: u64, data_selector: u64) -> u64;
    fn ofs_user_exit(status: u64) -> !;
}

/// Ends the current task with `status`. Only valid while a task is running.
pub fn exit(status: u64) -> ! {
    // SAFETY: `ofs_user_exit` restores the stack `ofs_user_enter` saved, so it
    // returns to the kernel code that started the task. Calling it with no task
    // running would jump to a stale stack, which is why its only callers are the
    // syscall dispatcher and the ring 3 fault path.
    unsafe { ofs_user_exit(status) }
}

/// Builds the task's stack mapping and configures the syscall path.
pub fn init() {
    // --- the stack the CPU uses when an interrupt comes from ring 3 --------
    // SAFETY: single-threaded bring-up; the address of a static.
    let interrupt_top = unsafe {
        (&raw mut INTERRUPT_STACK.0 as *mut u8).add(INTERRUPT_STACK_SIZE) as u64
    };
    gdt::set_kernel_stack(interrupt_top);

    // --- the task's stack -------------------------------------------------
    let Some(stack_frame) = frame::alloc_huge_zeroed() else {
        crate::panic::panic_now("cannot allocate the user stack");
    };
    // SAFETY: single-threaded bring-up.
    unsafe {
        STACK_FRAME = stack_frame;
    }
    paging::map_user_2m(STACK_BASE, stack_frame, true, false);

    // --- the syscall MSRs -------------------------------------------------
    // The syscall path gets its own static stack inside `syscall`, not this one:
    // a syscall runs to completion with interrupts off, so the two never nest, but
    // sharing one would make that reasoning load-bearing.
    syscall::init();

    console::print("[ofs-kernel] user: window ");
    console::print_hex(CODE_BASE);
    console::print("..");
    console::print_hex(WINDOW_END);
    console::print(", stack frame ");
    console::print_hex(stack_frame);
    console::println("");
}

/// Runs a loaded image until it ends, returning its status.
fn run(entry: u64) -> u64 {
    // A fresh task starts with a fresh stack: the previous task's bytes are
    // still in the frame, and handing them to the next program would be a leak
    // that no test could see except by looking for it.
    // SAFETY: the frame is the task's stack and the direct map covers it.
    unsafe {
        let stack = paging::phys_to_virt(STACK_FRAME);
        core::ptr::write_bytes(stack as *mut u8, 0, frame::HUGE_PAGE_SIZE as usize);
    }

    console::print("[ofs-kernel] user: entering ring 3 at ");
    console::print_hex(entry);
    console::println("");

    // SAFETY: the image is loaded, its entry point is inside the mapped code page,
    // the stack is mapped, and the selectors come from the GDT installed at boot.
    // `ofs_user_enter` returns only through `ofs_user_exit`.
    unsafe {
        ofs_user_enter(
            entry,
            STACK_TOP,
            (gdt::USER_CODE | 3) as u64,
            (gdt::USER_DATA | 3) as u64,
        )
    }
}

/// The image the kernel runs first.
const INIT_IMAGE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/init.elf"));
/// The image that does something ring 3 may not do.
const ROGUE_IMAGE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/rogue.elf"));

pub fn self_test() {
    console::println("[ofs-kernel] user self test");
    init();

    // Everything this test allocates it must also give back. Taking the count
    // before the first image and comparing it after the second is the only way to
    // notice a leak here: a loader that forgets to unmap still runs both programs
    // perfectly, and the only symptom is a machine that runs out of memory much
    // later for a reason nobody can see.
    let free_before = frame::stats().1;

    // --- 1. a program that checks the kernel's claims ---------------------
    // `poison` fills the pages with 0xAA before the loader writes them, so the
    // `.bss` assertion inside the program can only pass if the loader zeroed it.
    let image = match elf::load(INIT_IMAGE, true) {
        Ok(image) => image,
        Err(error) => {
            console::print("[ofs-kernel] FATAL: ");
            console::println(error.message());
            crate::halt(0x14);
        }
    };
    console::print("[ofs-kernel] user: loaded ");
    console::print_dec(image.segments);
    console::print(" segment(s), entry ");
    console::print_hex(image.entry);
    console::println("");

    let status = run(image.entry);
    // The task is over; give its pages back before the next image asks for any.
    image.unload();
    if status != 0 {
        console::print("[ofs-kernel] user: task failed check ");
        console::print_dec(status);
        console::println("");
        crate::panic::panic_now("the user program reported a failed check");
    }
    console::print("[ofs-kernel] user: exit status ");
    console::print_dec(status);
    console::println("");

    // --- 2. a program that must be stopped by the CPU ---------------------
    let image = match elf::load(ROGUE_IMAGE, false) {
        Ok(image) => image,
        Err(error) => {
            console::print("[ofs-kernel] FATAL: ");
            console::println(error.message());
            crate::halt(0x14);
        }
    };

    let status = run(image.entry);
    image.unload();
    if status & FAULT_STATUS == 0 {
        // The privileged instruction executed, which means the CPU was not at
        // ring 3. This is the one failure the test cannot mistake for a pass.
        console::print("[ofs-kernel] user: task exited with status ");
        console::print_dec(status);
        console::println(" instead of faulting");
        crate::panic::panic_now("a privileged instruction succeeded in user mode");
    }

    console::print("[ofs-kernel] user: task terminated by vector ");
    console::print_dec(status & !FAULT_STATUS);
    console::println("");

    // --- 3. the pages came back -------------------------------------------
    let free_after = frame::stats().1;
    if free_after != free_before {
        console::print("[ofs-kernel] user: frame count went from ");
        console::print_dec(free_before);
        console::print(" to ");
        console::print_dec(free_after);
        console::println(" across two tasks");
        crate::panic::panic_now("the user loader leaked frames");
    }
    console::print("[ofs-kernel] user: all ");
    console::print_dec(free_after);
    console::println(" free frames still free");
    console::println("[ofs-kernel] user: kernel still running");
    console::println("[ofs-kernel] user self test passed");
}

/// Called by the exception dispatcher when the fault came from ring 3.
pub fn fault(vector: u64) -> ! {
    exit(FAULT_STATUS | vector)
}
