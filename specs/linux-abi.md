# Linux ABI Personality (`linux_abi`)

**Version:** 0.1 · **Status:** draft · **Applies to:** `ofs-kernel`,
`ofs-libc`, payload builds

## 1. Scope

Defines how a process with `personality = LINUX` executes: which syscalls are
supported, how they map to native operations, and what the kernel must present
so that unmodified glibc binaries behave correctly.

Baseline target: **Linux 6.x on x86_64**, glibc 2.28 and newer.

## 2. Personality rules

1. A process has exactly one personality for its lifetime. `execve` may switch
   personality only when the new image requires it (ELF interpreter path rules,
   see §5).
2. A `LINUX` process MUST NOT link against `libbionic` or `ofs-win32` objects.
   The loader rejects mixed imports with `ELIBBAD`.
3. `LINUX` processes see Linux semantics: `errno` numbers, `struct stat`
   layout, `AT_*` constants, `O_*` flags, `SIG*` numbers, `CLONE_*` bits.
   Deviations are bugs, not features.
4. The kernel exposes `uname` reporting `Linux` with a fixed, documented
   version string plus an `OFS` suffix in `version`, so software that parses
   `release` works while diagnostics remain honest.

## 3. Syscall coverage by phase

| Group | Calls | Phase |
|---|---|---|
| Startup | `execve`, `brk`, `arch_prctl`, `set_tid_address`, `set_robust_list`, `rseq` | P3 |
| Memory | `mmap`, `munmap`, `mprotect`, `madvise`, `mremap`, `msync`, `mlock`/`munlock` | P3 |
| Files | `openat`, `close`, `read`, `write`, `pread64`, `pwrite64`, `lseek`, `fstat`, `newfstatat`, `statx`, `getdents64`, `mkdirat`, `unlinkat`, `renameat2`, `linkat`, `symlinkat`, `readlinkat`, `fchmod`, `fchown`, `utimensat`, `fallocate`, `copy_file_range` | P3 |
| Process | `clone`, `clone3`, `fork`, `vfork`, `wait4`, `exit`, `exit_group`, `getpid`, `gettid`, `getppid`, `kill`, `tgkill`, `setpgid`, `setsid` | P3 |
| Signals | `rt_sigaction`, `rt_sigprocmask`, `rt_sigreturn`, `rt_sigsuspend`, `sigaltstack`, `signalfd4` | P3 |
| Sync | `futex`, `epoll_create1`, `epoll_ctl`, `epoll_wait`, `epoll_pwait`, `eventfd2`, `timerfd_create`, `timerfd_settime`, `inotify_init1`, `inotify_add_watch`, `pipe2` | P3 |
| Time | `clock_gettime` (vDSO), `clock_nanosleep`, `nanosleep`, `gettimeofday`, `time`, `timer_create`/`settime`/`delete` | P3 |
| Identity | `getuid`, `geteuid`, `getgid`, `getegid`, `setuid`, `setgid`, `getgroups`, `capget`, `capset` | P3 |
| Memory info | `sysinfo`, `getrlimit`, `setrlimit`, `prlimit64` | P3 |
| Sockets | `socket`, `bind`, `listen`, `accept4`, `connect`, `sendto`, `recvfrom`, `sendmsg`, `recvmsg`, `setsockopt`, `getsockopt`, `shutdown`, `getsockname`, `getpeername` | P3 |
| Devices | `ioctl`, `poll`, `ppoll`, `select`, `pselect6` | P3 |
| Random | `getrandom` | P3 |
| Namespaces | `unshare`, `setns`, `mount`, `umount2`, `pivot_root` | P4 |
| Advanced | `ptrace`, `seccomp`, `io_uring_setup`/`enter`/`register`, `memfd_create`, `pidfd_open`, `process_vm_readv`, `sched_setaffinity` | P5+ |

Anything not listed MUST return `ENOSYS`, and the call MUST be logged once per
process to help identify missing coverage in real applications.

### 3.1 What this slice implements, and how the two tables fit together

