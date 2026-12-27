//! Signals for the Linux ABI (`specs/signals.md`).
//!
//! Five calls and one delivery path. A signal is a bit in a `u64` mask — per context for the
//! blocked set and a thread-directed send, per process for a process-directed send — and its
//! disposition is one [`crate::sched::SigAction`] in the process's table.
//!
//! Delivery is where the ABI lives. x86_64 Linux has no kernel trampoline: the kernel pushes a
//! frame on the user stack holding the interrupted registers, puts the handler's address in
//! `%rip`, gives the handler the signal number in `%rdi`, and the handler returns through a
//! restorer the program supplied with `SA_RESTORER`; that restorer calls `rt_sigreturn`, which
//! finds the frame by offset from the stack pointer the restorer was entered with.
//!
//! Sources: `specs/linux-abi.md` §2–§3, `specs/signals.md`.

use crate::cpu::idt::InterruptFrame;
use crate::sched::{self, SigAction};
use crate::syscall::{user_bytes, user_bytes_mut, SyscallArgs};
use crate::user;

// --- Numbers and constants -------------------------------------------------

/// Linux's numbers on x86_64: bit `signum - 1` in every mask.
const SIGKILL: u64 = 9;
const SIGSTOP: u64 = 19;

/// The two signals no mask may hold: Linux never blocks them and never lets a program catch
/// them, so `rt_sigprocmask` drops their bits and `rt_sigaction` refuses them.
const UNBLOCKABLE: u64 = (1 << (SIGKILL - 1)) | (1 << (SIGSTOP - 1));

/// `SA_SIGINFO`: the handler receives the siginfo and the saved-mask pointers.
const SA_SIGINFO: u64 = 0x0000_0004;
/// `SA_RESTORER`: the restorer in the action is where `ret` from the handler goes. Mandatory on
/// x86_64: there is no kernel trampoline to fall back on.
const SA_RESTORER: u64 = 0x0400_0000;
const KNOWN_FLAGS: u64 = SA_SIGINFO | SA_RESTORER;

/// The size of the signal frame, from `F` to the last saved register.
const FRAME_SIZE: u64 = 0xC0;

const F_RESTORER: usize = 0x00;
const F_SIGNUM: usize = 0x08;
const F_MASK: usize = 0x10;
const F_SIGINFO: usize = 0x18;
const F_RFLAGS: usize = 0x30;
const F_RIP: usize = 0x38;
const F_RSP: usize = 0x40;
const F_RAX: usize = 0x48;
const F_RBX: usize = 0x50;
const F_RCX: usize = 0x58;
const F_RDX: usize = 0x60;
const F_RSI: usize = 0x68;
const F_RDI: usize = 0x70;
const F_RBP: usize = 0x78;
const F_R8: usize = 0x80;
const F_R9: usize = 0x88;
const F_R10: usize = 0x90;
const F_R11: usize = 0x98;
const F_R12: usize = 0xa0;
const F_R13: usize = 0xa8;
const F_R14: usize = 0xb0;
const F_R15: usize = 0xb8;

// This kernel's error numbers, which the dispatch translates to Linux's at the boundary
// (`specs/linux-abi.md` §2 rule 3, `kernel/src/linux.rs`).
const EFAULT: i64 = -7;
const EINVAL: i64 = -11;
const ESRCH: i64 = -20;

/// The signals whose default action is to ignore the signal rather than end the process.
fn default_ignore(signum: u64) -> bool {
    matches!(signum, 17 | 18 | 23 | 28) // SIGCHLD, SIGCONT, SIGURG, SIGWINCH
}

/// The signal a ring-3 exception raises (`specs/signals.md` F24).
fn signal_for_vector(vector: u64) -> Option<u64> {
    match vector {
        0 => Some(8),  // #DE  -> SIGFPE
        6 => Some(4),  // #UD  -> SIGILL
        13 | 14 => Some(11), // #GP, #PF -> SIGSEGV
        17 => Some(7), // #AC  -> SIGBUS
        _ => None,
    }
}

// --- The saved context -----------------------------------------------------

/// The registers a signal interrupts, in the shape both entry paths can provide.
#[derive(Clone, Copy)]
struct SavedContext {
    rax: u64,
    rbx: u64,
    rcx: u64,
    rdx: u64,
    rsi: u64,
    rdi: u64,
    rbp: u64,
    r8: u64,
    r9: u64,
    r10: u64,
    r11: u64,
    r12: u64,
    r13: u64,
    r14: u64,
    r15: u64,
    rip: u64,
    rflags: u64,
    rsp: u64,
}

