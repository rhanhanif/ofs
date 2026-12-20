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
const SYS_PROC_FORK: u64 = 0x0002;
const SYS_PROC_EXEC: u64 = 0x0003;
const SYS_PROC_WAIT: u64 = 0x0004;
const SYS_PROC_GETPID: u64 = 0x0005;
const SYS_LOG_WRITE: u64 = 0x0900;

// --- Error codes (specs/syscall-ofs.md §6) ---------------------------------

const ENOENT: i64 = -2;
const EFAULT: i64 = -7;
const EINVAL: i64 = -11;
const ENOSYS: i64 = -16;
const ECHILD: i64 = -18;

/// The registers a syscall sees, in the order the assembly stub stores them.
///
/// Every general purpose register is here, not just the arguments. `fork` has to
/// build the child a register set identical to the parent's, and the only place
/// the parent's callee-saved registers can be read is the frame the stub built
/// before any compiled code could use them for its own purposes
/// (`specs/process-lifecycle.md` L4).
///
/// `user_rsp` is the last field and is what makes two processes blocked in
/// syscalls at the same time possible: with the stack pointer in a single global,
/// the second entry would overwrite the first and the first would return to the
/// wrong stack (L17).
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
    pub rbx: u64,
    pub rbp: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    /// The user stack pointer the syscall was made on.
    pub user_rsp: u64,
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

    /* SyscallArgs: 16 qwords, 128 bytes. The syscall is entered with the user's
       %rsp, which is 16-byte aligned only if the program kept it so, and `call`
       needs 16-byte alignment. Aligning the kernel stack itself costs one `and`. */
    and rsp, -16
    sub rsp, 128
    mov [rsp + 0], rax
    mov [rsp + 8], rdi
    mov [rsp + 16], rsi
    mov [rsp + 24], rdx
    mov [rsp + 32], r10
    mov [rsp + 40], r8
    mov [rsp + 48], r9
    mov [rsp + 56], rcx
    mov [rsp + 64], r11
    mov [rsp + 72], rbx
    mov [rsp + 80], rbp
    mov [rsp + 88], r12
    mov [rsp + 96], r13
    mov [rsp + 104], r14
    mov [rsp + 112], r15

    /* The user stack pointer goes in the frame too, not just the global: this
       frame belongs to this process, and the global does not. */
    mov rax, qword ptr [rip + SYSCALL_USER_RSP]
    mov [rsp + 120], rax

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
    /* Callee-saved registers are the program's, and `fork` reads them from this
       frame to build the child. */
    mov rbx, [rsp + 72]
    mov rbp, [rsp + 80]
    mov r12, [rsp + 88]
    mov r13, [rsp + 96]
    mov r14, [rsp + 104]
    mov r15, [rsp + 112]
    /* The user stack pointer of *this* call, not of the last syscall anywhere. */
    mov rsp, [rsp + 120]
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

/// Checks that `address` may be written as four bytes by the caller.
///
/// The write is done by the kernel at ring 0, so the check has to be the strict
/// one: present, reachable from ring 3, and writable. A read-only user page is a
/// kernel fault, which is a panic, which is a machine that stops because a program
/// passed the address of its own code as an `int *`.
fn check_status_pointer(address: u64) -> Result<(), i64> {
    if address >= user::LIMIT {
        return Err(EFAULT);
    }
    let Some(end) = address.checked_add(core::mem::size_of::<u32>() as u64) else {
        return Err(EFAULT);
    };
    if end > user::LIMIT || !crate::mem::paging::user_pages_writable(address, end) {
        return Err(EFAULT);
    }
    Ok(())
}

/// `proc_wait(pid, status, flags)`.
///
/// `pid == 0` waits for any child. Returns the pid of the child that ended, or a
/// negative error. Blocking happens inside this function: the first time round,
/// the child is still alive, so the caller gives up the CPU and is resumed here
/// when the child ends (`specs/process-lifecycle.md` L8–L13).
fn proc_wait(pid: u64, status: u64, flags: u64) -> u64 {
    // A negative pid is reserved for the `wait4`-style group selectors that do
    // not exist yet; rejecting it beats pretending to understand it.
    if flags != 0 || (pid as i64) < 0 {
        return EINVAL as u64;
    }
    if status != 0 {
        if let Err(error) = check_status_pointer(status) {
            return error as u64;
        }
    }

    let me = sched::current_pid();
    loop {
        if let Some(child) = sched::collect_child(pid, me) {
            if status != 0 {
                let encoded = if child.faulted {
                    // The high bit is clear for a process that chose to end, so
                    // "the program said 0x42" and "the CPU stopped it at vector
                    // 13" cannot be confused (`specs/process-lifecycle.md` §5).
                    0x8000_0000 | (child.value as u32 & 0x7FFF_FFFF)
                } else {
                    child.value as u32
                };
                // SAFETY: the range was checked above and nothing has changed the
                // caller's tables since — it has not run.
                unsafe { core::ptr::write_unaligned(status as *mut u32, encoded) };
            }
            return child.pid;
        }
        if !sched::has_child(pid, me) {
            return ECHILD as u64;
        }
        sched::block_on(pid);
    }
}

/// The most arguments or environment entries `proc_exec` accepts.
const MAX_EXEC_STRINGS: usize = user::MAX_EXEC_ARGS;
/// The longest argument or environment string `proc_exec` accepts, in bytes.
const MAX_EXEC_STRING: usize = user::MAX_EXEC_STRING;