The table is in `kernel/src/linux.rs` and holds forty-two rows: startup (`uname`, `brk`,
`arch_prctl`, `set_tid_address`, `set_robust_list`), files (`openat`, `fstat`, `getdents64`,
`pread64`, `pwrite64`, `readv`, `writev`), descriptors (`dup`, `dup2`, `fcntl`), process
(`fork`, `clone`, `execve`, `exit`, `exit_group`, `wait4`, `getpid`, `gettid`, `getppid`),
signals (`rt_sigaction`, `rt_sigprocmask`, `rt_sigreturn`, `kill`, `tgkill`), clocks
(`clock_gettime`, `gettimeofday`, the latter with its own internal row `0x091b` — earlier it
was wrongly mapped onto `clock_get`'s argument shape), and the identity group (`getuid`,
`getgid`, `geteuid`, `getegid`, `sched_yield`). The Linux-only calls live in internal
numbers `0x0901..0x091c`; `0x0900` remains the public OFS `log_write`, and none of these
internal numbers are in the public OFS table (`specs/syscall-ofs.md`). A `LINUX` process's
number is translated and then dispatched through the same arms every other call uses, so
there is one implementation of each call and two tables of numbers (§4's "fd is a handle"
is the same idea: the concept is translated, the implementation is not duplicated).

The personality is decided by `exec` from the image path: anything under `/system/lib/linux/`
speaks Linux's numbers, everything else speaks this kernel's (`§2` rule 1, `§5`).

A number the table does not have is `-ENOSYS` and one line per process, which is the rule
above and also the reason the log says *which* call: a program that polls a call it cannot
have would bury the transcript, so the first one is the information.

Break, recorded: removing the translation branch makes Linux's `getpid` (39) answer
`-ENOSYS` exactly as an undefined number does in this kernel's own table, and the boot's probe
prints the same value twice —
`number 39 is 18446744073709551600 in this kernel's table and 18446744073709551600 when it is
Linux's getpid`. That pair of numbers is the whole value of the branch: with it, the second is
a pid; without it, a Linux program cannot call `getpid` at all.

### 3.2 The startup group

Four calls now, of the six §3 lists: `brk`, `arch_prctl`, `set_tid_address`, `set_robust_list`.
They are the ones `_start` makes before it calls `main`, which is why they came first.

- `brk` answers where the heap ends, rounds a request up to a page, grows through the space and
  shrinks through it, and answers the **old** break when it cannot serve the request — Linux's
  rule, and what makes a program's retry meaningful. The break starts at the end of the last
  region the image occupies, because a constant would put it inside the image's own data
  segment.
- `arch_prctl` implements `ARCH_SET_FS` (0x1002) and `ARCH_GET_FS` (0x1003) and nothing else:
  the first writes `IA32_FS_BASE` (0xC000_0100), which is where a long-mode thread pointer is
  read from, and every other code is `-EINVAL` rather than a guess.
- `set_tid_address` remembers the address a clearing futex writes to and answers with the
  caller's tid.
- `set_robust_list` remembers the list's head and refuses a length other than 24 — the length
  is what the kernel would walk at thread exit, and a length it does not understand is one it
  would walk wrongly.

Breaks, recorded: removing the robust-list length check makes `set_robust_list(…, 16)` answer
0 instead of `EINVAL`, and the boot's line changes from `and 11 for 16` to `and 0 for 16`.
`arch_prctl`'s unlisted codes and `brk`'s unchanged-break rule are asserted in the same probe.

What the boot cannot prove is what needs a space: the kernel's own context has **no regions**
(measured, and the helpers that measured it were deleted once the number was recorded), so
`brk`'s growth and the FS base's effect on a running thread belong to the user-mode tests.

### 3.3 The file group

Five calls, and the layout is the work: `openat`, `fstat`, `getdents64`, `pread64`, `pwrite64`.

- `fstat` answers with Linux's 144-byte `struct stat`, laid out at the offsets a program compiled
  against: `st_mode` at 24, `st_rdev` at 40, `st_size` at 48, `st_blksize` at 56, `st_blocks` at
  64. A field in the wrong place is not a wrong value, it is a wrong program, so the boot reads
  the numbers back through those offsets rather than through the builder's own idea of them.
- `openat` accepts `AT_FDCWD` and nothing else, because the namespace has one root; a real
  directory handle is `-EINVAL` rather than guessed at, since a relative path resolved against the
  wrong directory is a file nobody named. The flags are Linux's already — `O_ACCMODE`, `O_CREAT`,
  `O_TRUNC` are matched as themselves — and an unknown bit is `-EINVAL`, not a silent drop.
