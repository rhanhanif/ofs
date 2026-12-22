# Native Syscall ABI (`ofs_abi`)

**Version:** 0.1 · **Status:** draft · **Applies to:** `ofs-kernel`,
`ofs-libc`, `ofsrt`

## 1. Scope

Defines the native syscall interface used by OFS-native processes
(`personality = OFS`). Linux, Win32 and Bionic personalities have their own
entry tables that translate into the operations defined here.

## 2. Calling convention

| Item | Rule |
|---|---|
| Instruction | `syscall` (entry), `sysret` (return) |
| Number | `%rax` |
| Arguments | `%rdi`, `%rsi`, `%rdx`, `%r10`, `%r8`, `%r9` (max 6) |
| Return | `%rax` |
| Errors | `%rax` = negative `errno` in `[-1, -4095]`; `%rax >= 0` is success |
| Clobbered | `%rcx`, `%r11` |
| Stack | user stack preserved; kernel never uses the user stack |
| Preservation | all other registers preserved across the call |

Reserved for future extension: a seventh argument may be passed in `%r12` only
for syscalls whose table entry is flagged `arity7`. Such syscalls are avoided
unless necessary.

## 3. Numbering scheme

```
0x0000 – 0x00FF   core process and memory
0x0100 – 0x01FF   filesystem and VFS
0x0200 – 0x02FF   IPC, ports, shared memory
0x0300 – 0x03FF   synchronisation and time
0x0400 – 0x04FF   capabilities and security
0x0500 – 0x05FF   resource domains
0x0600 – 0x06FF   devices and DMA
0x0700 – 0x07FF   networking
0x0800 – 0x08FF   graphics (KMS/DRM helpers)
0x0900 – 0x09FF   debugging and tracing
0x0A00 – 0x0FFF   reserved
0x1000 – 0x1FFF   personality-specific private calls (never portable)
```

Numbers are assigned once and never reused. A removed call keeps its number and
returns `ENOSYS`.

## 4. Core table (v0.1)