impl SavedContext {
    /// The context a syscall returns to: the caller's registers, with `%rax` holding the
    /// syscall's answer. The `syscall` instruction itself overwrote `%rcx` with the return
    /// address and `%r11` with the caller's flags, so those two are the frame's `user_rip` and
    /// `user_rflags`.
    fn from_syscall(args: &SyscallArgs, result: u64) -> Self {
        Self {
            rax: result,
            rbx: args.rbx,
            rcx: args.user_rip,
            rdx: args.a3,
            rsi: args.a2,
            rdi: args.a1,
            rbp: args.rbp,
            r8: args.a5,
            r9: args.a6,
            r10: args.a4,
            r11: args.user_rflags,
            r12: args.r12,
            r13: args.r13,
            r14: args.r14,
            r15: args.r15,
            rip: args.user_rip,
            rflags: args.user_rflags,
            rsp: args.user_rsp,
        }
    }

    /// Writes the context back into the syscall frame the stub restores from.
    ///
    /// SAFETY: `frame` points at the kernel-stack syscall frame for the duration of the call.
    unsafe fn write_syscall(&self, frame: *mut SyscallArgs) {
        (*frame).a1 = self.rdi;
        (*frame).a2 = self.rsi;
        (*frame).a3 = self.rdx;
        (*frame).a4 = self.r10;
        (*frame).a5 = self.r8;
        (*frame).a6 = self.r9;
        (*frame).rbx = self.rbx;
        (*frame).rbp = self.rbp;
        (*frame).r12 = self.r12;
        (*frame).r13 = self.r13;
        (*frame).r14 = self.r14;
        (*frame).r15 = self.r15;
        (*frame).user_rip = self.rip;
        (*frame).user_rflags = self.rflags;
        (*frame).user_rsp = self.rsp;
    }

    fn from_interrupt(frame: &InterruptFrame) -> Self {
        Self {
            rax: frame.rax,
            rbx: frame.rbx,
            rcx: frame.rcx,
            rdx: frame.rdx,
            rsi: frame.rsi,
            rdi: frame.rdi,
            rbp: frame.rbp,
            r8: frame.r8,
            r9: frame.r9,
            r10: frame.r10,
            r11: frame.r11,
            r12: frame.r12,
            r13: frame.r13,
            r14: frame.r14,
            r15: frame.r15,
            rip: frame.rip,
            rflags: frame.rflags,
            rsp: frame.rsp,
        }
    }

    /// Writes the context back into the interrupt frame `iretq` will restore from.
    ///
    /// SAFETY: `frame` points at the frame the exception stub built for this entry.
    unsafe fn write_interrupt(&self, frame: *mut InterruptFrame) {
        (*frame).rax = self.rax;
        (*frame).rbx = self.rbx;
        (*frame).rcx = self.rcx;
        (*frame).rdx = self.rdx;
        (*frame).rsi = self.rsi;
        (*frame).rdi = self.rdi;
        (*frame).rbp = self.rbp;
        (*frame).r8 = self.r8;
        (*frame).r9 = self.r9;
        (*frame).r10 = self.r10;
        (*frame).r11 = self.r11;
        (*frame).r12 = self.r12;
        (*frame).r13 = self.r13;
        (*frame).r14 = self.r14;
        (*frame).r15 = self.r15;
        (*frame).rip = self.rip;
        (*frame).rflags = self.rflags;
        (*frame).rsp = self.rsp;
    }
}

fn read_u64(bytes: &[u8], offset: usize) -> u64 {
    let mut word = [0u8; 8];
    word.copy_from_slice(&bytes[offset..offset + 8]);
    u64::from_le_bytes(word)
}

