//! The syscall entry path.
//!
//! `syscall` is the fastest way into the kernel and the least forgiving: the CPU
//! changes the code segment and saves the return state in `%rcx` and `%r11`, and
//! does nothing else. It does not switch stacks, does not save registers, and does
//! not check that the kernel is ready. Everything the hardware leaves out is done
//! here, in that order, before a single byte is pushed.
//!
//! Requirements: `specs/user-mode.md` U10, U12–U18,
//! `specs/scheduler.md` S6, S7 and [`specs/syscall-ofs.md`](../../specs/syscall-ofs.md) §2.

use core::arch::{asm, global_asm};

use crate::console;
use crate::sched;
use crate::user;

// --- MSRs ------------------------------------------------------------------

const EFER: u32 = 0xC000_0080;
const EFER_SCE: u64 = 1 << 0;
const STAR: u32 = 0xC000_0081;
const LSTAR: u32 = 0xC000_0082;
const SFMASK: u32 = 0xC000_0084;

/// `RFLAGS.IF`, cleared on entry so no interrupt can arrive while the kernel is
/// still running on the user's stack.
const RFLAGS_IF: u64 = 1 << 9;

// --- Syscall numbers (specs/syscall-ofs.md §4) -----------------------------

const SYS_PROC_EXIT: u64 = 0x0001;
const SYS_PROC_GETPID: u64 = 0x0005;
const SYS_LOG_WRITE: u64 = 0x0900;

// --- Error codes (specs/syscall-ofs.md §6) ---------------------------------

const EFAULT: i64 = -7;
const ENOSYS: i64 = -16;

/// The registers a syscall sees, in the order the assembly stub stores them.
#[repr(C)]
pub struct SyscallArgs {
    pub number: u64,
    pub a1: u64,
    pub a2: u64,
    pub a3: u64,
    pub a4: u64,
    pub a5: u64,
    pub a6: u64,
    /// User RIP, as `syscall` saved it. Needed to return.
    pub user_rip: u64,
    /// User RFLAGS, as `syscall` saved it.
    pub user_rflags: u64,
}

global_asm!(
    r#"
    .text

    /*
     * Entered from ring 3 by `syscall`.
     *
     * The user's registers are still live and %rsp is still the user's stack, so
     * the first two instructions are the only ones that run on memory the user can
     * see. Nothing is pushed until the stack has been switched.
     */
    .global ofs_syscall_entry
ofs_syscall_entry:
    mov qword ptr [rip + SYSCALL_USER_RSP], rsp
    mov rsp, qword ptr [rip + SYSCALL_KERNEL_RSP]

    /* SyscallArgs: 9 qwords. The syscall is entered with the user's %rsp, which is
       16-byte aligned only if the program kept it so, and `call` needs 16-byte
       alignment. Aligning the kernel stack itself costs one `and`. */
    and rsp, -16
    sub rsp, 80
    mov [rsp + 0], rax
    mov [rsp + 8], rdi
    mov [rsp + 16], rsi
    mov [rsp + 24], rdx
    mov [rsp + 32], r10
    mov [rsp + 40], r8
    mov [rsp + 48], r9
    mov [rsp + 56], rcx
    mov [rsp + 64], r11

    mov rdi, rsp
    call ofs_syscall_dispatch

    /* The call clobbered every caller-saved register, and all of them belong to
       the program. Restore them from the frame; %rax keeps the return value. */
    mov rdi, [rsp + 8]
    mov rsi, [rsp + 16]
    mov rdx, [rsp + 24]
    mov r10, [rsp + 32]
    mov r8,  [rsp + 40]
    mov r9,  [rsp + 48]
    /* `syscall` put the return RIP in %rcx and RFLAGS in %r11; the Rust call
       clobbered both, so they come back from the frame too. */
    mov rcx, [rsp + 56]
    mov r11, [rsp + 64]
    add rsp, 80
    mov rsp, qword ptr [rip + SYSCALL_USER_RSP]
    sysretq

    /*
     * Installs the kernel stack the syscall path switches to. Done from Rust so
     * the address of a static never has to appear in assembly.
     */
    .global ofs_syscall_set_stack
ofs_syscall_set_stack:
    mov qword ptr [rip + SYSCALL_KERNEL_RSP], rdi
    ret

    .bss
    .align 8
SYSCALL_KERNEL_RSP:
    .quad 0
SYSCALL_USER_RSP:
    .quad 0
"#
);