- `getdents64` lays the namespace's 32-byte record out as `linux_dirent64`: a 19-byte header, the
  name, padding to eight, type 4 for a directory and 8 for a file, and `0` at the end. Records are
  whole and never partial, which is what a program's walk depends on.
- `pread64`/`pwrite64` read and write at an offset without moving the handle: the position is
  saved, the call is made, the position is put back, so a program mixing `read` and `pread64` sees
  one offset and not two.

Break, recorded: the first version of the probe asked `openat`/`fstat` with buffers on the kernel
stack and got `-7` (`EFAULT`) and then `-3` (`EBADF`) — a kernel context has no user window, which
is the same lesson `uname` taught. The probe now proves what a kernel context can: the layout,
through Linux's offsets, and the pointer check, from the refusing side.

### 3.4 The process group, one call at a time

`getppid`, `clone`, `kill` and `tgkill` are in the table, which now holds forty-two rows.
`setpgid` and `setsid` are deliberately absent, because they need process groups; `kill` and
`tgkill` follow `specs/signals.md`.

- `getppid` answers the parent of the running process, or 0 for one the kernel created.
- `clone` accepts exactly the shape this kernel's `fork` can honour: `SIGCHLD` (17) or nothing at
  all, stack = 0. Everything else — a shared address space, a separate one, a thread, a namespace,
  a caller-supplied stack — is `-EINVAL`, which is §8 rule 3's demand that unknown flag bits be
  rejected rather than approximated. The child continues from the caller's own frame (its `%rip`
  is the instruction after `syscall`); an earlier version built the child frame from zeroes and
  would have returned it to address 0. `clone3` is absent entirely.
- `kill`, `tgkill`, `rt_sigaction`, `rt_sigprocmask`, `rt_sigreturn` are specified in
  `specs/signals.md`, with fault-to-signal delivery and fork/exec inheritance.

The boot's own table test had to move with it: number 56 was its "not implemented" example, and
it is `clone` now, so the example became `clone3` (435). A test that asserted a number stays
missing while the table grows would be a test that forbids the work it is testing.

### 3.5 Descriptors, identity, errors and clocks

- Descriptors: `dup`, `dup2`, `fcntl` (`F_GETFD`, `F_SETFD`, `F_DUPFD`, `F_DUPFD_CLOEXEC`).
  A duplicate copies the handle's offset and access; because the offset lives in the handle
  rather than a shared file description, two duplicates start at the same byte and then move
  independently — a named deviation from Linux. `F_DUPFD` below the caller's floor returns
  `-EINVAL` and leaves the slot closed; `exec` closes `FD_CLOEXEC` handles.
- Identity: `getuid`, `getgid`, `geteuid`, `getegid` answer 0 (one user owns the machine in
  this slice) and `sched_yield` answers 0.
- `mmap`: accepts `MAP_PRIVATE` (anonymous mappings are private), `MAP_ANONYMOUS`,
  `MAP_FIXED`, and `fd` 0 or -1 (glibc passes -1) with offset 0; `MAP_SHARED` and other flags
  are `-EINVAL`.
- Errors: a Linux-personality call's result is translated at the dispatch boundary by
  `linux::errno` — 20 native magnitudes map to Linux numbers (`close` EBADF 3→9,
  `EINVAL` 11→22, `EFAULT` 7→14, `ESRCH` 20→3, …). A value that is not a negative error in
  `-1..=-4095` is a success and untouched. An error with no row answers `EIO` (5) and logs
  `linux: native error N has no Linux row; answering EIO`; `rt_sigreturn`'s restored `rax` is
  never translated.
- `gettimeofday` uses the same monotonic clock as `clock_gettime` (seconds and microseconds),
  writes a zeroed 8-byte `timezone` when non-null, and validates both pointers before writing.
- A write to `/hello.txt` replaces only its window and never truncates the tail; the user-mode
  test caught the earlier `Vec::resize` shrinking the file on a one-byte `pwrite64`.
- `wait4` accepts `WNOHANG` (1); a Linux parent sees `value & 0x7f` for a signalled/faulted
  child and `(value & 0xff) << 8` for an exited one (77 → 0x4D00), while the OFS status shape
  is unchanged.

### 3.6 Verification