| # | Name | Args | Returns |
|---|---|---|---|
| `0x0001` | `proc_exit` | `int status` | never returns |
| `0x0002` | `proc_fork` | – | pid |
| `0x0003` | `proc_exec` | `const char *path, char **argv, char **envp` | never returns on success |
| `0x0004` | `proc_wait` | `pid, int *status, u32 flags` | pid |
| `0x0005` | `proc_getpid` | – | pid |
| `0x0006` | `proc_spawn` | `const struct spawn_req *` | pid + handle |
| `0x0007` | `proc_list` | `void *buf, size_t n` | bytes written |
| `0x0010` | `mem_map` | `void *hint, size_t len, u32 prot, u32 flags, handle fd, u64 off` | addr |
| `0x0011` | `mem_unmap` | `void *addr, size_t len` | 0 |
| `0x0012` | `mem_protect` | `void *addr, size_t len, u32 prot` | 0 |
| `0x0013` | `mem_advise` | `void *addr, size_t len, u32 advice` | 0 |
| `0x0014` | `mem_remap` | `void *old, size_t oldlen, size_t newlen, u32 flags` | addr |
| `0x0020` | `thread_create` | `const struct thread_req *` | tid |
| `0x0021` | `thread_exit` | `int code` | never returns |
| `0x0022` | `thread_yield` | – | 0 |
| `0x0023` | `thread_setaffinity` | `tid, u64 mask` | 0 |
| `0x0100` | `file_open` | `const char *path, u32 flags, u32 mode` | handle |
| `0x0101` | `file_close` | `handle` | 0 |
| `0x0102` | `file_read` | `handle, void *buf, size_t n` | bytes |
| `0x0103` | `file_write` | `handle, const void *buf, size_t n` | bytes |
| `0x0104` | `file_seek` | `handle, i64 off, u32 whence` | offset |
| `0x0105` | `file_stat` | `handle, struct ofs_stat *` | 0 |
| `0x0106` | `file_statat` | `handle dirfd, const char *path, u32 flags, struct ofs_stat *` | 0 |
| `0x0107` | `file_readdir` | `handle, void *buf, size_t n` | bytes |
| `0x0108` | `file_mkdir` | `handle dirfd, const char *path, u32 mode` | 0 |
| `0x0109` | `file_unlink` | `handle dirfd, const char *path, u32 flags` | 0 |
| `0x010A` | `file_rename` | `handle a, const char *pa, handle b, const char *pb, u32 flags` | 0 |
| `0x010B` | `file_ioctl` | `handle, u64 request, void *arg` | value |
| `0x010C` | `file_sync` | `handle, u32 flags` | 0 |
| `0x0110` | `mount` | `const struct mount_req *` | 0 |
| `0x0111` | `umount` | `const char *path, u32 flags` | 0 |
| `0x0120` | `snap_create` | `handle subvol, const char *name, u32 flags` | snap id |
| `0x0121` | `snap_activate` | `snap id, u32 flags` | 0 |
| `0x0122` | `snap_list` | `void *buf, size_t n` | bytes |
| `0x0200` | `port_create` | `u32 flags` | handle |
| `0x0201` | `port_send` | `handle, const void *msg, size_t len, handle *handles, u32 nh` | 0 |
| `0x0202` | `port_recv` | `handle, void *msg, size_t len, handle *handles, u32 *nh` | bytes |
| `0x0203` | `port_wait` | `handle, u64 timeout_ns` | 0 |
| `0x0204` | `pipe` | `handle pair[2]` | 0 |
| `0x0210` | `shm_create` | `size_t len, u32 flags` | handle |
| `0x0211` | `shm_map` | `handle, u32 prot` | addr |
| `0x0300` | `wait_multi` | `const struct wait_req *reqs, u32 n, u64 timeout_ns` | index |
| `0x0301` | `futex_wait` | `u32 *addr, u32 expected, u64 timeout_ns` | 0 |
| `0x0302` | `futex_wake` | `u32 *addr, u32 count` | woken |
| `0x0303` | `clock_get` | `u32 clock_id, struct ofs_timespec *` | 0 |
| `0x0304` | `timer_create` | `const struct timer_req *` | handle |
| `0x0400` | `cap_check` | `const char *name, u32 flags` | 0 |
| `0x0401` | `cap_request` | `const char *name, u32 flags` | 0 |
| `0x0402` | `cap_drop` | `const char *name` | 0 |
| `0x0403` | `cap_delegate` | `handle proc, const char *name, u32 flags` | 0 |
| `0x0500` | `domain_create` | `const struct domain_req *` | handle |
| `0x0501` | `domain_attach` | `handle domain, pid` | 0 |
| `0x0502` | `domain_set_limits` | `handle, const struct limits *` | 0 |
| `0x0600` | `dev_open` | `const char *path, u32 flags` | handle |
| `0x0601` | `dev_mmap` | `handle, size_t len, u64 off` | addr |
| `0x0610` | `tty_read` | `void *buf, size_t n` | bytes |
| `0x0611` | `tty_write` | `const void *buf, size_t n` | bytes |
| `0x0700` | `net_socket` | `u32 domain, u32 type, u32 proto` | handle |
| `0x0701` | `net_bind` | `handle, const void *addr, u32 len` | 0 |
| `0x0702` | `net_connect` | `handle, const void *addr, u32 len` | 0 |
| `0x0703` | `net_send` | `handle, const void *buf, size_t n, u32 flags` | bytes |
| `0x0704` | `net_recv` | `handle, void *buf, size_t n, u32 flags` | bytes |
| `0x0800` | `drm_ioctl` | `handle, u64 request, void *arg` | value |
| `0x0900` | `log_write` | `u32 level, const char *msg, size_t len` | 0 |

## 5. Handles

- Handles are opaque 32-bit values, per-process, never reused before wrap.
- Handle `0` is invalid. `AT_FDCWD`-style convenience is provided by negative
  sentinel values documented per call, never by `0`.
- Handles carry rights (`read`, `write`, `exec`, `map`, `send`, `dup`). A call
  that exceeds rights returns `EPERM`.

## 6. Error codes

The native ABI uses its own table; personality layers map to their own
conventions (`errno`, `NTSTATUS`, Java exceptions).

| Value | Name | Meaning |
|---|---|---|
| 1 | `EPERM` | capability missing |
| 2 | `ENOENT` | not found |
| 3 | `EBADF` | invalid handle |
| 4 | `EAGAIN` | would block |
| 5 | `ENOMEM` | out of memory |
| 6 | `EACCES` | rights insufficient |
| 7 | `EFAULT` | invalid user pointer |
| 8 | `EEXIST` | already exists |
| 9 | `ENOTDIR` | not a directory |
| 10 | `EISDIR` | is a directory |
| 11 | `EINVAL` | invalid argument |
| 12 | `ENOSPC` | no space |
| 13 | `EROFS` | read-only |
| 14 | `ETIMEDOUT` | timeout |
| 15 | `EINTR` | interrupted |
| 16 | `ENOSYS` | not implemented |
| 17 | `EBUSY` | busy |
| 18 | `ECHILD` | no such child process |
| 19 | `EPIPE` | the other end of a pipe is closed |
| 20 | `ESRCH` | no such thread in this process |

