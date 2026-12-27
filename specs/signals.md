# Signals for the Linux ABI

**Version:** 0.2 · **Status:** normative · **Applies to:** `ofs-kernel` (`signal`,
`sched`, `syscall`, `cpu::idt`), `ofs-libc`

**Implementation state:** implemented in `kernel/src/signal.rs`; the five rows are in the
Linux table (`kernel/src/linux.rs`) and the user-mode test is `user/linux.asm`, run by
`sched::linux_abi_self_test`.

## 1. Scope

The five signal calls a Linux program reaches for first: `rt_sigaction` (13),
`rt_sigprocmask` (14), `rt_sigreturn` (15), `kill` (62), `tgkill` (234). They take
Linux's numbers in the translation table and call one implementation
(`kernel/src/signal.rs`). Out of scope: `sigaltstack`, `rt_sigsuspend`, `signalfd4`,
real-time queuing, stop/continue, process groups.

## 2. Numbers and state

F1. There are 64 signals and one `u64` mask per owner; signal `n` is bit `n-1`.
    Numbers are x86_64 Linux's: `SIGHUP=1 … SIGSYS=31`, real-time from 32.
F2. The blocked mask is per context; dispositions are per process; pending is per context
    for a thread-directed signal (`tgkill`) and on the group leader for a process-directed
    one (`kill`, faults).

| N | Name | Default | Note |
|---|---|---|---|
| 4, 7, 8, 11 | SIGILL, SIGBUS, SIGFPE, SIGSEGV | terminate | fault vectors 6, 17, 0, 13/14 |
| 9 | SIGKILL | terminate | cannot be caught, blocked or ignored |
| 17, 18, 23, 28 | SIGCHLD, SIGCONT, SIGURG, SIGWINCH | ignore | |
| 19 | SIGSTOP | terminate in v1 | cannot be caught or blocked; no stopped state |

Every signal not listed terminates by default.

## 3. `rt_sigaction(signum, act, oldact, sigsetsize)`

F3. `sigsetsize` MUST be 8; anything else is `-EINVAL`.
F4. `signum` MUST be 1..=64; outside that is `-EINVAL`. `signum` 9 and 19 are
    `-EINVAL` — Linux's own answer.
F5. `act == 0` changes nothing and still writes `oldact` when asked. Otherwise `act`
    points at x86_64 Linux's 32-byte kernel `struct sigaction`: four `u64`s — handler,
    flags, restorer, mask; `oldact` is written back in the same 32-byte shape. A bad
    `act` or `oldact` pointer is `-EFAULT`, checked before anything changes.
F6. Known flags are `SA_RESTORER` (0x0400_0000) and `SA_SIGINFO` (0x0000_0004); every
    other bit is `-EINVAL`. When the handler is a function address (not 0 or 1), the
    action MUST carry `SA_RESTORER` and a restorer inside the caller's executable
    window `[CODE_BASE, DATA_BASE)`, else `-EINVAL`: x86_64 has no kernel trampoline,
    and a handler with nowhere to return to is a fault the kernel would have installed.
F7. The handler is 0 (`SIG_DFL`), 1 (`SIG_IGN`), or an address inside the executable
    window; anything else is `-EINVAL`.
F8. While the handler runs, the context's mask is the interrupted mask OR'd with the
    action's mask and with the signal's own bit, with bits 9 and 19 removed. Bits 9
    and 19 in the stored action mask are dropped (`oldact` returns them absent).

## 4. `rt_sigprocmask(how, set, oldset, sigsetsize)`

F9. `sigsetsize` MUST be 8; anything else is `-EINVAL`.
F10. `how` is 0 (`SIG_BLOCK`), 1 (`SIG_UNBLOCK`) or 2 (`SIG_SETMASK`); anything else is
     `-EINVAL`.
F11. `set == 0` queries: `oldset` is written, the mask is unchanged. `oldset == 0`
     discards the old value. Both may be 0.
F12. Bits 9 and 19 in `set` are silently dropped and the stored mask never holds them.
F13. `set` and `oldset` are validated like any user pointer: a bad one is `-EFAULT`,
     before anything is written.

## 5. The signal frame and `rt_sigreturn`