fn write_u64(bytes: &mut [u8], offset: usize, value: u64) {
    bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

// --- Delivery --------------------------------------------------------------

/// Builds the frame on the user stack and points `ctx` at the handler.
///
/// `address` is the faulting address for a signal raised by an exception, and zero for one
/// sent by a program (`specs/signals.md` F15). Failure to write the frame is not an error a
/// program hears: it is the process dying of the fault the handler could not stand on.
fn enter_handler(ctx: &mut SavedContext, signum: u64, action: SigAction, address: u64) -> bool {
    let Some(below) = ctx.rsp.checked_sub(128) else {
        return false;
    };
    let Some(base) = below.checked_sub(FRAME_SIZE) else {
        return false;
    };
    // SysV's entry convention for a function the kernel "called": `%rsp % 16 == 8`, so the
    // handler's own stack is aligned the way compilers expect after a `call`.
    let f = (base & !0xF).wrapping_sub(8);
    let Ok(destination) = user_bytes_mut(f, FRAME_SIZE) else {
        return false;
    };
    let old_mask = sched::current_sig_mask();
    let new_mask = (old_mask | action.mask | (1u64 << (signum - 1))) & !UNBLOCKABLE;

    let mut frame = [0u8; FRAME_SIZE as usize];
    write_u64(&mut frame, F_RESTORER, action.restorer);
    write_u64(&mut frame, F_SIGNUM, signum);
    write_u64(&mut frame, F_MASK, old_mask);
    // siginfo: si_signo, si_errno 0, si_code 0 (SI_USER), padding, si_addr.
    let signo = signum as u32;
    frame[F_SIGINFO..F_SIGINFO + 4].copy_from_slice(&signo.to_le_bytes());
    write_u64(&mut frame, F_SIGINFO + 16, address);
    write_u64(&mut frame, F_RFLAGS, ctx.rflags);
    write_u64(&mut frame, F_RIP, ctx.rip);
    write_u64(&mut frame, F_RSP, ctx.rsp);
    write_u64(&mut frame, F_RAX, ctx.rax);
    write_u64(&mut frame, F_RBX, ctx.rbx);
    write_u64(&mut frame, F_RCX, ctx.rcx);
    write_u64(&mut frame, F_RDX, ctx.rdx);
    write_u64(&mut frame, F_RSI, ctx.rsi);
    write_u64(&mut frame, F_RDI, ctx.rdi);
    write_u64(&mut frame, F_RBP, ctx.rbp);
    write_u64(&mut frame, F_R8, ctx.r8);
    write_u64(&mut frame, F_R9, ctx.r9);
    write_u64(&mut frame, F_R10, ctx.r10);
    write_u64(&mut frame, F_R11, ctx.r11);
    write_u64(&mut frame, F_R12, ctx.r12);
    write_u64(&mut frame, F_R13, ctx.r13);
    write_u64(&mut frame, F_R14, ctx.r14);
    write_u64(&mut frame, F_R15, ctx.r15);
    destination.copy_from_slice(&frame);

    sched::set_current_sig_mask(new_mask);
    ctx.rip = action.handler;
    ctx.rsp = f;
    ctx.rdi = signum;
    if action.flags & SA_SIGINFO != 0 {
        ctx.rsi = f + F_SIGINFO as u64;
        ctx.rdx = f + F_MASK as u64;
    } else {
        ctx.rsi = 0;
        ctx.rdx = 0;
    }
    // Every other general register is zero on the handler's entry: the interrupted values live
    // in the frame, not in the registers the handler starts with (`specs/signals.md` F14).
    ctx.rax = 0;
    ctx.rbx = 0;
    ctx.rcx = 0;
    ctx.rbp = 0;
    ctx.r8 = 0;
    ctx.r9 = 0;
    ctx.r10 = 0;
    ctx.r11 = 0;
    ctx.r12 = 0;
    ctx.r13 = 0;
    ctx.r14 = 0;
    ctx.r15 = 0;
    true
}

/// Takes the lowest deliverable pending signal and either enters its handler (returns true),
/// ignores it and keeps looking, or ends the process (never returns).
fn deliver(ctx: &mut SavedContext, address: u64) -> bool {
    loop {
        let deliverable = sched::current_pending_signals() & !sched::current_sig_mask();
        if deliverable == 0 {
            return false;
        }
        let signum = deliverable.trailing_zeros() as u64 + 1;
        sched::clear_current_pending(signum);
        let action = sched::sig_action(signum);
        if action.handler == 0 {
            if default_ignore(signum) {
                continue;
            }
            // The wait word a parent sees is the faulted shape with the +128 offset: signal 6
            // and vector 6 must never be confused (`specs/signals.md` F23).
            sched::exit_current(128 + signum, true);
        }
        if action.handler == 1 {
            continue;
        }
        if enter_handler(ctx, signum, action, address) {
            return true;
        }
        // Nowhere to put the frame: the handler cannot be entered, so the process dies as a
        // fault, the same answer the kernel gives for a frame it cannot restore.
        sched::exit_current(128 + 11, true);
    }
}

/// Delivery at the return from a syscall, the first of the two points signals are taken
/// (`specs/signals.md` F21). Returns the value `%rax` should carry.
pub fn deliver_on_syscall_return(frame: *mut SyscallArgs, result: u64) -> u64 {
    if sched::current_pending_signals() == 0 {
        return result;
    }
    // SAFETY: the frame lives on the kernel stack for the duration of the syscall.
    let mut ctx = SavedContext::from_syscall(unsafe { &*frame }, result);
    if deliver(&mut ctx, 0) {
        // SAFETY: as above.
        unsafe { ctx.write_syscall(frame) };
        ctx.rax
    } else {
        result
    }
}

/// Delivery on the way out of an interrupt taken from ring 3.
///
/// SAFETY: `frame` points at the live interrupt frame; the caller returns to it afterwards.
pub unsafe fn deliver_on_interrupt(frame: *mut InterruptFrame) {
    if sched::current_pending_signals() == 0 {
        return;
    }
    let mut ctx = SavedContext::from_interrupt(&*frame);
    if deliver(&mut ctx, 0) {
        ctx.write_interrupt(frame);
    }
}

/// A ring-3 exception turned into its signal: `true` when a caught handler was entered and the
/// frame now runs it, `false` when the process must die the ordinary fault path
/// (`specs/signals.md` F24).
///
/// SAFETY: `frame` points at the live interrupt frame on this CPU's kernel stack.
pub unsafe fn deliver_fault_signal(frame: *mut InterruptFrame, address: u64) -> bool {
    if sched::current_personality() != 1 {
        return false;
    }
    let Some(signum) = signal_for_vector((*frame).vector) else {
        return false;
    };
    sched::raise_current_group(signum);
    let mut ctx = SavedContext::from_interrupt(&*frame);
    if deliver(&mut ctx, address) {
        ctx.write_interrupt(frame);
        true
    } else {
        false
    }
}

// --- The five calls --------------------------------------------------------

/// `rt_sigaction(signum, act, oldact, sigsetsize)` (`specs/signals.md` §3).
///
/// The action is x86_64 Linux's kernel `struct sigaction`: 32 bytes — handler, flags, restorer,
/// mask. There is no separate restorer argument; on this architecture the restorer is the
/// third word of the structure and `SA_RESTORER` is how the kernel knows it is there.
pub fn rt_sigaction(signum: u64, act: u64, oldact: u64, sigsetsize: u64) -> u64 {
    if sigsetsize != 8 || signum == 0 || signum > 64 {
        return EINVAL as u64;
    }
    if signum == SIGKILL || signum == SIGSTOP {
        return EINVAL as u64;
    }

    let old = sched::sig_action(signum);
    // The old action's destination is proved writable before anything changes, so a bad
    // pointer is a refusal and not a half-done call.
    let old_destination = if oldact != 0 {
        match user_bytes_mut(oldact, 32) {
            Ok(destination) => Some(destination),
            Err(_) => return EFAULT as u64,
        }
    } else {
        None
    };

    if act != 0 {
        let bytes = match user_bytes(act, 32) {
            Ok(bytes) => bytes,
            Err(_) => return EFAULT as u64,
        };
        let handler = read_u64(bytes, 0);
        let flags = read_u64(bytes, 8);
        let restorer = read_u64(bytes, 16);
        let mask = read_u64(bytes, 24);
        if flags & !KNOWN_FLAGS != 0 {
            return EINVAL as u64;
        }
        // The handler is SIG_DFL, SIG_IGN, or an address in the executable window. The window
        // is [CODE_BASE, DATA_BASE): the image's code and read-only data, never the writable
        // segment and never an address the program has not mapped.
        if handler != 0 && handler != 1 {
            if handler < user::CODE_BASE || handler >= user::DATA_BASE {
                return EINVAL as u64;
            }
            if flags & SA_RESTORER == 0
                || restorer < user::CODE_BASE
                || restorer >= user::DATA_BASE
            {
                return EINVAL as u64;
            }
        }
        let action = SigAction { handler, flags, restorer, mask: mask & !UNBLOCKABLE };
        if let Some(destination) = old_destination {
            write_action(destination, old);
        }
        sched::set_sig_action(signum, action);
        return 0;
    }
    if let Some(destination) = old_destination {
        write_action(destination, old);
    }
    0
}

fn write_action(destination: &mut [u8], action: SigAction) {
    write_u64(destination, 0, action.handler);
    write_u64(destination, 8, action.flags);
    write_u64(destination, 16, action.restorer);
    write_u64(destination, 24, action.mask);
}

/// `rt_sigprocmask(how, set, oldset, sigsetsize)` (`specs/signals.md` §4).
pub fn rt_sigprocmask(how: u64, set: u64, oldset: u64, sigsetsize: u64) -> u64 {
    const SIG_BLOCK: u64 = 0;
    const SIG_UNBLOCK: u64 = 1;
    const SIG_SETMASK: u64 = 2;
    if sigsetsize != 8 || how > SIG_SETMASK {
        return EINVAL as u64;
    }
    let old_destination = if oldset != 0 {
        match user_bytes_mut(oldset, 8) {
            Ok(destination) => Some(destination),
            Err(_) => return EFAULT as u64,
        }
    } else {
        None
    };
    let requested = if set != 0 {
        let bytes = match user_bytes(set, 8) {
            Ok(bytes) => bytes,
            Err(_) => return EFAULT as u64,
        };
        Some(read_u64(bytes, 0) & !UNBLOCKABLE)
    } else {
        None
    };
    let old = sched::current_sig_mask();
    if let Some(destination) = old_destination {
        write_u64(destination, 0, old);
    }
    if let Some(bits) = requested {
        let new = match how {
            SIG_BLOCK => old | bits,
            SIG_UNBLOCK => old & !bits,
            _ => bits,
        } & !UNBLOCKABLE;
        sched::set_current_sig_mask(new);
    }
    0
}

/// `rt_sigreturn()` (`specs/signals.md` §5).
///
/// The restorer was entered with `%rsp = F + 8` because the handler's `ret` popped the restorer
/// address from `F`; the frame is at `user_rsp - 8`. Every field is written back into the syscall
/// frame, so the stub restores exactly the interrupted registers, flags, rip and rsp.
pub fn rt_sigreturn(frame: *mut SyscallArgs) -> u64 {
    // SAFETY: the frame is the live syscall frame.
    let user_rsp = unsafe { (*frame).user_rsp };
    let Some(f) = user_rsp.checked_sub(8) else {
        sched::exit_current(128 + 11, true);
    };
    let Ok(bytes) = user_bytes(f, FRAME_SIZE) else {
        sched::exit_current(128 + 11, true);
    };
    let signum = read_u64(bytes, F_SIGNUM);
    let rip = read_u64(bytes, F_RIP);
    let rsp = read_u64(bytes, F_RSP);
    if !(1..=64).contains(&signum)
        || rip < user::CODE_BASE
        || rip >= user::WINDOW_END
        || rsp < user::STACK_BASE
        || rsp > user::STACK_TOP
    {
        // A frame that cannot be a frame: the kernel will not restore what is not there, and a
        // `rt_sigreturn` with no signal in flight is the same invalid frame
        // (`specs/signals.md` F17).
        sched::exit_current(128 + 11, true);
    }
    let context = SavedContext {
        rax: read_u64(bytes, F_RAX),
        rbx: read_u64(bytes, F_RBX),
        rcx: read_u64(bytes, F_RCX),
        rdx: read_u64(bytes, F_RDX),
        rsi: read_u64(bytes, F_RSI),
        rdi: read_u64(bytes, F_RDI),
        rbp: read_u64(bytes, F_RBP),
        r8: read_u64(bytes, F_R8),
        r9: read_u64(bytes, F_R9),
        r10: read_u64(bytes, F_R10),
        r11: read_u64(bytes, F_R11),
        r12: read_u64(bytes, F_R12),
        r13: read_u64(bytes, F_R13),
        r14: read_u64(bytes, F_R14),
        r15: read_u64(bytes, F_R15),
        rip,
        rflags: read_u64(bytes, F_RFLAGS),
        rsp,
    };
    sched::set_current_sig_mask(read_u64(bytes, F_MASK) & !UNBLOCKABLE);
    // SAFETY: as above.
    unsafe { context.write_syscall(frame) };
    context.rax
}

/// `kill(pid, sig)` (`specs/signals.md` §6).
pub fn kill(pid: u64, sig: u64) -> u64 {
    if sig > 64 || pid == 0 || (pid as i64) < 0 {
        return EINVAL as u64;
    }
    if sig == 0 {
        return if sched::pid_exists(pid) { 0 } else { ESRCH as u64 };
    }
    match sched::raise_pid(pid, sig) {
        Ok(()) => 0,
        Err(error) => error as u64,
    }
}

/// `tgkill(tgid, tid, sig)` (`specs/signals.md` §6).
pub fn tgkill(tgid: u64, tid: u64, sig: u64) -> u64 {
    if sig > 64 {
        return EINVAL as u64;
    }
    if !sched::tid_owned_by(tgid, tid) {
        return ESRCH as u64;
    }
    if sig == 0 {
        return 0;
    }
    match sched::raise_tid(tgid, tid, sig) {
        Ok(()) => 0,
        Err(error) => error as u64,
    }
}