## 7. Requirements

1. Kernel MUST validate every user pointer with an access-check helper; a fault
   while copying returns `EFAULT` rather than killing the caller, except for
   pointers passed to `user_copy_*` explicitly marked as must-fault.
2. Syscalls MUST be restartable: `EINTR` is only returned for calls documented
   as interruptible.
3. No syscall may block indefinitely without a timeout variant. The one exception
   is `proc_wait`, whose block is bounded by the life of the process it waits for,
   not by the cooperation of another party: a child that never ends is a bug in
   the child, and a `wait` with a timeout would answer "still running" with an
   error code that no caller can act on. A future `wait4` may add one.
4. Any new syscall MUST have a negative test proving that missing capabilities
   produce `EPERM`.

### 7.1 `proc_fork` and `proc_wait`

Both are implemented in [`process-lifecycle.md`](process-lifecycle.md), which is
normative for their memory, blocking and status rules. `proc_exec` is
[`exec.md`](exec.md). In ABI terms:

- `proc_fork` returns the child's pid in the parent and `0` in the child, or a
  negative error. It does not return an error in the child, because the child only
  exists if the call succeeded.
- `proc_wait(pid, status, flags)` blocks until the named child (or any child when
  `pid == 0`) has ended, then returns its pid and writes its status to `status`
  when that pointer is not null. `flags` must be `0`; a negative `pid` is
  reserved and rejected. A pid that is neither a live nor a collectable child of
  the caller yields `ECHILD`.
- A syscall that blocks is resumed at its own return path, with its own kernel
  stack and its own user stack pointer; nothing about the block is visible to the
  caller except that time passed.

### 7.2 `proc_exec`

`proc_exec(path, argv, envp)` replaces the caller's image and does not return on
success ([`exec.md`](exec.md) is normative for the memory, register and argument
rules). In ABI terms:

- On entry to the new image `%rdi` is not used and `%rsp` points at the argument
  block, so an `_start` written for Linux reads it unchanged; every register is
  zero.
- The call returns only a negative error: `ENOENT` for a name no image has,
  `EFAULT` for a pointer the caller cannot read, `EINVAL` for an argument list
  this slice cannot copy (more than 8 entries, or a string longer than 63 bytes),
  and `ENOMEM` when the new image cannot be loaded.
- The pid, the parent and the process-table slot survive; the kernel stack does
  too, and is empty when the new image starts.

### 7.4 `snap_*`

A snapshot is one insert into the subvolume tree and nothing else
([`ofsfs.md`](ofsfs.md) F11), so the call that makes one costs a name and a transaction and
not a copy of anything. That is the promise the system's rollback is built on, and it is the
reason these calls exist at all rather than being a file operation.

F24. `snap_create(const char *name, u32 flags)` takes the name of a subvolume and returns the
     id of a new snapshot of it. The name is at most 63 bytes and MUST NOT already exist: a
     second snapshot with one name is refused with `-EEXIST` rather than made, because two
     records with one key are a tree that cannot be searched. `flags` is zero in this slice,
     and any other bit is `-EINVAL`. The id returned is the snapshot's generation, which is
     the number the record carries and the only stable name a snapshot has before it is
     mounted.

F25. `snap_activate(id, u32 flags)` makes the current subvolume's root the one that snapshot
     named, which is what a rollback is: a pointer change and not a copy
     ([`ofsfs.md`](ofsfs.md) F12). An id that names no live snapshot is `-ENOENT`. The call
     MUST commit before it returns: a rollback that a reboot could undo is not one.

`snap_list` is the third call and is not in this slice: it is a formatting job over records
the two above already read, and a call that returns bytes no test reads is a call whose shape
is a guess.

### 7.3 `file_*`

[`ramfs.md`](ramfs.md) is normative for the namespace, the bodies and the offset
rules. In ABI terms:

- `file_open(path, flags, mode)` returns a handle in `1..=8`, or `ENOENT`,
  `EACCES`, `EINVAL` or `ENOSPC`. `flags` is `O_RDONLY` (0), `O_WRONLY` (1),
  `O_RDWR` (2), optionally `| O_CREAT` (0x40) and `| O_TRUNC` (0x200); any other bit
  is `EINVAL`. `mode` is accepted and ignored in this slice.
- `file_read` and `file_write` take `(handle, buf, n)` and return the number of
  bytes moved, `0` at end of file, or `EBADF`, `EACCES`, `EISDIR`, `ENOSPC`,
  `EFAULT`.