Delivery writes one frame on the user stack. `F` is the `%rsp` the handler is entered
with, `F % 16 == 8` (the SysV entry convention), placed below the interrupted
`%rsp - 128` so the red zone is never written: `F = ((rsp - 128 - 0xC0) & !0xF) - 8`.
The frame occupies `F .. F + 0xC0`:

| Offset | Size | Field |
|---|---|---|
| F+0x00 | 8 | restorer — the handler's return address |
| F+0x08 | 8 | signal number |
| F+0x10 | 8 | interrupted (old) mask |
| F+0x18 | 24 | siginfo: `si_signo` u32 +0, `si_errno` u32 +4 = 0, `si_code` u32 +8 = 0, padding +12, `si_addr` u64 +16 |
| F+0x30 | 8 | rflags |
| F+0x38 | 8 | interrupted rip |
| F+0x40 | 8 | interrupted rsp |
| F+0x48..0xB8 | 8 each | rax, rbx, rcx, rdx, rsi, rdi, rbp, r8, r9, r10, r11, r12, r13, r14, r15 |

F14. The handler is entered with rip = handler, rsp = F, `rdi` = signal number, and —
     with `SA_SIGINFO` — `rsi` = F+0x18 and `rdx` = F+0x10; otherwise `rsi` = `rdx` =
     0. Every other general register is zero. The interrupted state lives in the frame,
     not on the kernel side.
F15. The siginfo carries `si_signo`; `si_errno` and `si_code` are 0. For a
     fault-generated signal `si_addr` is the faulting address (CR2 on a page fault;
     other vectors also pass CR2, which is architecturally stale for them); for a
     program-sent signal it is 0. The rest of the frame's siginfo bytes are zero.
F16. `rt_sigreturn` takes no arguments and never returns normally. The frame is found
     by offset: the handler's `ret` pops the restorer from `F`, so at the syscall's
     entry the user `%rsp` is `F + 8` and the frame is at `user_rsp - 8`. A restorer
     MUST NOT move `%rsp` before its `syscall`.
F17. `rt_sigreturn` restores every field — registers, flags, mask, rip, rsp — exactly
     (mask with bits 9 and 19 removed). A frame that cannot be read from user memory,
     whose signal number is not 1..=64, or whose rip is outside
     `[CODE_BASE, WINDOW_END)` or rsp outside `[STACK_BASE, STACK_TOP]` ends the
     process through `exit_current(128 + 11, true)`: the kernel will not restore what
     is not there, including a call with no signal in flight.

## 6. `kill` and `tgkill`

F18. `kill(pid, sig)`: `pid > 0` marks the signal pending on that process's group; a
     pid that names no live process is `-ESRCH`. `pid == 0` and negative pids are
     `-EINVAL` — no process group exists yet.
F19. `sig` is 0..=64, else `-EINVAL`. `sig == 0` is a probe: 0 when the pid exists,
     `-ESRCH` when it does not, nothing sent.
F20. `tgkill(tgid, tid, sig)`: `tid` MUST name a live context whose process pid is
     `tgid`, else `-ESRCH`. `sig` follows F19; `sig == 0` is a probe with the same two
     answers; otherwise the signal is pending on that context.

Errors reach a Linux process translated (`kernel/src/linux.rs`): this kernel's
`ESRCH` magnitude 20 answers Linux's 3, `EINVAL` 11 answers 22, `EFAULT` 7 answers 14.

## 7. Delivery and default actions

F21. A signal is delivered at two points only: the return from a syscall and the way
     out of a ring-3 interrupt. The kernel considers `(context pending OR group
     pending) AND NOT mask`, lowest signal number first, and loops past ignored
     signals until one enters a handler or the process ends.
F22. A blocked signal stays pending — one bit per signal, so a second arrival
     coalesces — until `rt_sigprocmask` or `rt_sigreturn` clears the way.
F23. A caught signal enters the handler (§5); `SIG_IGN` (handler 1) is cleared and
     ignored; a default-ignore signal (table §2) is cleared and ignored; a
     default-terminate signal ends the process through `exit_current(128 + signum,
     true)`. Internally the outcome is `faulted = true, value = 128 + signum`; a Linux
     parent's wait word is `value & 0x7f` (the signal number), an exited child's is
     `(value & 0xff) << 8` (`kernel/src/syscall.rs` `proc_wait`).