The kernel-context probe (`syscall.rs` `linux_boot_test`) checks 42 rows, the errno map
(including the unknown-error line), and refusal answers reached through the table. The
user-mode half is `user/linux.asm`, run as a Linux-personality process by
`sched::linux_abi_self_test`: it opens `/motd` and `/hello.txt`, checks `fstat` offsets,
`readv`/`writev`, `pread64`/`pwrite64`, `dup`/`dup2`/`fcntl`/close errors, `brk`, `mmap`,
signals and fault delivery, and forks children whose wait statuses and outcomes are asserted
by the harness (`specs/signals.md` §10).




## 4. Translation policy

| Linux concept | Native operation |
|---|---|
| fd | handle (rights derived from `O_*` flags) |
| `struct stat` | converted from `struct ofs_stat`; layout MUST match x86_64 Linux |
| `ioctl` | passed to the device driver with the raw Linux request number; drivers validate size/type |
| `epoll` | `wait_multi` with an epoll emulation object |
| `futex` | `futex_wait`/`futex_wake` with identical semantics for `FUTEX_WAIT`, `WAKE`, `REQUEUE`, `WAIT_BITSET`, `CMP_REQUEUE` |
| `clone` | `proc_fork` plus explicit namespace/flag mapping; unsupported flags fail with `EINVAL`, never silently ignored |
| `signalfd`, `timerfd`, `eventfd`, `inotify` | native objects with polling integration |
| `socket` | forwarded to `ofs-netd` over a shared ring |
| `/proc`, `/sys` | read-only generated views; see §6 |

## 5. Loading and `execve`

- ELF is loaded by the kernel for the initial image, then `ofs-ld.so` resolves
  shared libraries for dynamic executables.
- Interpreter selection: a `LINUX` process requires an interpreter path under
  `/system/lib/linux/` or an explicitly permitted compatibility prefix.
  Anything pointing at `/lib64/ld-linux-x86-64.so.2` is redirected to the OFS
  loader; the redirect is recorded in the audit log.
- `AT_SECURE` is set only when capabilities differ from the default set.
- `argv`, `envp` and `auxv` are passed exactly as Linux expects, including
  `AT_PHDR`, `AT_ENTRY`, `AT_BASE`, `AT_RANDOM`, `AT_SYSINFO_EHDR` (the vDSO).

## 6. vDSO, `/proc`, `/sys`

- vDSO exports `clock_gettime`, `gettimeofday`, `time`, `getcpu`. The image is
  built by the kernel build, ABI-stable across OFS minor versions.
- `/proc` minimum: `self/{cmdline,status,maps,fd,environ}`, `meminfo`,
  `cpuinfo`, `mounts`, `loadavg`, `stat`, `uptime`, `sys/kernel/osrelease`.
- `/sys` minimum: `class/drm`, `class/input`, `class/net`, `devices/system/cpu`,
  `kernel/mm/transparent_hugepage/enabled` (read-only).
- Values MUST be consistent with what the syscalls return; a `/proc` view that
  contradicts a syscall is treated as a bug.

## 7. ioctl surface

| Family | Requirement |
|---|---|
| `TCGETS`/`TCSETS` family | full for PTY and console |
| `EVIOCG*`/`EVIOCS*` | input event devices |
| `DRM_IOCTL_*` | per [`04-GRAPHICS.md`](../docs/04-GRAPHICS.md) §2 |
| `FS_IOC_GETFLAGS` | read-only first |
| `FIONREAD`, `FIONBIO` | required |
| Unknown request | `ENOTTY` |

## 8. Requirements

1. Every supported syscall MUST have a positive and a negative test.
2. No syscall may return a Linux error number that the mapping table does not
   define; unmapped native errors map to `EIO` and log a warning.
3. `clone` MUST reject unknown flag bits rather than approximating.
4. The kernel MUST maintain a machine-readable coverage report, regenerated by
   CI and published in `tests/linabi/coverage.md`.

## 9. Compliance tests

| ID | Test |
|---|---|
| `[linabi/2.2]` | mixed personality import rejected with `ELIBBAD` |
| `[linabi/3.x]` | per-group binary tests using real distro binaries |
| `[linabi/5.2]` | loader redirect audited |
| `[linabi/6.1]` | `/proc` view matches `sysinfo` output |
| `[linabi/8.4]` | coverage report regenerated and diffed in CI |