- `file_seek(handle, offset, whence)` returns the new offset; `whence` is 0 (set),
  1 (current) or 2 (end).
- `file_stat(handle, buf)` writes 16 bytes: `u64 size`, `u32 kind`, `u32 flags`,
  where kind is 1 for a file and 2 for a directory and flags is bit 0 read-only,
  bit 1 executable.
- `file_readdir(handle, buf, n)` writes 32-byte records — `u32 ino`, `u32 kind`,
  `u8 name[24]` — and returns the number of bytes written, `0` at the end, or
  `EINVAL` when `n` is smaller than one record.
- `file_unlink`, `file_mkdir`, `file_rename`, `file_statat`, `file_ioctl`,
  `file_sync`, `mount` and `umount` keep their numbers and return `ENOSYS`.

### 7.4 `pipe`

[`pipe.md`](pipe.md) is normative for the object, the counts and the waiting. In ABI
terms:

- `pipe(pair)` takes a pointer to two `u64`s, writes the read end in `pair[0]` and
  the write end in `pair[1]`, and returns 0. It returns `EFAULT` for a pointer the
  caller may not write, and `ENOSPC` when no pipe slot or no two handle slots are
  free. Either refusal creates nothing.
- Both ends are handles in the `file_*` table and are closed by `file_close`, so the
  eight handles of `7.3` are shared between files and pipes.
- `file_read` on a read end returns bytes in write order, `0` at end of file when no
  writer is left, and blocks when the pipe is empty and a writer remains. `file_read`
  on a write end is `EBADF`, and `file_write` on a read end is `EBADF`.
- `file_write` returns how many bytes it accepted, which may be fewer than asked, and
  blocks only when not one byte fits. With no reader left it is `EPIPE` and takes
  nothing.
- `file_seek` and `file_stat` on either end are `EINVAL`: a pipe has neither a
  position nor a size.

The call lives in the IPC group (`0x0204`) and not with `file_*`, because the object
is a conversation between two processes rather than an entry in the namespace. Its
handles, deliberately, are the file handles.

### 7.5 `proc_list`

[`shell.md`](shell.md) S10 and S11 are normative for the record layout. In ABI terms:

- `proc_list(buf, n)` writes one 16-byte record per process whose slot is in use, in
  table order: `u32 pid`, `u32 parent`, `u32 state`, `u32 reserved`. A free slot
  produces nothing.
- `state` is `1` ready, `2` running, `3` waiting, `4` zombie (a process that has
  ended and is waiting to be collected). The numbers are written down here rather
  than taken from an enum's order, so reordering the kernel's `State` cannot change
  the ABI.
- It returns the number of bytes written, which is a multiple of 16 and never more
  than `n`. A buffer that is smaller than the table is filled and the count says so;
  a caller that wants the rest asks again with the same buffer.
- `EINVAL` when `n` is not a whole number of records, `EFAULT` when the caller may
  not write `n` bytes at `buf`. Both refusals come before any byte is written.
- It takes no arguments beyond the buffer: the table is the caller's to filter, and
  a call that returned one process would need a cursor in the kernel that nothing
  else would use.

### 7.6 `thread_*`

[`threads.md`](threads.md) T4–T15 are normative for the behaviour; in ABI terms:

- `thread_create(req)` reads one 16-byte argument block, `#[repr(C)] struct
  thread_req { u64 entry, stack, argument, flags }`, from the caller's memory and
  returns the new thread's tid. That tid comes from the same counter as `fork`'s
  pids, so a live context never shares a number with another.
- It refuses, creating nothing, with `EINVAL` for `flags` that are not zero, an
  `entry` outside the process's code window, or a `stack` outside the stack window
  or not 16-byte aligned; with `EFAULT` for a request block the caller may not read,
  checked as a whole before anything is created; and with `ENOMEM` when no slot in
  the table is free. A refusal that had created a context would leave the table
  holding a thread the caller never learned the id of, so nothing is taken until
  every check has passed.
- `thread_exit(code)` ends the calling thread and never returns. In the process's
  leading thread it ends the process, because the leader owns the pid, the address
  space and the stack the other contexts stand in. The code is kept in the thread's
  outcome and there is no call that reads it (`threads.md` §6).
- `thread_yield()` returns `0`. It is not a `sched_yield` that always enters the
  scheduler: with no other ready context it returns without switching, and the
  kernel counts only the yields that had somewhere to go, so the printed pairs
  compare like with like.
- `thread_setaffinity(tid, mask)` returns `0` for a thread of the caller's process
  with bit 0 set in `mask`, `EINVAL` for a mask without bit 0, and `ESRCH` for a tid
  that is not a thread of the caller's process. With one CPU it stores nothing.
