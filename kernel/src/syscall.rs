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
use crate::fs;
use crate::sched;
use crate::linux;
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
const SYS_PROC_LIST: u64 = 0x0007;
const SYS_MEM_MAP: u64 = 0x0010;
const SYS_MEM_UNMAP: u64 = 0x0011;
const SYS_THREAD_CREATE: u64 = 0x0020;
const SYS_THREAD_EXIT: u64 = 0x0021;
const SYS_THREAD_YIELD: u64 = 0x0022;
const SYS_THREAD_SETAFFINITY: u64 = 0x0023;
const SYS_FILE_OPEN: u64 = 0x0100;
const SYS_FILE_CLOSE: u64 = 0x0101;
const SYS_FILE_READ: u64 = 0x0102;
const SYS_FILE_WRITE: u64 = 0x0103;
const SYS_FILE_SEEK: u64 = 0x0104;
const SYS_FILE_STAT: u64 = 0x0105;
const SYS_FILE_READDIR: u64 = 0x0107;
const SYS_SNAP_CREATE: u64 = 0x0120;
const SYS_SNAP_ACTIVATE: u64 = 0x0121;
const SYS_PIPE: u64 = 0x0204;
const SYS_CLOCK_GET: u64 = 0x0303;
/// `gettimeofday(tv, tz)`: Linux's call differs from `clock_get` in its argument order and in
/// the second field's unit (microseconds vs nanoseconds), so it gets its own arm and shape.
/// This is an internal OFS number in the Linux group (`0x091b`), not in the public OFS table.
const SYS_GETTIMEOFDAY: u64 = 0x091b;
/// The running context's own identifier (`specs/linux-abi.md` §3.5). Internal, like the
/// Linux group it belongs to: this kernel's `gettid` is the tid of a thread, and `0x0006` in
/// the public OFS table is `proc_spawn`.
const SYS_GETTID: u64 = 0x091c;
const SYS_TTY_READ: u64 = 0x0610;
const SYS_TTY_WRITE: u64 = 0x0611;
const SYS_LOG_WRITE: u64 = 0x0900;
/// `sys_uname(buf)`: the `utsname` a Linux program asks for (`specs/linux-abi.md` §2 rule 4).
const SYS_SYS_UNAME: u64 = 0x0901;
/// `sys_brk(request)`: the program break, which is where the heap ends
/// (`specs/linux-abi.md` §3, the startup group).
const SYS_SYS_BRK: u64 = 0x0902;
/// `sys_arch_prctl(code, addr)`: the thread pointer (`specs/linux-abi.md` §3, startup group).
const SYS_SYS_ARCH_PRCTL: u64 = 0x0903;
/// `sys_set_tid_address(ptr)`: where a clearing futex writes, and the answer is the tid.
const SYS_SYS_SET_TID_ADDRESS: u64 = 0x0904;
/// `sys_set_robust_list(ptr, len)`: the head of the robust futex list.
const SYS_SYS_SET_ROBUST_LIST: u64 = 0x0905;
/// The file group (`specs/linux-abi.md` §3, §4): `openat`, `fstat` in Linux's 144-byte layout,
/// `getdents64`, and the two positioned reads and writes.
const SYS_SYS_OPENAT: u64 = 0x0910;
const SYS_SYS_FSTAT: u64 = 0x0911;
const SYS_SYS_GETDENTS64: u64 = 0x0912;
const SYS_SYS_PREAD64: u64 = 0x0913;
const SYS_SYS_PWRITE64: u64 = 0x0914;
/// The process group (`specs/linux-abi.md` §3): `getppid`, and `clone` limited to the one shape
/// this kernel's fork can honour.
const SYS_SYS_GETPPID: u64 = 0x0906;
const SYS_SYS_CLONE: u64 = 0x0907;
/// `dup2(old, new)`, `fcntl` for the one command glibc's stdio asks, `readv`/`writev`: the calls
/// every C program makes before `main` (`specs/linux-abi.md` §3).
const SYS_SYS_DUP2: u64 = 0x0908;
const SYS_SYS_FCNTL: u64 = 0x0909;
const SYS_SYS_READV: u64 = 0x090a;
const SYS_SYS_WRITEV: u64 = 0x090b;
const SYS_SYS_DUP: u64 = 0x090c;
/// The identity group: one user owns every process, so the four questions answer zero.
const SYS_SYS_GETUID: u64 = 0x0917;
const SYS_SYS_GETGID: u64 = 0x0918;
const SYS_SYS_GETEUID: u64 = 0x0919;
const SYS_SYS_GETEGID: u64 = 0x091a;
/// The signal calls (`specs/signals.md`): actions and masks, return, and the two senders.
const SYS_SYS_RT_SIGACTION: u64 = 0x090d;
const SYS_SYS_RT_SIGPROCMASK: u64 = 0x090e;
const SYS_SYS_RT_SIGRETURN: u64 = 0x090f;
const SYS_SYS_KILL: u64 = 0x0915;
const SYS_SYS_TGKILL: u64 = 0x0916;

// --- Error codes (specs/syscall-ofs.md §6) ---------------------------------
//
// Only the ones this file raises itself. The file calls answer with the numbers in
// `crate::fs`, which is where the failure reasons live: a filesystem that said "I
// failed" and left the reason to its caller would be a filesystem whose failures
// cannot be tested.

const ENOMEM: i64 = -5;
const EFAULT: i64 = -7;
const EINVAL: i64 = -11;
const ENOSYS: i64 = -16;

/// The personality a process speaks (`specs/linux-abi.md` §2 rule 1): this kernel's own ABI, or
/// Linux's. The numbers of the two are different tables; the calls behind them are one set.
const PERSONALITY_LINUX: u8 = 1;

/// Which process slots have already been told that a Linux call is missing, so the line is one
/// per process and not one per call.
static mut MISSING_LINUX_REPORTED: [bool; crate::sched::MAX_PROCESSES] =
    [false; crate::sched::MAX_PROCESSES];
const ECHILD: i64 = -18;

// --- `mem_map` flags and protections (specs/syscall-ofs.md §7.7) -------------
//
// Linux's numbers, so a program that knows them does not have to learn a second
// set. `PROT_READ` is not checked against a mapping: an entry that is present is
// readable, so a region that allows anything at all allows reads.
const PROT_READ: u64 = 1 << 0;
const PROT_WRITE: u64 = 1 << 1;
const PROT_EXEC: u64 = 1 << 2;
const MAP_PRIVATE: u64 = 0x02;
const MAP_FIXED: u64 = 0x10;
const MAP_ANONYMOUS: u64 = 0x20;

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
#[derive(Clone, Copy)]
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
    /* The per-CPU block, reached through %gs (`specs/smp.md` M3). Two CPUs in
       `syscall` at once must not share either pointer, and the two globals this
       used to read were one pair for the whole machine. */
    mov qword ptr gs:[{USER_RSP_OFFSET}], rsp
    mov rsp, qword ptr gs:[{KERNEL_RSP_OFFSET}]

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
    mov rax, qword ptr gs:[{USER_RSP_OFFSET}]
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
    mov qword ptr gs:[{KERNEL_RSP_OFFSET}], rdi
    ret
"#,
    // The offsets come from the struct, so a `PerCpu` that changes shape fails to
    // build here instead of reading the wrong field at ring 0 (`specs/smp.md` M1).
    KERNEL_RSP_OFFSET = const crate::cpu::percpu::KERNEL_RSP_OFFSET,
    USER_RSP_OFFSET = const crate::cpu::percpu::USER_RSP_OFFSET,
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

/// Configures this CPU's MSRs for `syscall`; writes only per-CPU state and
/// prints nothing, so an application processor may call it before the kernel
/// lock (`specs/smp.md` M13).
fn configure() {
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
}