extern "C" {
    fn ofs_syscall_entry();
    fn ofs_syscall_set_stack(top: u64);
}

/// Points the syscall path at `top`, the running process's kernel stack.
///
/// Called on every context switch, for the same reason `TSS.rsp0` is: the stub has
/// to land on the stack of the process that made the call, and there is only one
/// `%rsp` slot to say so.
pub fn set_kernel_stack(top: u64) {
    // SAFETY: single-threaded; the scheduler calls this with interrupts off.
    unsafe {
        ofs_syscall_set_stack(top);
    }
}

fn wrmsr(msr: u32, value: u64) {
    // SAFETY: the three MSRs written here exist on every x86_64 that supports
    // SYSCALL, which the CPUID check below proves.
    unsafe {
        asm!(
            "wrmsr",
            in("ecx") msr,
            in("eax") value as u32,
            in("edx") (value >> 32) as u32,
            options(nostack),
        );
    }
}

fn rdmsr(msr: u32) -> u64 {
    let low: u32;
    let high: u32;
    // SAFETY: as `wrmsr`.
    unsafe {
        asm!("rdmsr", in("ecx") msr, out("eax") low, out("edx") high, options(nostack));
    }
    ((high as u64) << 32) | low as u64
}

/// CPUID leaf `0x8000_0001`, `EDX[11]`: the processor implements SYSCALL/SYSRET
/// in 64-bit mode.
fn cpu_has_syscall() -> bool {
    let edx: u32;
    let leaf = 0x8000_0001u32;
    // SAFETY: the extended leaf is available on every x86_64 in practice, and an
    // unsupported leaf returns zeros rather than faulting.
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
    edx & (1 << 11) != 0
}

/// Configures the MSRs the `syscall` instruction uses and points it at the entry
/// stub. Must run after the GDT is loaded, because the selectors are baked in
/// here.
pub fn init() {
    if !cpu_has_syscall() {
        crate::panic::panic_now("this CPU has no SYSCALL/SYSRET in 64-bit mode");
    }

    // The stack itself is per process and installed by the scheduler on every
    // switch. It is left at zero here on purpose: the only way to reach the stub
    // is a `syscall` from ring 3, and nothing runs at ring 3 until the scheduler
    // has prepared a process and pointed it at that process's stack.

    // EFER.SCE turns the instruction on at all.
    let efer = rdmsr(EFER);
    wrmsr(EFER, efer | EFER_SCE);

    // STAR carries both selector pairs, and the CPU derives the four selectors
    // from them by adding multiples of 8:
    //
    //   SYSCALL: CS = STAR[47:32],      SS = STAR[47:32] + 8
    //   SYSRET:  CS = STAR[63:48] + 16, SS = STAR[63:48] + 8
    //
    // So the SYSRET field is the user *data* selector minus 8, not the data
    // selector itself. Writing the data selector there yields CS = 0x28 — the TSS
    // descriptor — and SYSRET does not check that. The task then runs with a
    // non-code CS, everything that does not touch a segment appears to work, and
    // the failure surfaces much later as a fault nobody can place.
    const _: () = assert!(
        crate::cpu::gdt::USER_DATA + 8 == crate::cpu::gdt::USER_CODE,
        "SYSRET derives the user selectors by adding 8 and 16 to one base"
    );
    let star = (((crate::cpu::gdt::USER_DATA - 8) as u64) << 48)
        | ((crate::cpu::gdt::KERNEL_CODE as u64) << 32);
    wrmsr(STAR, star);

    // LSTAR is the entry point.
    wrmsr(LSTAR, ofs_syscall_entry as *const () as u64);

    // SFMASK clears IF on entry. Between `syscall` and the stack switch in the
    // stub, the kernel is running on the user's stack; an interrupt there would
    // push a frame onto memory the user chose.
    wrmsr(SFMASK, RFLAGS_IF);

    console::print("[ofs-kernel] user: msrs configured, entry ");
    console::print_hex(ofs_syscall_entry as *const () as u64);
    console::print(", star ");
    console::print_hex(rdmsr(STAR));
    console::print(", sfmask ");
    console::print_hex(rdmsr(SFMASK));
    console::println("");
}