F24. For a Linux-personality process a ring-3 fault raises its signal before anything
     ends: vector 0 → SIGFPE 8, 6 → SIGILL 4, 13/14 → SIGSEGV 11, 17 → SIGBUS 7. A
     caught handler runs with `si_addr` set and the faulting instruction is retried;
     uncaught, the process dies by that signal (wait status 11 for SIGSEGV). Other
     personalities keep the ordinary vector-fault path unchanged.

## 8. Inheritance

F25. `fork` copies the dispositions, the blocked mask and the personality; the child's
     pending sets are empty.
F26. `exec` resets every *caught* handler to default, keeps `SIG_IGN` dispositions,
     and keeps the blocked mask — Linux's rule. `exec` also closes handles marked
     `FD_CLOEXEC` (`kernel/src/fs.rs` `close_cloexec`).

## 9. Deliberate limitations

- No stopped state, so `SIGSTOP` terminates in v1 — a named deviation;
  `SIGCONT` is ignored by default. Stop/continue belongs with process groups.
- Real-time signals (32..=64) have bit semantics only: no queuing, no ordering, one
  pending bit. `SA_ONSTACK`, `SA_RESTART`, `SA_NODEFER` and `SA_RESETHAND` are
  refused (F6) until their machinery exists.
- No permission checks on `kill`/`tgkill`: one user owns every process, and the
  identity group (`specs/linux-abi.md` §3) replaces this rule.
- A frame that cannot be written to the user stack ends the process as a SIGSEGV
  death; there is no alternative stack.
- `si_code` is always 0 (`SI_USER`), including for fault signals.
- User-mode verification does not yet cover the interrupt-exit delivery point, the
  `exec` reset of caught handlers, or separate masks across threads of one process;
  those rules are implemented but await their own user-mode checks.

## 10. Verification

A kernel-context probe (`syscall.rs` `linux_boot_test`, reached through the Linux
table) proves the refusals with Linux's translated errors: a bad close/dup/dup2
answers 9, unknown `fcntl` 22, `readv` with no vectors 22, a kernel iovec list 14,
`kill` of pid 0/±1 or signal 65 22, a dead pid or wrong tgid/tid 3, `rt_sigaction`
on 0/9/19/65, size 4, handler 2, missing/outside restorer, unknown flag or kernel
pointer 22/14, `rt_sigprocmask` how 3 or size 4 22 and kernel pointer 14.

`user/linux.asm` runs as a Linux-personality process through
`sched::linux_abi_self_test` and exits 0 only if every check passes; its six
children have deterministic outcomes, asserted by the kernel harness:

| Outcome | The test asserts |
|---|---|
| parent exits 0; children: SIGTERM 143 faulted, caught-SIGSEGV child 77, uncaught SIGSEGV 139 faulted, inheritance child 0, bad-restorer child 139 faulted, SIGKILL child 137 faulted | every phase below ran and ended as specified |
| frames F14–F17 | `SA_SIGINFO` handler sees rdi=10, rsi/rdx pointing into the frame, siginfo signo=10/errno=0/code=0/addr=0, old mask 0, in-handler mask has the signal bit, and callee-saved registers + pushed stack word survive the return through the restorer |
| F6–F8, F9–F13 | action round-trip; `SIG_BLOCK` then two raises coalesce and deliver once on unblock; `SIG_SETMASK` drops bits 9 and 19; non-`SA_SIGINFO` handler gets rsi=rdx=0; its action mask blocks SIGUSR1 raised inside the handler until `rt_sigreturn`; old mask restored |
| F23 | `SIG_IGN` clears without running; default-ignore SIGCHLD survives |
| F18–F20 | kill/tgkill probes, ESRCH for dead pid / wrong tid or tgid, EINVAL for pid 0/-1 or signal 65; positive tgkill delivers |
| F23, F24, F25 | wait status 15 for a killed child; wait status 11 and child outcome 139 for uncaught SIGSEGV; caught SIGSEGV handler sees signal 11 and `si_addr` = 0x12345000 and exits 77 (wait status 0x4D00); fork copies handler/mask but not pending; bad restorer dies 11; blocked SIGKILL still dies 9 |
| F17 negative | a restorer that adds 8 to `%rsp` before `rt_sigreturn` makes the kernel refuse the frame and end the child as signal 11 |

Not yet break-verified in this slice; the break records above §3 of
`specs/linux-abi.md` cover the earlier groups.