/// Reads one NUL-terminated string out of the caller's memory into `out`.
///
/// Returns the length, without the terminator. The page is validated once and then
/// insisted on only when the scan crosses into the next one: reading byte by byte
/// and checking each byte's page would be four times the page-table walks for the
/// same guarantee.
fn user_cstring(address: u64, out: &mut [u8]) -> Result<usize, i64> {
    if address >= user::LIMIT {
        return Err(EFAULT);
    }
    let mut validated = u64::MAX;
    for index in 0..out.len() {
        let at = address.checked_add(index as u64).ok_or(EFAULT)?;
        if at >= user::LIMIT {
            return Err(EFAULT);
        }
        let page = crate::mem::paging::page_base(at);
        if page != validated {
            if !crate::mem::paging::user_pages_present(page, page + 1) {
                return Err(EFAULT);
            }
            validated = page;
        }
        // SAFETY: the page holding `at` is mapped for ring 3, so the byte is
        // readable and the read cannot fault.
        let byte = unsafe { *(at as *const u8) };
        if byte == 0 {
            return Ok(index);
        }
        out[index] = byte;
    }
    // The buffer ran out before the terminator. A string that long is not being
    // refused for being a bad pointer; it is being refused for being too long.
    Err(EINVAL)
}

/// Reads a null-terminated array of string pointers into `strings`.
///
/// Returns the count and leaves each string in its own slot, so the caller can
/// hand out slices without borrowing one buffer from eight places at once.
fn user_string_array(
    list: u64,
    strings: &mut [[u8; MAX_EXEC_STRING]; MAX_EXEC_STRINGS],
    lengths: &mut [usize; MAX_EXEC_STRINGS],
) -> Result<usize, i64> {
    if list == 0 {
        return Ok(0);
    }
    for index in 0..MAX_EXEC_STRINGS {
        // The array itself is an array of pointers, so the element the kernel reads
        // is eight bytes of the caller's memory, validated the same way.
        let element = list.checked_add(index as u64 * 8).ok_or(EFAULT)?;
        let bytes = user_bytes(element, 8)?;
        let pointer = u64::from_le_bytes(bytes.try_into().map_err(|_| EFAULT)?);
        if pointer == 0 {
            return Ok(index);
        }
        lengths[index] = user_cstring(pointer, &mut strings[index])?;
    }
    // The array has no terminator within the limit. `EINVAL`: the arguments are
    // too many, not unreadable.
    Err(EINVAL)
}

/// `proc_exec(path, argv, envp)`.
///
/// Returns only on failure. On success the caller's image has been replaced and
/// this call never comes back, which is why every check that can fail happens
/// before anything is allocated (`specs/exec.md` E1, E12).
fn proc_exec(path: u64, argv: u64, envp: u64) -> u64 {
    // Before the first check: what the log reports as an attempt is every call, so a
    // refused one is visible rather than inferred from the absence of a success.
    sched::note_exec_attempt();

    let mut name = [0u8; MAX_EXEC_STRING];
    let length = match user_cstring(path, &mut name) {
        Ok(length) => length,
        Err(error) => return error as u64,
    };
    if length == 0 {
        // An empty path names nothing. `ENOENT` rather than `EINVAL`: the argument
        // is well formed, the name does not exist.
        return ENOENT as u64;
    }
    let Some(image) = user::image_named(&name[..length]) else {
        return ENOENT as u64;
    };

    // The arguments are read out of the caller's memory here, while it is still the
    // caller's: after the switch there is no such memory to read (`E6`).
    let mut argument_bytes = [[0u8; MAX_EXEC_STRING]; MAX_EXEC_STRINGS];
    let mut argument_lengths = [0usize; MAX_EXEC_STRINGS];
    let argc = match user_string_array(argv, &mut argument_bytes, &mut argument_lengths) {
        Ok(count) => count,
        Err(error) => return error as u64,
    };

    let mut env_bytes = [[0u8; MAX_EXEC_STRING]; MAX_EXEC_STRINGS];
    let mut env_lengths = [0usize; MAX_EXEC_STRINGS];
    let envc = match user_string_array(envp, &mut env_bytes, &mut env_lengths) {
        Ok(count) => count,
        Err(error) => return error as u64,
    };

    let mut arguments: [&[u8]; MAX_EXEC_STRINGS] = [&[]; MAX_EXEC_STRINGS];
    for index in 0..argc {
        arguments[index] = &argument_bytes[index][..argument_lengths[index]];
    }
    let mut environment: [&[u8]; MAX_EXEC_STRINGS] = [&[]; MAX_EXEC_STRINGS];
    for index in 0..envc {
        environment[index] = &env_bytes[index][..env_lengths[index]];
    }

    sched::exec_current(
        &name[..length],
        image,
        &arguments[..argc],
        &environment[..envc],
    )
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
        SYS_PROC_FORK => sched::fork_current(args),
        SYS_PROC_EXEC => proc_exec(args.a1, args.a2, args.a3),
        SYS_PROC_WAIT => proc_wait(args.a1, args.a2, args.a3),
        SYS_PROC_GETPID => sched::current_pid(),
        SYS_LOG_WRITE => log_write(args.a1 as u32, args.a2, args.a3),
        _ => ENOSYS as u64,
    }
}