/// Returns the bytes of a user buffer, or `EFAULT`.
///
/// Both halves matter: the range must be below the user limit so it cannot name
/// kernel memory, and every page it touches must actually be mapped for ring 3, so
/// that a wild pointer is an error return instead of a page fault at ring 0.
fn user_bytes(address: u64, length: u64) -> Result<&'static [u8], i64> {
    if length == 0 {
        return Ok(&[]);
    }
    if address >= user::LIMIT {
        return Err(EFAULT);
    }
    let Some(end) = address.checked_add(length) else {
        return Err(EFAULT);
    };
    if end > user::LIMIT {
        return Err(EFAULT);
    }
    if !crate::mem::paging::user_pages_present(address, end) {
        return Err(EFAULT);
    }
    // SAFETY: the range is inside the user window and every page in it is mapped
    // for ring 3, so reading it cannot fault. It is handed back as a `'static`
    // slice because it lives in a page that outlives the call; the caller must not
    // keep it, which the lifetime here cannot express.
    Ok(unsafe { core::slice::from_raw_parts(address as *const u8, length as usize) })
}

fn log_write(level: u32, message: u64, length: u64) -> u64 {
    let Ok(bytes) = user_bytes(message, length) else {
        return EFAULT as u64;
    };
    // One level for now: everything a program logs is shown. Levels exist in the
    // ABI so that a future logger can filter without changing the call.
    let _ = level;
    // The pid comes from the kernel, not from the message: a program that says
    // which process it is would be believed only if it were right, and the point
    // of the prefix is that it cannot be wrong.
    console::print("[ofs-user pid ");
    console::print_dec(sched::current_pid());
    console::print("] ");
    console::print_bytes(bytes);
    length
}

/// Called from the assembly stub with the saved registers.
///
/// A syscall number the kernel does not have returns `-ENOSYS`; it is not an
/// exception, and a program discovering what the kernel can do is normal.
#[no_mangle]
pub extern "C" fn ofs_syscall_dispatch(args: *const SyscallArgs) -> u64 {
    // SAFETY: the caller built this frame on the kernel stack and passed its
    // address; nothing else has a reference to it.
    let args = unsafe { &*args };

    // `sysretq` puts %rcx back into RIP and does not check it. If the value is
    // outside the user window the CPU faults at CPL0, with the program's address in
    // %rcx — a user mistake turned into a kernel panic. The value is the address of
    // the instruction after `syscall`, so it is always in the image; checking it
    // costs two comparisons and removes the last way the return path can fault.
    if args.user_rip < user::CODE_BASE || args.user_rip >= user::WINDOW_END {
        console::print("[ofs-kernel] user: syscall return rip ");
        console::print_hex(args.user_rip);
        console::println(" is outside the user window");
        sched::exit_current(0x100, true);
    }

    match args.number {
        SYS_PROC_EXIT => sched::exit_current(args.a1, false),
        SYS_PROC_GETPID => sched::current_pid(),
        SYS_LOG_WRITE => log_write(args.a1 as u32, args.a2, args.a3),
        _ => ENOSYS as u64,
    }
}