- A thread may not `fork` or `exec`: both return `EINVAL` (`threads.md` T11).

### 7.7 `mem_map` and `mem_unmap`

`mem_map` creates a mapping and returns its first address; `mem_unmap` removes one.
The model behind them is [`vma.md`](vma.md): a process's user memory is a list of
regions, and these are the two calls that change it.

```
u32 PROT_NONE  = 0
u32 PROT_READ  = 1
u32 PROT_WRITE = 2
u32 PROT_EXEC  = 4

u32 MAP_FIXED      = 0x10
u32 MAP_ANONYMOUS  = 0x20
```

The values are Linux's, on purpose: a program that knows `PROT_WRITE == 2` should
not have to learn a second set, and `ofs-libc` will map one to the other anyway.

`mem_map(hint, len, prot, flags, fd, off)`:

- `len` is rounded up to whole 4 KiB pages. `len == 0` is `EINVAL`.
- `PROT_READ` is implied by being mapped: x86_64 cannot refuse a read of a present
  page. `PROT_NONE` therefore maps a region every access faults on, and a program
  that asks for `PROT_WRITE` without `PROT_READ` gets both.
- `MAP_ANONYMOUS` is required in v0.1; without it the answer is `ENOSYS`, and `fd`
  and `off` must be zero or the answer is `EINVAL`.
- `hint == 0`: the kernel chooses, at the highest address below the previous
  mapping. `hint != 0` without `MAP_FIXED` is `EINVAL` — a hint that may be ignored
  is a promise the kernel cannot keep silently.
- `hint != 0` with `MAP_FIXED`: the range must be page-aligned, inside the covered
  gigabyte and free. Anything else is `ENOMEM`. A `MAP_FIXED` over an existing
  mapping does **not** replace it; the call fails.
- The returned address is page-aligned and is the address the region starts at.
- The pages cost nothing until they are touched: a mapping of N pages allocates no
  frames and is filled one page at a time by the fault handler (`vma.md` V5).

`mem_unmap(addr, len)`:

- `addr` is page-aligned and `len` is rounded up; `addr == 0` or `len == 0` is
  `EINVAL`.
- The whole range must lie inside the caller's mappings. A range that starts or
  ends outside them is `EINVAL`, and nothing is unmapped: half a `mem_unmap` is a
  leak the caller cannot see.
- A range at either end of a region shortens it; a range in the middle splits it in
  two. Every frame in the range is released, and a page table whose entries are all
  gone afterwards is freed, so that a map/unmap pair leaves the frame count where it
  started.

## 8. Compliance tests

| ID | Test |
|---|---|
| `[syscall/2.1]` | return convention and clobber list verified by a libc-level wrapper test |
| `[syscall/4.1]` | every listed number exists and rejects invalid handles with `EBADF` |
| `[syscall/5.2]` | handle rights enforced (`EPERM` on write to read-only handle) |
| `[syscall/7.1]` | unmapped pointer yields `EFAULT`, process survives |
| `[syscall/7.3]` | `proc_wait` blocks on a live child, is resumed when it ends, and returns `ECHILD` for a pid that is not its child |
| `[syscall/7.4]` | negative tests for all capability-gated calls |
| `[syscall/7.2]` | `proc_exec` never returns on success; `ENOENT` for an unknown name, `EFAULT` for an unreadable pointer, `EINVAL` past the argument limits |
| `[syscall/7.3]` | `file_*`: open/read/write/seek/stat/readdir round-trip, `EBADF` on a closed handle, `ENOENT`, `EACCES`, `EISDIR`, `ENOTDIR`, `EFAULT`, `ENOSPC` at the table and size limits |
| `[syscall/7.4]` | `pipe`: a pipe and two handles, a byte stream across a `fork` that is longer than the ring, `EBADF` on the wrong end, `EPIPE` with no reader, end of file after the last writer, `EINVAL` on `seek`, `EFAULT` on the pair, `ENOSPC` at eight pipes |
| `[syscall/7.5]` | `proc_list`: whole records for the live processes, this process among them with its own pid and the running state, `EINVAL` on a length that is not a whole record, `EFAULT` on a buffer the caller may not write |
| `[syscall/7.6]` | `thread_*`: a created thread runs at its entry with its argument, `EINVAL` for bad flags, an entry outside the code window or a misaligned or out-of-window stack, `EFAULT` on a request block the caller may not read, `ESRCH` and `EINVAL` from `thread_setaffinity`, `EINVAL` from `fork` and `exec` in a thread |