/// Configures the boot CPU's `syscall` MSRs and reports them.
pub fn init() {
    configure();
    console::print("[ofs-kernel] user: msrs configured, entry ");
    console::print_hex(ofs_syscall_entry as *const () as u64);
    console::print(", star ");
    console::print_hex(rdmsr(STAR));
    console::print(", sfmask ");
    console::print_hex(rdmsr(SFMASK));
    console::println("");
}

/// Configures an application processor's `syscall` MSRs. Silent: before the
/// lock this CPU owns nothing shared, not even the console (`specs/smp.md` M13).
pub fn init_ap() {
    configure();
}

/// Returns the bytes of a user buffer, or `EFAULT`.
///
/// Both halves matter: the range must be below the user limit so it cannot name
/// kernel memory, and every page it touches must actually be mapped for ring 3, so
/// that a wild pointer is an error return instead of a page fault at ring 0.
pub(crate) fn user_bytes(address: u64, length: u64) -> Result<&'static [u8], i64> {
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
    // A promised page is not present yet, and the kernel is about to read it: the
    // fill has to happen here, because a fault at CPL 0 is a panic and the program
    // is entitled to the memory (`specs/cow.md` D2).
    if !crate::sched::touch_user_range(address, end, false) {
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

/// `sys_uname(buf)`: the `utsname` a Linux program reads (`specs/linux-abi.md` §2 rule 4).
///
/// Six fields of 65 bytes, and the two that matter are `sysname` and `version`: the first says
/// `Linux` so software that parses it works, and the second carries an `OFS` suffix so a
/// diagnostic does not pretend to be a distribution kernel. The release string is fixed and
/// documented rather than derived from anything — a version that moves with the build is a
/// version no fingerprint can use.
fn sys_uname(buffer: u64) -> u64 {
    const FIELD: usize = 65;
    let Ok(destination) = user_bytes_mut(buffer, (FIELD * 6) as u64) else {
        return EFAULT as u64;
    };
    uname_into(destination);
    0
}

/// The six fields, written into memory the caller has already proved writable.
///
/// A separate function because the encoding is the part worth testing: a probe that has to own
/// a user window to see a string is a probe that tests the window and not the string.
fn uname_into(destination: &mut [u8]) {
    const FIELD: usize = 65;
    let fields: [&[u8]; 6] = [
        b"Linux",
        b"ofs",
        b"1.0.0-ofs",
        b"#1 OFS operating system from scratch",
        b"x86_64",
        b"(none)",
    ];
    for (index, text) in fields.iter().enumerate() {
        let at = index * FIELD;
        destination[at..at + FIELD].fill(0);
        let length = text.len().min(FIELD - 1);
        destination[at..at + length].copy_from_slice(&text[..length]);
    }
}

/// `sys_brk(request)`: move the program break, and answer with where it now is.
///
/// A `request` of zero asks without moving anything, which is how a program finds out where the
/// heap starts. The break is kept per process, rounded up to a page because the page is the unit
/// the space hands out, and it never goes below the start: a `brk` that shrank into the data
/// segment would be a `brk` that unmapped the program's own globals.
///
/// Failure answers with the *old* break and changes nothing — Linux's rule, and the rule that
/// makes a program's retry meaningful (`specs/linux-abi.md` §3).
fn sys_brk(request: u64) -> u64 {
    let current = sched::current_brk();
    if request == 0 {
        return current;
    }
    let page = 4096u64;
    let wanted = (request + page - 1) & !(page - 1);
    if wanted < current {
        // Shrinking is a `munmap` of the tail; growing is a `mem_map` of the gap. Both are the
        // space's business, and both can fail without changing the break.
        if sched::mem_unmap(wanted, current - wanted).is_err() {
            return current;
        }
        sched::set_current_brk(wanted);
        return wanted;
    }
    if wanted > current {
        let length = wanted - current;
        match sched::mem_map(current, length, true, false, true) {
            Ok(_) => {
                sched::set_current_brk(wanted);
                wanted
            }
            Err(_) => current,
        }
    } else {
        current
    }
}

/// `clone(flags, stack)`: this kernel's `fork`, and only for the flags it can honour.
///
/// `specs/linux-abi.md` §8 requires a `clone` to reject unknown flag bits rather than approximate
/// them, and this slice can honour exactly one shape: `SIGCHLD` (17), or nothing at all, with the
/// child on the caller's own stack. A separate address space, a thread sharing one, a namespace —
/// each is a promise this kernel cannot keep yet, so each is `-EINVAL` and said out loud instead of
/// being trimmed away.
fn sys_clone(flags: u64, stack: u64, caller: &SyscallArgs) -> u64 {
    const SIGCHLD: u64 = 17;
    if flags != 0 && flags != SIGCHLD {
        return EINVAL as u64;
    }
    if stack != 0 {
        return EINVAL as u64;
    }
    // The child continues from the caller's own frame: its `%rip` is the instruction after
    // `syscall` and its `%rsp` is the stack the caller used. Building a frame from zeroes here
    // would return the child to address zero, which is a fault, not a fork.
    sched::fork_current(caller)
}

/// `getppid` through the same dispatch a program reaches, so the probe and a syscall take one
/// road and not two.
fn sys_dispatch_getppid() -> u64 {
    sched::current_parent_pid()
}

/// `dup2(old, new)`: a second handle to the same object, which is what "same file description"
/// means (`specs/linux-abi.md` §4: an fd is a handle).
fn sys_dup2(old: u64, new: u64) -> u64 {
    match fs::dup2(sched::handles(), old, new) {
        Ok(handle) => handle,
        Err(error) => error as u64,
    }
}

/// `fcntl(fd, cmd, arg)`: the descriptor questions glibc's stdio asks before `main`.
///
/// `F_GETFD` (1) and `F_SETFD` (2) read and set `FD_CLOEXEC`; `F_DUPFD` (0) and
/// `F_DUPFD_CLOEXEC` (1030) duplicate at or above `argument` — by duplicating into the lowest
/// free slot and refusing a handle below the minimum, which is the same answer for the tables
/// this kernel has. Any other command is `-EINVAL`: a command not implemented is a promise this
/// kernel cannot keep.
fn sys_fcntl(handle: u64, command: u64, argument: u64) -> u64 {
    const F_DUPFD: u64 = 0;
    const F_GETFD: u64 = 1;
    const F_SETFD: u64 = 2;
    const F_DUPFD_CLOEXEC: u64 = 1030;
    match command {
        F_GETFD => match fs::cloexec(sched::handles(), handle) {
            Ok(true) => 1,
            Ok(false) => 0,
            Err(error) => error as u64,
        },
        F_SETFD => match fs::set_cloexec(sched::handles(), handle, argument & 1 != 0) {
            Ok(()) => 0,
            Err(error) => error as u64,
        },
        F_DUPFD | F_DUPFD_CLOEXEC => {
            if !fs::valid(sched::handles(), handle) {
                return fs::EBADF as u64;
            }
            let minimum = if argument == 0 { 1 } else { argument };
            let duplicated = fs::dup(sched::handles(), handle);
            match duplicated {
                Ok(new) if new >= minimum => {
                    if command == F_DUPFD_CLOEXEC {
                        let _ = fs::set_cloexec(sched::handles(), new, true);
                    }
                    new
                }
                // The lowest free slot is below the caller's floor: put it back rather than
                // hand a handle the caller said not to use.
                Ok(new) => {
                    let _ = fs::close(sched::handles(), new);
                    EINVAL as u64
                }
                Err(error) => error as u64,
            }
        }
        _ => EINVAL as u64,
    }
}
/// Reads the caller's iovec array, checking the array itself the way one long buffer would be
/// checked: a scatter list the kernel cannot read is refused whole, and the reason travels out
/// (`EINVAL` for a count outside the range, `EFAULT` for an unreadable list).
fn iovs(vectors: u64, count: u64) -> Result<alloc::vec::Vec<(u64, u64)>, i64> {
    if count == 0 || count > 1024 {
        return Err(EINVAL);
    }
    let bytes = user_bytes(vectors, count * 16)?;
    let mut parts = alloc::vec::Vec::new();
    for index in 0..count as usize {
        let at = index * 16;
        let mut base = [0u8; 8];
        base.copy_from_slice(&bytes[at..at + 8]);
        let mut length = [0u8; 8];
        length.copy_from_slice(&bytes[at + 8..at + 16]);
        parts.push((u64::from_le_bytes(base), u64::from_le_bytes(length)));
    }
    Ok(parts)
}

/// `readv(fd, iov, count)`: many buffers, one read.
///
/// The vectors are filled in order, so what a program sees in its buffers is what one long read
/// would have left there; a short read ends the scatter, and the sum is what arrived.
fn sys_readv(handle: u64, vectors: u64, count: u64) -> u64 {
    let parts = match iovs(vectors, count) {
        Ok(parts) => parts,
        Err(error) => return error as u64,
    };
    let mut total = 0u64;
    for (base, length) in parts.iter() {
        if *length == 0 {
            continue;
        }
        let moved = file_read(handle, *base, *length);
        if moved > (i64::MAX as u64) {
            return if total > 0 { total } else { moved };
        }
        total += moved;
        if moved < *length {
            break;
        }
    }
    total
}

/// `writev(fd, iov, count)`: many buffers, one write, in the same order and with the same
/// list check.
fn sys_writev(handle: u64, vectors: u64, count: u64) -> u64 {
    let parts = match iovs(vectors, count) {
        Ok(parts) => parts,
        Err(error) => return error as u64,
    };
    let mut total = 0u64;
    for (base, length) in parts.iter() {
        if *length == 0 {
            continue;
        }
        let moved = file_write(handle, *base, *length);
        if moved > (i64::MAX as u64) {
            return if total > 0 { total } else { moved };
        }
        total += moved;
        if moved < *length {
            break;
        }
    }
    total
}

/// `dup(fd)`: the lowest free handle naming the same object.
fn sys_dup(old: u64) -> u64 {
    match fs::dup(sched::handles(), old) {
        Ok(handle) => handle,
        Err(error) => error as u64,
    }
}

/// `AT_FDCWD`: the one directory these calls accept, because the namespace has one root.
const AT_FDCWD: u64 = (-100i64) as u64;

/// `openat(dirfd, path, flags, mode)`.
///
/// A translation and not a second implementation: the handle is this kernel's, and what changes is
/// the spelling of the flags. A real directory handle is refused rather than guessed at, because a
/// relative path resolved against the wrong directory is a file nobody named.
fn sys_openat(dirfd: u64, path: u64, flags: u64, mode: u64) -> u64 {
    if dirfd != AT_FDCWD {
        return EINVAL as u64;
    }
    let Some(flags) = linux::linux_flags(flags) else {
        return EINVAL as u64;
    };
    let mut name = [0u8; 96];
    let length = match user_cstring(path, &mut name) {
        Ok(length) => length,
        Err(error) => return error as u64,
    };
    match fs::open(sched::handles(), &name[..length], flags, mode as u32) {
        Ok(handle) => handle,
        Err(error) => error as u64,
    }
}

/// `fstat(fd, buf)`: Linux's 144-byte `struct stat` (`specs/linux-abi.md` §4).
fn sys_fstat(handle: u64, buffer: u64) -> u64 {
    let entry = match fs::stat(sched::handles(), handle) {
        Ok(entry) => entry,
        Err(error) => return error as u64,
    };
    let mut size_bytes = [0u8; 8];
    size_bytes.copy_from_slice(&entry[0..8]);
    let size = u64::from_le_bytes(size_bytes);
    let mut kind_bytes = [0u8; 4];
    kind_bytes.copy_from_slice(&entry[8..12]);
    let kind = u32::from_le_bytes(kind_bytes);
    let mode = if kind == fs::KIND_DIR { 0o040755 } else { 0o100644 };
    let Ok(out) = user_bytes_mut(buffer, 144) else {
        return EFAULT as u64;
    };
    out.copy_from_slice(&linux::stat_x86_64(size, mode));
    0
}
/// `getdents64(fd, buf, count)`: the directory as `linux_dirent64` records.
///
/// A record is `ino: u64`, `off: u64`, `reclen: u16`, `type: u8`, `name`. The namespace already
/// answers with 32-byte records of its own, so this reads one of those and lays it out the way a
/// Linux program expects — and returns 0 at the end, which is how a program stops.
fn sys_getdents64(handle: u64, buffer: u64, count: u64) -> u64 {
    if count == 0 || count > MAX_FILE_IO {
        return EINVAL as u64;
    }
    let mut record = [0u8; 32];
    let Ok(read) = fs::readdir(sched::handles(), handle, &mut record) else {
        return EINVAL as u64;
    };
    if read == 0 {
        return 0;
    }
    let mut ino = [0u8; 8];
    ino.copy_from_slice(&record[0..8]);
    let mut kind = [0u8; 4];
    kind.copy_from_slice(&record[8..12]);
    let name_bytes = &record[16..32];
    let name_end = name_bytes.iter().position(|byte| *byte == 0).unwrap_or(16);
    let name = &name_bytes[..name_end];
    // 19 bytes of header, the name, and padding to eight: the record a program can walk.
    let needed = (19 + name.len() + 7) & !7usize;
    if needed as u64 > count {
        return EINVAL as u64;
    }
    let Ok(out) = user_bytes_mut(buffer, needed as u64) else {
        return EFAULT as u64;
    };
    out.fill(0);
    out[0..8].copy_from_slice(&ino);
    out[8..16].copy_from_slice(&0u64.to_le_bytes());
    out[16..18].copy_from_slice(&(needed as u16).to_le_bytes());
    out[18] = if u32::from_le_bytes(kind) == fs::KIND_DIR { 4 } else { 8 };
    out[19..19 + name.len()].copy_from_slice(name);
    needed as u64
}

/// `pread64(fd, buf, count, offset)`: a read at a position that does not move the handle.
///
/// The offset is put where the read will look and put back afterwards, so a program that mixes
/// `read` and `pread64` sees one offset and not two.
fn sys_pread64(handle: u64, buffer: u64, count: u64, offset: u64) -> u64 {
    if count > MAX_FILE_IO {
        return EINVAL as u64;
    }
    let Ok(saved) = fs::seek(sched::handles(), handle, 0, 1) else {
        return EINVAL as u64;
    };
    if fs::seek(sched::handles(), handle, offset as i64, 0).is_err() {
        return EINVAL as u64;
    }
    let answer = file_read(handle, buffer, count);
    let _ = fs::seek(sched::handles(), handle, saved as i64, 0);
    answer
}

/// `pwrite64(fd, buf, count, offset)`: a write at a position that does not move the handle.
fn sys_pwrite64(handle: u64, buffer: u64, count: u64, offset: u64) -> u64 {
    if count > MAX_FILE_IO {
        return EINVAL as u64;
    }
    let Ok(saved) = fs::seek(sched::handles(), handle, 0, 1) else {
        return EINVAL as u64;
    };
    if fs::seek(sched::handles(), handle, offset as i64, 0).is_err() {
        return EINVAL as u64;
    }
    let answer = file_write(handle, buffer, count);
    let _ = fs::seek(sched::handles(), handle, saved as i64, 0);
    answer
}

/// `arch_prctl`: only the two codes a 64-bit program's `_start` uses.
///
/// `ARCH_SET_FS` writes the thread pointer into `IA32_FS_BASE`, which is where a long-mode
/// segment is read from; `ARCH_GET_FS` reads it back out. Every other code is `-EINVAL` rather
/// than a guess, because a code this kernel does not implement is a promise it cannot keep.
fn sys_arch_prctl(code: u64, address: u64) -> u64 {
    const ARCH_SET_FS: u64 = 0x1002;
    const ARCH_GET_FS: u64 = 0x1003;
    match code {
        ARCH_SET_FS => {
            sched::set_fs_base(address);
            0
        }
        ARCH_GET_FS => {
            let (base, _, _, _) = sched::startup_state();
            let Ok(destination) = user_bytes_mut(address, 8) else {
                return EFAULT as u64;
            };
            destination.copy_from_slice(&base.to_le_bytes());
            0
        }
        _ => EINVAL as u64,
    }
}

/// `set_tid_address(ptr)`: remembered, and answered with the tid the caller is.
///
/// The pointer is where a `CLONE_CHILD_CLEARTID` futex is cleared when this thread ends, which
/// is the teardown path's business; the call itself only has to keep the promise and say who the
/// caller is.
fn sys_set_tid_address(address: u64) -> u64 {
    sched::set_tid_address(address);
    sched::current_tid()
}

/// `set_robust_list(ptr, len)`: the robust futex list's head and its length.
///
/// A length other than the one this ABI defines is refused: the list is walked by the kernel at
/// thread exit, and a length it does not understand is a length it would walk wrongly.
fn sys_set_robust_list(address: u64, length: u64) -> u64 {
    const ROBUST_LIST_SIZE: u64 = 24;
    if length != ROBUST_LIST_SIZE {
        return EINVAL as u64;
    }
    sched::set_robust_list(address, length);
    0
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

/// `tty_read(buf, n)`: up to `n` characters, blocking while there are none.
///
/// The whole range is checked before a character is taken, so a call that fails
/// with `-EFAULT` has consumed nothing (`specs/tty.md` T2). Running with
/// interrupts off is fine: a call that must wait gives up the CPU through
/// `tty::read`, which is the same path `proc_wait` takes.
fn tty_read(buffer: u64, length: u64) -> u64 {
    let Ok(destination) = user_bytes_mut(buffer, length) else {
        return EFAULT as u64;
    };
    crate::tty::read(destination) as u64
}

/// `tty_write(buf, n)`: raw bytes, no prefix and no newline.
///
/// The console's output side for a program that is drawing a prompt rather than
/// writing a log line (`specs/tty.md` T15).
fn tty_write(buffer: u64, length: u64) -> u64 {
    let Ok(bytes) = user_bytes(buffer, length) else {
        return EFAULT as u64;
    };
    crate::tty::write(bytes);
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
    // A shared page is read-only in this process's table, so the kernel has to
    // make its own private copy before it can write the status into it
    // (`specs/cow.md` C4). A promised page has to exist for the same reason.
    if end > user::LIMIT || !crate::sched::touch_user_range(address, end, true) {
        return Err(EFAULT);
    }
    if !crate::mem::paging::user_pages_writable(address, end) {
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
    // `WNOHANG` is Linux's 1: report a child that has not ended instead of waiting for it.
    // A negative pid is reserved for the `wait4`-style group selectors that do not
    // exist yet; rejecting it beats pretending to understand it.
    const WNOHANG: u64 = 1;
    if flags & !WNOHANG != 0 || (pid as i64) < 0 {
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
                let encoded = if sched::current_personality() == PERSONALITY_LINUX {
                    // Linux's wait word: a signalled child carries the signal in the low seven
                    // bits, an exited child carries the status in bits 8..15. The values this
                    // kernel stores are 128+signum (or a fault vector) with `faulted` set, so
                    // the low bits are the signal in both cases.
                    if child.faulted {
                        (child.value & 0x7f) as u32
                    } else {
                        ((child.value & 0xff) << 8) as u32
                    }
                } else if child.faulted {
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
        if flags & WNOHANG != 0 {
            return 0;
        }
        sched::block_until(sched::WaitFor::Child(pid));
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
            // A promised page is filled here: the string may be sitting on a
            // stack page the program has not written to yet, which is exactly
            // where an argument string lives (`specs/cow.md` D2).
            if !crate::sched::touch_user_range(page, page + 1, false) {
                return Err(EFAULT);
            }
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
/// Whether a path names an image the Linux personality owns: anything under the compatibility
/// prefix `specs/linux-abi.md` §5 uses.
fn linux_image(path: &[u8]) -> bool {
    path.starts_with(b"/system/lib/linux/") || path.starts_with(b"/disk/system/lib/linux/")
}

fn proc_exec(path: u64, argv: u64, envp: u64) -> u64 {
    // Before the first check: what the log reports as an attempt is every call, so a
    // refused one is visible rather than inferred from the absence of a success.
    sched::note_exec_attempt();

    let mut name = [0u8; MAX_EXEC_STRING];
    let length = match user_cstring(path, &mut name) {
        Ok(length) => length,
        Err(error) => return error as u64,
    };
    // The namespace decides, and it decides the same way for `exec` as for
    // `file_open`: `EINVAL` for a path that is not a name (the empty one included),
    // `ENOENT` for a name it does not have, `EISDIR` for the root, `EACCES` for a
    // file that is not executable (`specs/ramfs.md` F2, F19). Answering differently
    // in the two calls would make the same string mean different things depending on
    // which syscall received it.
    let image = match crate::fs::executable(&name[..length]) {
        Ok(image) => image,
        Err(error) => return error as u64,
    };

    // A path inside an app view makes the caller that application, and a path anywhere else
    // makes it an ordinary program again (`specs/sandbox.md` §4). The index is looked up once,
    // here, so the enforcement point never has to parse a path to find out who is asking.
    crate::sched::set_current_app(crate::storage::app_index(&name[..length]));
    // The personality is decided by where the image lives, once, here: an image under the Linux
    // compatibility prefix speaks Linux's numbers, everything else speaks this kernel's
    // (`specs/linux-abi.md` §2 rule 1, §5).
    crate::sched::set_current_personality(if linux_image(&name[..length]) { 1 } else { 0 });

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

/// `thread_create(struct thread_req *req)`: the four words the ABI puts in it
/// (`specs/threads.md` T4).
///
/// The whole request is read before anything is created, so a request half in a
/// page the caller may not read and half in one it may is a refusal rather than a
/// thread with three of its four arguments (`T5`).
fn thread_create(request: u64) -> u64 {
    match read_thread_request(request) {
        Ok(words) => sched::thread_create(words[0], words[1], words[2], words[3]),
        Err(error) => error as u64,
    }
}

/// Reads `struct thread_req` out of the caller's memory.
fn read_thread_request(request: u64) -> Result<[u64; 4], i64> {
    let size = (core::mem::size_of::<u64>() * 4) as u64;
    let bytes = user_bytes(request, size)?;
    let mut words = [0u64; 4];
    for (index, word) in words.iter_mut().enumerate() {
        let at = index * 8;
        *word = u64::from_le_bytes(bytes[at..at + 8].try_into().map_err(|_| EFAULT)?);
    }
    Ok(words)
}

/// Called from the assembly stub with the saved registers.
///
/// A syscall number the kernel does not have returns `-ENOSYS`; it is not an
/// exception, and a program discovering what the kernel can do is normal.
#[no_mangle]
pub extern "C" fn ofs_syscall_dispatch(args: *mut SyscallArgs) -> u64 {
    // Taken here and released on the way out, with every context switch inside
    // releasing it in between (`specs/smp.md` M5, M8).
    let lock = &crate::cpu::percpu::KERNEL_LOCK;
    lock.enter();
    let result = dispatch_locked(args);
    lock.leave();
    result
}

/// What the boot asks the two tables, through the same dispatch a program reaches.
///
/// A program's road is `dispatch_locked` → `dispatch_number`; this walks it with a frame of its
/// own so the two answers that matter are observed and not argued: a Linux-numbered `getpid`
/// answered, and a call this kernel does not have refused with `ENOSYS` and said once.
pub fn linux_boot_test() -> bool {
    use crate::console;

    let mut args = SyscallArgs {
        number: 39,
        a1: 0,
        a2: 0,
        a3: 0,
        a4: 0,
        a5: 0,
        a6: 0,
        user_rip: user::CODE_BASE,
        user_rflags: 0x202,
        rbx: 0,
        rbp: 0,
        r12: 0,
        r13: 0,
        r14: 0,
        r15: 0,
        user_rsp: 0,
    };

    // As this kernel's ABI, 39 is a number nothing defines; as Linux's it is `getpid`.
    let plain = dispatch_number(&mut args, args.number);
    crate::sched::set_current_personality(PERSONALITY_LINUX);
    let linux = dispatch_locked(&mut args);
    console::print("[ofs-kernel] linux: number 39 is ");
    console::print_dec(plain);
    console::print(" in this kernel's table and ");
    console::print_dec(linux);
    console::println(" when it is Linux's getpid");

    // And a call the table does not have: refused through the same branch, once.
    let mut missing = SyscallArgs { number: 334, ..args };
    let refused = dispatch_locked(&mut missing);
    crate::sched::set_current_personality(0);
    console::print("[ofs-kernel] linux: number 334 is refused with ");
    console::print_dec((refused as i64).unsigned_abs());
    console::println("");

    // `uname`, the one answer that is a string a program reads and believes. The encoding is
    // tested here, and the pointer check is tested from the other side: a buffer in kernel
    // memory must be refused, which is the negative half §8 asks of every call.
    let mut uts = [0u8; 65 * 6];
    uname_into(&mut uts);
    let mut fields = [""; 4];
    for index in 0..4 {
        let at = index * 65;
        let raw = &uts[at..at + 65];
        let end = raw.iter().position(|byte| *byte == 0).unwrap_or(65);
        fields[index] = core::str::from_utf8(&raw[..end]).unwrap_or("?");
    }
    console::print("[ofs-kernel] linux: uname says sysname \"");
    console::print(fields[0]);
    console::print("\", nodename \"");
    console::print(fields[1]);
    console::print("\", release \"");
    console::print(fields[2]);
    console::print("\", version \"");
    console::print(fields[3]);
    console::println("\"");
    let refused_pointer = sys_uname(0x4000_1000);

    // `brk`, the answers a kernel context can honestly prove: where the heap would start, that
    // asking twice says the same thing, and that a request it cannot serve leaves the break
    // where it was. The growth itself needs an address space, and the boot's own context has
    // none -- `last message: 0 regions` -- so growing is proved by the user-mode test instead of
    // pretended here.
    let start = sys_brk(0);
    let same = sys_brk(0);
    let below = sys_brk(start.saturating_sub(4096));
    console::print("[ofs-kernel] linux: brk says ");
    console::print_hex(start);
    console::print(" twice (");
    console::print_hex(same);
    console::print(") and a request below it answers ");
    console::print_hex(below);
    console::println("");
    let untouched = start == same && below == start;

    // The rest of the startup group, asked the way `_start` asks: set the thread pointer and read
    // it back, set the tid address (the answer is who you are), and set the robust list.
    let tid = sys_set_tid_address(0x7000_0010);
    let robust_ok = sys_set_robust_list(0x7000_0020, 24);
    let robust_bad = sys_set_robust_list(0x7000_0020, 16);
    let prctl_bad = sys_arch_prctl(0x2001, 0);
    console::print("[ofs-kernel] linux: startup group says tid ");
    console::print_dec(tid);
    console::print(", robust-list ");
    console::print_dec(robust_ok);
    console::print(" for 24 bytes and ");
    console::print_dec((robust_bad as i64).unsigned_abs());
    console::print(" for 16, and arch_prctl of an unknown code ");
    console::print_dec((prctl_bad as i64).unsigned_abs());
    console::println("");
    let startup_ok = robust_ok == 0 && robust_bad == EINVAL as u64 && prctl_bad == EINVAL as u64;

    // The file group, the part a kernel context can prove: Linux's `struct stat` has the offsets
    // and the two mode bits a program compiles against, and a path handed over in kernel memory is
    // refused rather than read. The handle path itself belongs to the user-mode test -- the same
    // lesson `uname` taught, and the reason both probes ask the encoding and the check.
    let stat = linux::stat_x86_64(1024, 0o100644);
    let mut size = [0u8; 8];
    size.copy_from_slice(&stat[48..56]);
    let mut mode = [0u8; 4];
    mode.copy_from_slice(&stat[24..28]);
    console::print("[ofs-kernel] linux: a stat of 1024 bytes is ");
    console::print_dec(u64::from_le_bytes(size));
    console::print(" bytes, mode ");
    console::print_hex(u64::from(u32::from_le_bytes(mode)) as u64);
    console::print(", and a kernel path is refused with ");
    let mut name = [0u8; 16];
    name[..5].copy_from_slice(b"/motd");
    let refused_path = sys_openat(AT_FDCWD, name.as_ptr() as u64, 0, 0);
    console::print_dec((refused_path as i64).unsigned_abs());
    console::println("");
    let file_ok = u64::from_le_bytes(size) == 1024
        && u32::from_le_bytes(mode) == 0o100644
        && refused_path == EFAULT as u64;

    // The process group, the half a kernel context can answer: the parent pid, and `clone`'s
    // rejection of a flag this kernel cannot honour. `specs/linux-abi.md` §8 rule 3 demands the
    // rejection rather than an approximation, and the probe asks for it on purpose.
    let parent = sys_dispatch_getppid();
    let refused_flags = sys_clone(0x0000_0100, 0, &args); // CLONE_VM: a shared address space
    let refused_stack = sys_clone(17, 0x7000_0000, &args); // a new stack this kernel cannot build
    console::print("[ofs-kernel] linux: getppid says ");
    console::print_dec(parent);
    console::print(", clone of CLONE_VM is refused with ");
    console::print_dec((refused_flags as i64).unsigned_abs());
    console::print(" and a named stack with ");
    console::print_dec((refused_stack as i64).unsigned_abs());
    console::println("");
    let process_ok = refused_flags == EINVAL as u64 && refused_stack == EINVAL as u64;

    // --- the Linux boundary: translated errors and the new call groups ------------
    // The probes below go through `dispatch_locked` as a `LINUX` process would, so the
    // numbers printed are the ones a program actually hears: Linux's errno numbers, not this
    // kernel's. A kernel-side probe that called an arm directly would print the native error
    // and the two would be indistinguishable from a broken translation.
    crate::sched::set_current_personality(PERSONALITY_LINUX);
    let err_close = kernel_call(3, 999, 0, 0, 0, 0, 0);
    let err_dup = kernel_call(32, 999, 0, 0, 0, 0, 0);
    let err_dup2 = kernel_call(33, 999, 2, 0, 0, 0, 0);
    let err_fcntl = kernel_call(72, 0, 3, 0, 0, 0, 0);
    let err_readv_size = kernel_call(19, 999, 0x7000_0000, 0, 0, 0, 0);
    let err_readv_fault = kernel_call(19, 999, 0x7000_0000, 1, 0, 0, 0);
    let err_kill_pid = kernel_call(62, 0, 10, 0, 0, 0, 0);
    let err_kill_dead = kernel_call(62, 99_999, 0, 0, 0, 0, 0);
    let err_kill_sig = kernel_call(62, 99_999, 65, 0, 0, 0, 0);
    let err_tgkill_dead = kernel_call(234, 99_999, 99_999, 0, 0, 0, 0);
    let err_action_kill = kernel_call(13, 9, 0, 0, 8, 0, 0);
    let err_action_stop = kernel_call(13, 19, 0, 0, 8, 0, 0);
    let err_action_size = kernel_call(13, 10, 0, 0, 4, 0, 0);
    let err_action_old = kernel_call(13, 10, 0, 0x7000_0000, 8, 0, 0);
    let err_mask_how = kernel_call(14, 3, 0, 0, 8, 0, 0);
    let err_mask_size = kernel_call(14, 0, 0, 0, 4, 0, 0);
    let uid = kernel_call(102, 0, 0, 0, 0, 0, 0);
    let gid = kernel_call(104, 0, 0, 0, 0, 0, 0);
    let euid = kernel_call(107, 0, 0, 0, 0, 0, 0);
    let egid = kernel_call(108, 0, 0, 0, 0, 0, 0);
    let yield_ok = kernel_call(24, 0, 0, 0, 0, 0, 0);
    crate::sched::set_current_personality(0);

    let negative = |value: u64| (value as i64).unsigned_abs();
    console::print("[ofs-kernel] linux: through the table a bad close answers ");
    console::print_dec(negative(err_close));
    console::print(", dup ");
    console::print_dec(negative(err_dup));
    console::print(", dup2 ");
    console::print_dec(negative(err_dup2));
    console::print(", an unknown fcntl command ");
    console::print_dec(negative(err_fcntl));
    console::print(", a readv of no vectors ");
    console::print_dec(negative(err_readv_size));
    console::print(" and a readv list in kernel memory ");
    console::print_dec(negative(err_readv_fault));
    console::println("");
    let errno_ok = err_close == (-9i64) as u64
        && err_dup == (-9i64) as u64
        && err_dup2 == (-9i64) as u64
        && err_fcntl == (-22i64) as u64
        && err_readv_size == (-22i64) as u64
        && err_readv_fault == (-14i64) as u64;

    console::print("[ofs-kernel] linux: kill and signals through the table answer ");
    console::print_dec(negative(err_kill_pid));
    console::print(", ");
    console::print_dec(negative(err_kill_dead));
    console::print(", ");
    console::print_dec(negative(err_kill_sig));
    console::print(", ");
    console::print_dec(negative(err_tgkill_dead));
    console::print(", ");
    console::print_dec(negative(err_action_kill));
    console::print(", ");
    console::print_dec(negative(err_action_stop));
    console::print(", ");
    console::print_dec(negative(err_action_size));
    console::print(", ");
    console::print_dec(negative(err_action_old));
    console::print(", ");
    console::print_dec(negative(err_mask_how));
    console::print(" and ");
    console::print_dec(negative(err_mask_size));
    console::println("");
    let signal_calls_ok = err_kill_pid == (-22i64) as u64
        && err_kill_dead == (-3i64) as u64
        && err_kill_sig == (-22i64) as u64
        && err_tgkill_dead == (-3i64) as u64
        && err_action_kill == (-22i64) as u64
        && err_action_stop == (-22i64) as u64
        && err_action_size == (-22i64) as u64
        && err_action_old == (-14i64) as u64
        && err_mask_how == (-22i64) as u64
        && err_mask_size == (-22i64) as u64;

    console::print("[ofs-kernel] linux: uid, gid, euid, egid and sched_yield answer ");
    console::print_dec(uid);
    console::print(", ");
    console::print_dec(gid);
    console::print(", ");
    console::print_dec(euid);
    console::print(", ");
    console::print_dec(egid);
    console::print(" and ");
    console::print_dec(yield_ok);
    console::println("");
    let identity_ok = uid == 0 && gid == 0 && euid == 0 && egid == 0 && yield_ok == 0;

    // Not `linux != 0`: the boot's own context has no pid, so `getpid` answers zero here and a
    // real pid there. What is asserted is the difference the table makes -- undefined as this
    // kernel's number, answered as Linux's -- and the refusal of a number neither has. The
    // refusal is Linux's 38 because it came back through the translation (`linux::errno`).
    console::print("[ofs-kernel] linux: uname on a kernel pointer is refused with ");
    console::print_dec((refused_pointer as i64).unsigned_abs());
    console::println("");
    refused == ((-linux::errno(-ENOSYS)) as u64)
        && plain != linux
        && refused_pointer == EFAULT as u64
        && untouched
        && startup_ok
        && file_ok
        && process_ok
        && errno_ok
        && signal_calls_ok
        && identity_ok
}

/// Builds a syscall frame the boot can ask the dispatcher a question with, as if the running
/// context were the program in that frame. The caller sets the personality first.
fn kernel_call(number: u64, a1: u64, a2: u64, a3: u64, a4: u64, a5: u64, a6: u64) -> u64 {
    let mut frame = SyscallArgs {
        number,
        a1,
        a2,
        a3,
        a4,
        a5,
        a6,
        user_rip: user::CODE_BASE,
        user_rflags: 0x202,
        rbx: 0,
        rbp: 0,
        r12: 0,
        r13: 0,
        r14: 0,
        r15: 0,
        user_rsp: 0,
    };
    dispatch_locked(&mut frame)
}

/// The dispatch proper, called with the kernel lock held.
///
/// The frame is mutable because a delivered signal rewrites it: a caught signal enters its
/// handler with the interrupted registers saved in a frame on the user stack, and `rt_sigreturn`
/// writes the saved registers back into this very frame before the stub restores them.
fn dispatch_locked(args: *mut SyscallArgs) -> u64 {
    // SAFETY: the caller built this frame on the kernel stack and passed its address; nothing
    // else has a reference to it.
    let number = unsafe { (*args).number };
    // A `LINUX` process writes Linux's numbers, and the translation is a table because those
    // numbers are not ordered by anything (`specs/linux-abi.md` §3). A number the table does
    // not have is `ENOSYS` and a line, once per process, so the coverage list grows from what
    // real programs ask for instead of from what a reader imagined.
    if sched::current_personality() == PERSONALITY_LINUX {
        let Some(translated) = linux::translate(number) else {
            note_missing_linux_call(number);
            return linux::errno_result(ENOSYS as u64);
        };
        let raw = dispatch_number(args, translated);
        // `rt_sigreturn` puts the interrupted call's `%rax` back into the frame as part of
        // restoring the context; that value is already a program value, not this kernel's errno.
        let result = if translated == SYS_SYS_RT_SIGRETURN {
            raw
        } else {
            linux::errno_result(raw)
        };
        return crate::signal::deliver_on_syscall_return(args, result);
    }
    dispatch_number(args, number)
}

/// Says once, per process, which Linux call was missing.
///
/// Once and not per call: a program that polls a call it cannot have would bury every other
/// line in the log, and the first one is the information (`specs/linux-abi.md` §3).
fn note_missing_linux_call(number: u64) {
    // SAFETY: single-threaded under the kernel lock; `CURRENT` names a running context.
    let slot = crate::sched::current_slot();
    // SAFETY: single-threaded under the kernel lock; `CURRENT` names a running context, and the
    // table is indexed by its slot, which is in range by construction.
    let reported = unsafe { &mut MISSING_LINUX_REPORTED[slot] };
    if *reported {
        return;
    }
    *reported = true;
    console::print("[ofs-kernel] linux: pid 0 asked for ");
    console::print(linux::name(number));
    console::print(" (");
    console::print_dec(number);
    console::println("), which this kernel does not implement");
}

/// The dispatch, with the number as the caller wrote it.
///
/// A `LINUX` personality process writes Linux's numbers, so the number is translated first and
/// then dispatched through the same arms: one implementation of every call, two tables of
/// numbers (`specs/linux-abi.md` §3, §4).
fn dispatch_number(frame: *mut SyscallArgs, number: u64) -> u64 {
    // SAFETY: the frame lives on the kernel stack for the duration of the call. It is copied so
    // that no reference to it is held while a handler such as `rt_sigreturn` writes through the
    // pointer; the copy is what the match arms read.
    let args = unsafe { *frame };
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

    match number {
        SYS_PROC_EXIT => sched::exit_current(args.a1, false),
        SYS_PROC_FORK => sched::fork_current(&args),
        SYS_PROC_EXEC => proc_exec(args.a1, args.a2, args.a3),
        SYS_PROC_WAIT => proc_wait(args.a1, args.a2, args.a3),
        SYS_PROC_GETPID => sched::current_pid(),
        SYS_PROC_LIST => proc_list(args.a1, args.a2),
        // The two that answer with a sign: an address is never zero, so a negative
        // result is the only way a caller hears "no" (`specs/syscall-ofs.md` §7.7).
        SYS_MEM_MAP => mem_map(args.a1, args.a2, args.a3, args.a4, args.a5, args.a6) as u64,
        SYS_MEM_UNMAP => mem_unmap(args.a1, args.a2) as u64,
        SYS_THREAD_CREATE => thread_create(args.a1),
        SYS_THREAD_EXIT => sched::exit_thread(args.a1),
        SYS_THREAD_YIELD => sched::thread_yield(),
        SYS_THREAD_SETAFFINITY => sched::thread_setaffinity(args.a1, args.a2),
        SYS_FILE_OPEN => file_open(args.a1, args.a2, args.a3),
        SYS_FILE_CLOSE => file_close(args.a1),
        SYS_FILE_READ => file_read(args.a1, args.a2, args.a3),
        SYS_FILE_WRITE => file_write(args.a1, args.a2, args.a3),
        SYS_FILE_SEEK => file_seek(args.a1, args.a2 as i64, args.a3 as u32),
        SYS_FILE_STAT => file_stat(args.a1, args.a2),
        SYS_FILE_READDIR => file_readdir(args.a1, args.a2, args.a3),
        SYS_SNAP_CREATE => snap_create(args.a1, args.a2),
        SYS_SNAP_ACTIVATE => snap_activate(args.a1, args.a2),
        SYS_PIPE => pipe(args.a1),
        SYS_CLOCK_GET => clock_get(args.a1 as u32, args.a2),
        SYS_GETTIMEOFDAY => gettimeofday(args.a1, args.a2),
        SYS_GETTID => sched::current_tid(),
        SYS_TTY_READ => tty_read(args.a1, args.a2),
        SYS_TTY_WRITE => tty_write(args.a1, args.a2),
        SYS_LOG_WRITE => log_write(args.a1 as u32, args.a2, args.a3),
        SYS_SYS_UNAME => sys_uname(args.a1),
        SYS_SYS_BRK => sys_brk(args.a1),
        SYS_SYS_ARCH_PRCTL => sys_arch_prctl(args.a1, args.a2),
        SYS_SYS_SET_TID_ADDRESS => sys_set_tid_address(args.a1),
        SYS_SYS_SET_ROBUST_LIST => sys_set_robust_list(args.a1, args.a2),
        SYS_SYS_OPENAT => sys_openat(args.a1, args.a2, args.a3, args.a4),
        SYS_SYS_FSTAT => sys_fstat(args.a1, args.a2),
        SYS_SYS_GETDENTS64 => sys_getdents64(args.a1, args.a2, args.a3),
        SYS_SYS_PREAD64 => sys_pread64(args.a1, args.a2, args.a3, args.a4),
        SYS_SYS_PWRITE64 => sys_pwrite64(args.a1, args.a2, args.a3, args.a4),
        SYS_SYS_GETPPID => sched::current_parent_pid(),
        SYS_SYS_CLONE => sys_clone(args.a1, args.a2, &args),
        SYS_SYS_DUP2 => sys_dup2(args.a1, args.a2),
        SYS_SYS_FCNTL => sys_fcntl(args.a1, args.a2, args.a3),
        SYS_SYS_READV => sys_readv(args.a1, args.a2, args.a3),
        SYS_SYS_WRITEV => sys_writev(args.a1, args.a2, args.a3),
        SYS_SYS_DUP => sys_dup(args.a1),
        SYS_SYS_GETUID => 0,
        SYS_SYS_GETGID => 0,
        SYS_SYS_GETEUID => 0,
        SYS_SYS_GETEGID => 0,
        SYS_SYS_RT_SIGACTION => crate::signal::rt_sigaction(args.a1, args.a2, args.a3, args.a4),
        SYS_SYS_RT_SIGPROCMASK => {
            crate::signal::rt_sigprocmask(args.a1, args.a2, args.a3, args.a4)
        }
        SYS_SYS_RT_SIGRETURN => crate::signal::rt_sigreturn(frame),
        SYS_SYS_KILL => crate::signal::kill(args.a1, args.a2),
        SYS_SYS_TGKILL => crate::signal::tgkill(args.a1, args.a2, args.a3),
        _ => ENOSYS as u64,
    }
}

/// `mem_map`: create an anonymous mapping, or explain why not.
///
/// The arguments are Linux's `mmap`, minus the parts v0.1 does not implement: a
/// file behind the pages (`MAP_ANONYMOUS` is required) and a hint that may be
/// ignored (`MAP_FIXED` or nothing). Everything the space refuses comes back as
/// `-errno` rather than zero, and a successful address is never zero, so a caller
/// can tell the two apart by the sign (`specs/syscall-ofs.md` §7.7).
fn mem_map(hint: u64, len: u64, prot: u64, flags: u64, fd: u64, off: u64) -> i64 {
    // A flag this kernel does not implement is a promise it cannot keep, and a
    // program that asked for it would rather be told than silently get less.
    // `MAP_PRIVATE` is what every mapping here already is, so it is accepted; `MAP_SHARED`
    // and the rest are not this kernel's to offer.
    if flags & !(MAP_PRIVATE | MAP_FIXED | MAP_ANONYMOUS) != 0 {
        return EINVAL;
    }
    // `PROT_NONE` is refused rather than approximated. A present page is readable
    // on x86_64 and there is no bit that says otherwise, so a region every access
    // must fault on would have to be a region with no entry at all -- which is a
    // guard page, and belongs to the slice that can also `mprotect` one
    // (`specs/vma.md` §7).
    if prot & !(PROT_READ | PROT_WRITE | PROT_EXEC) != 0
        || prot & (PROT_READ | PROT_WRITE | PROT_EXEC) == 0
    {
        return EINVAL;
    }
    // The one kind of mapping there is. A file behind the pages is a slice of its
    // own, because it has a backing store to specify (`specs/vma.md` §7).
    if flags & MAP_ANONYMOUS == 0 {
        return ENOSYS;
    }
    // Linux callers pass fd = -1 with `MAP_ANONYMOUS` (glibc does), and this kernel's own
    // callers pass 0; both mean "no file". Any other descriptor or a non-zero offset asks
    // for something else and is refused.
    if (fd != 0 && fd != (-1i64 as u64)) || off != 0 {
        return EINVAL;
    }
    let write = prot & PROT_WRITE != 0;
    let execute = prot & PROT_EXEC != 0;
    let fixed = flags & MAP_FIXED != 0;
    match sched::mem_map(hint, len, write, execute, fixed) {
        Ok(address) => address as i64,
        Err(error) => map_errno(error),
    }
}

/// `mem_unmap`: remove a range, and release what it held.
fn mem_unmap(address: u64, len: u64) -> i64 {
    match sched::mem_unmap(address, len) {
        Ok(()) => 0,
        Err(error) => map_errno(error),
    }
}

/// The `-errno` a refused mapping answers with.
fn map_errno(error: crate::mem::address_space::MapError) -> i64 {
    use crate::mem::address_space::MapError;
    match error {
        // An argument the kernel will not guess at.
        MapError::Invalid => EINVAL,
        // A range that cannot be placed: no room, or `MAP_FIXED` over somebody
        // else's mapping.
        MapError::NoMemory => ENOMEM,
    }
}

/// Returns a user buffer the kernel may write, or `EFAULT`.
///
/// The same checks as `user_bytes`, with the writability this time: a read into a
/// read-only page is a kernel page fault, so it has to be refused before the copy
/// rather than after (`specs/ramfs.md` F11).
pub(crate) fn user_bytes_mut(address: u64, length: u64) -> Result<&'static mut [u8], i64> {
    if length == 0 {
        return Ok(&mut []);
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
    if !crate::sched::touch_user_range(address, end, true) {
        return Err(EFAULT);
    }
    if !crate::mem::paging::user_pages_writable(address, end) {
        return Err(EFAULT);
    }
    // SAFETY: every page in the range is mapped and writable from ring 3, and no
    // other process can reach this one's window. Handed back as `'static` for the
    // same reason as `user_bytes`: the pages outlive the call, and the caller must
    // not keep the slice.
    Ok(unsafe { core::slice::from_raw_parts_mut(address as *mut u8, length as usize) })
}

/// The most bytes one `file_*` call moves. A program may ask for more; it is told
/// no rather than given a copy that would block the kernel for a while.
const MAX_FILE_IO: u64 = 64 * 1024;

/// `file_open(path, flags, mode)`.
fn file_open(path: u64, flags: u64, mode: u64) -> u64 {
    let mut name = [0u8; 64];
    let length = match user_cstring(path, &mut name) {
        Ok(length) => length,
        Err(error) => return error as u64,
    };
    match fs::open(sched::handles(), &name[..length], flags as u32, mode as u32) {
        Ok(handle) => handle,
        Err(error) => error as u64,
    }
}

/// `snap_create(name, flags)`: a snapshot of the current subvolume, one insert.
///
/// The name is read with the same bounds as a file name (`specs/syscall-ofs.md` F24), and
/// the flags are checked before anything is written, so a call that fails leaves no record.
fn snap_create(name: u64, flags: u64) -> u64 {
    if flags != 0 {
        return EINVAL as u64;
    }
    let mut buffer = [0u8; 64];
    let length = match user_cstring(name, &mut buffer) {
        Ok(length) => length,
        Err(error) => return error as u64,
    };
    match crate::storage::snap_create(&buffer[..length]) {
        Ok(generation) => generation,
        Err(error) => error as u64,
    }
}

/// `snap_activate(id, flags)`: point the root subvolume back at a snapshot.
fn snap_activate(generation: u64, flags: u64) -> u64 {
    if flags != 0 {
        return EINVAL as u64;
    }
    match crate::storage::snap_activate(generation) {
        Ok(value) => value,
        Err(error) => error as u64,
    }
}

/// `file_close(handle)`.
fn file_close(handle: u64) -> u64 {
    match fs::close(sched::handles(), handle) {
        Ok(value) => value,
        Err(error) => error as u64,
    }
}

/// `file_read(handle, buf, n)`.
fn file_read(handle: u64, buffer: u64, count: u64) -> u64 {
    if count > MAX_FILE_IO {
        return EINVAL as u64;
    }
    let Ok(dst) = user_bytes_mut(buffer, count) else {
        return EFAULT as u64;
    };
    match fs::read(sched::handles(), handle, dst) {
        Ok(bytes) => bytes,
        Err(error) => error as u64,
    }
}

/// `file_write(handle, buf, n)`.
fn file_write(handle: u64, buffer: u64, count: u64) -> u64 {
    if count > MAX_FILE_IO {
        return EINVAL as u64;
    }
    let Ok(src) = user_bytes(buffer, count) else {
        return EFAULT as u64;
    };
    match fs::write(sched::handles(), handle, src) {
        Ok(bytes) => bytes,
        Err(error) => error as u64,
    }
}

/// `proc_list(buf, n)`: 16-byte records for the processes that exist.
///
/// The buffer is checked before anything is written, so a refused call leaves the
/// caller's memory alone and returns a number it can distinguish from a short
/// write (`specs/shell.md` S11).
fn proc_list(buffer: u64, length: u64) -> u64 {
    if length == 0 || length % 16 != 0 {
        return EINVAL as u64;
    }
    let Ok(destination) = user_bytes_mut(buffer, length) else {
        return EFAULT as u64;
    };
    sched::list_processes(destination) as u64
}

/// `clock_get(clock_id, struct ofs_timespec *)`: time since boot.
///
/// Only `CLOCK_MONOTONIC` (0) is implemented, because the tick is the only clock the
/// kernel has: a wall clock that reported the epoch until there is an RTC driver
/// would be a more convincing lie than a refusal. The nanosecond field carries the
/// tick's 10 ms grain rather than pretending to a finer one
/// (`specs/syscall-ofs.md` §4, `specs/resilience.md` R11).
///
/// `struct ofs_timespec` is two signed 64-bit fields, seconds then nanoseconds.
fn clock_get(clock: u32, out: u64) -> u64 {
    const CLOCK_MONOTONIC: u32 = 0;
    if clock != CLOCK_MONOTONIC {
        return EINVAL as u64;
    }
    let Ok(destination) = user_bytes_mut(out, 16) else {
        return EFAULT as u64;
    };
    let millis = crate::time::uptime_millis();
    let seconds = (millis / 1000) as i64;
    let nanos = ((millis % 1000) * 1_000_000) as i64;
    destination[0..8].copy_from_slice(&seconds.to_le_bytes());
    destination[8..16].copy_from_slice(&nanos.to_le_bytes());
    0
}

/// `gettimeofday(struct timeval *tv, struct timezone *tz)`: the Linux call.
///
/// Same monotonic clock as `clock_gettime`, in Linux's `timeval` (seconds and microseconds).
/// `tz` is legacy and ignored by Linux since 2.6; when non-null it is written as two zero
/// 32-bit fields, which is a defined answer instead of a lie about an offset. Both pointers
/// are proved before either is written, so a bad `tz` does not leave `tv` half-updated.
fn gettimeofday(tv: u64, tz: u64) -> u64 {
    let tv_out = if tv != 0 {
        match user_bytes_mut(tv, 16) {
            Ok(out) => Some(out),
            Err(error) => return error as u64,
        }
    } else {
        None
    };
    let tz_out = if tz != 0 {
        match user_bytes_mut(tz, 8) {
            Ok(out) => Some(out),
            Err(error) => return error as u64,
        }
    } else {
        None
    };
    if let Some(out) = tv_out {
        let millis = crate::time::uptime_millis();
        let seconds = (millis / 1000) as i64;
        let micros = ((millis % 1000) * 1000) as i64;
        out[0..8].copy_from_slice(&seconds.to_le_bytes());
        out[8..16].copy_from_slice(&micros.to_le_bytes());
    }
    if let Some(out) = tz_out {
        out.fill(0);
    }
    0
}

/// `pipe(pair)`: makes a pipe, and writes its two handles into `pair`.
///
/// The destination is checked first, so a call refused with `-EFAULT` has created
/// nothing (`specs/pipe.md` P4).
fn pipe(pair: u64) -> u64 {
    let Ok(destination) = user_bytes_mut(pair, 16) else {
        return EFAULT as u64;
    };
    match fs::pipe_pair(sched::handles()) {
        Ok((read, write)) => {
            destination[0..8].copy_from_slice(&read.to_le_bytes());
            destination[8..16].copy_from_slice(&write.to_le_bytes());
            0
        }
        Err(error) => error as u64,
    }
}

/// `file_seek(handle, offset, whence)`.
fn file_seek(handle: u64, offset: i64, whence: u32) -> u64 {
    match fs::seek(sched::handles(), handle, offset, whence) {
        Ok(offset) => offset,
        Err(error) => error as u64,
    }
}

/// `file_stat(handle, buf)`.
fn file_stat(handle: u64, buffer: u64) -> u64 {
    let Ok(out) = user_bytes_mut(buffer, fs::STAT_SIZE as u64) else {
        return EFAULT as u64;
    };
    match fs::stat(sched::handles(), handle) {
        Ok(record) => {
            out.copy_from_slice(&record);
            0
        }
        Err(error) => error as u64,
    }
}

/// `file_readdir(handle, buf, n)`.
fn file_readdir(handle: u64, buffer: u64, count: u64) -> u64 {
    if count > MAX_FILE_IO {
        return EINVAL as u64;
    }
    let Ok(dst) = user_bytes_mut(buffer, count) else {
        return EFAULT as u64;
    };
    match fs::readdir(sched::handles(), handle, dst) {
        Ok(bytes) => bytes,
        Err(error) => error as u64,
    }
}
