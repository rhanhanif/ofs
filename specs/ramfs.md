# ramfs and the file calls

Status: normative for phase P1.

## 1. Scope

The first filesystem, and the seven calls that reach it: `file_open`,
`file_close`, `file_read`, `file_write`, `file_seek`, `file_stat`,
`file_readdir`. The namespace it provides is flat, lives in kernel memory, and is
gone at reboot.

Out of scope: directories below the root, `unlink`, `rename`, `mkdir`, hard or
symbolic links, permissions beyond "read-only entry" and "executable entry",
timestamps, on-disk storage, and every other file call in the ABI table, which keep
their numbers and return `-ENOSYS`.

## 2. Why this exists

`exec` takes a path and resolves it against a table built at compile time. That is
enough to prove the mechanism and useless for anything else: the table cannot be
listed, read, written, or asked what it contains, and the first thing a shell needs
is to read a file whose name a user typed.

A filesystem in memory is the smallest thing that makes a path mean something. It
is also the first kernel object that outlives the process that created it, which is
what separates a file from a variable: a program writes a byte, ends, and the byte
is still there for the next program that asks.

The bootstrap exemption (D12) still applies to *where the first bytes come from*:
the seeded files are the images the kernel carries. It stops applying to how they
are named, because from here on a path is looked up in the filesystem, and the VFS
that replaces this one in P2 changes the implementation without changing the ABI.

## 3. Model

One root directory, entries with a name and a body, no nesting. A handle is a
per-process index into a table of eight open files, each with its own offset; the
inode, and therefore the bytes, are shared by every handle that names them.

Entries are of two kinds: `DIR` (the root, and nothing else in this slice) and
`FILE`. A file is either read-only — the seeded images and the seed text, whose
bytes are a slice of the kernel image and cost nothing — or writable, in which case
its bytes live in a heap `Vec` and grow with `file_write`.

## 4. Requirements

### 4.1 Names

F1. The namespace MUST be flat and MUST have exactly one directory, the root,
    whose name is `/`.
F2. A name MUST be at most 23 bytes. A path is a name with at most one leading `/`
    removed; `motd` and `/motd` MUST be the same entry. A path of exactly `/` MUST
    denote the root. A path that is empty, that contains a `/` after the first
    byte, that is `.` or `..`, or whose name is longer than 23 bytes MUST fail with
    `-EINVAL`.
F3. A name that no entry has MUST fail with `-ENOENT`.
F4. The seed set MUST be created at boot, MUST NOT be creatable by a program, and
    MUST be listed by `file_readdir` in the order it was created.

### 4.2 Handles

F5. A handle MUST be a per-process value in `1..=8`, MUST be invalid once closed,
    and MUST NOT be inherited by a process created after the close. Handle `0` is
    never valid. Any other value MUST fail with `-EBADF`.
F6. `file_open` on an entry MUST NOT create a new inode; opening twice MUST give two
    handles with independent offsets and one shared body.
F7. `fork` MUST give the child a copy of the parent's handle table: the same
    inodes, and each offset the parent's at the moment of the fork.
F8. A handle MUST survive `proc_exec` unchanged, because it belongs to the process
    and the process survives (`specs/exec.md` E2).
F9. A process that ends MUST release every handle it holds, whether it exited or
    was killed by a fault (`specs/process-lifecycle.md` L9).

### 4.3 Reading and writing

F10. `file_read(handle, buf, n)` MUST read at the handle's offset, MUST return the
     number of bytes copied, MUST advance the offset by that number, and MUST return
     `0` at end of file.
F11. A read MUST NOT copy more than `n` bytes, MUST NOT copy past the end of the
     body, and MUST copy all `n` bytes or none if the destination is not writable by
     the caller: the range is validated before the first byte is copied
     (`-EFAULT`).
F12. `file_write(handle, buf, n)` MUST write at the handle's offset, extend the file
     when the offset is at or past the end, zero-fill any gap that extension
     creates, and advance the offset by the number of bytes written.
F13. A write to a read-only entry MUST fail with `-EACCES` and MUST NOT change the
     body.
F14. A write that would make a body larger than 65536 bytes MUST fail with
     `-ENOSPC` and MUST NOT change the body. A write that would need a sixteenth
     inode to exist at all fails the same way (`file_open` with `O_CREAT`).
F15. `file_seek(handle, offset, whence)` MUST support `SET` (0), `CUR` (1) and
     `END` (2), MUST allow any non-negative result including one past the end of the
     body, and MUST return the new offset. A negative result MUST fail with
     `-EINVAL`.

### 4.4 Metadata and directories

F16. `file_stat(handle, buf)` MUST write 16 bytes: the body size, the kind, and the
     entry's flags (read-only, executable). It MUST describe the entry, not the
     handle: two handles on the same entry MUST report the same size.
F17. `file_readdir(handle, buf, n)` on the root MUST write whole 32-byte records —
     inode, kind, name — MUST advance the handle, MUST return the number of bytes
     written, and MUST return `0` when there are no records left. It MUST write only
     complete records, so a buffer smaller than 32 bytes gets `-EINVAL` rather than a
     partial record.
F18. `file_read` on the root MUST fail with `-EISDIR`. `file_readdir` on a file MUST
     fail with `-ENOTDIR`.

### 4.5 The disk filesystem's prefix

F23. A path that begins `/disk/` MUST be resolved by the mounted disk filesystem and not by
     this namespace: the rest of the path is an OFSFS path, resolved by the rules in
     [`ofsfs.md`](ofsfs.md) §7.4. A handle opened that way carries the inode number and an
     offset, and `file_read` on it reads a window from that offset — the size of the
     caller's buffer, not the size of the file. Everything else about the handle is the same:
     `file_close` closes it, an offset past the end reads 0, and a failed read leaves the
     offset where it was.

     The prefix is a name and not a mount table: this slice has one disk filesystem, mounted
     by the boot, and a table is what a second one would need. A path that begins `/disk/`
     with an empty tail is the disk filesystem's root, which is a directory, so `file_read`
     on it is `-EISDIR` and `file_readdir` lists it. When no disk filesystem is mounted the
     prefix answers `-ENOENT` for every path under it, and says so once at boot rather than
     per call.

     This exists because the acceptance line's "install, reboot, still present" is a claim
     about a program reading something a previous boot wrote. The ramfs namespace cannot
     make that claim: nothing in it survives a reboot by construction.

### 4.6 exec

F19. `proc_exec` MUST resolve its path through this namespace and MUST accept only
     an entry that is a file and is marked executable. A missing entry is `-ENOENT`,
     an entry that is not a file is `-EISDIR`, and a file that is not executable is
     `-EACCES`. The bytes it loads MUST be the entry's current bytes.

### 4.7 Limits and cost

F20. The limits are: 16 inodes, 8 handles per process, 65536 bytes per body, 23
     bytes per name. Each is enforced with an error, not by truncation.
F21. A syscall that fails MUST NOT allocate a frame, create an entry, move an
     offset, or change a body. A successful `file_read` MUST NOT allocate anything.
F22. Bytes written to files are never reclaimed in this slice, because nothing can
     delete a file; F20 is what bounds the cost. The seeded files cost nothing: their
     bodies are slices of the kernel image.

## 5. Verification

One program runs after the two process tests, so the seed set is exactly what the
kernel created:

- opens `motd`, reads it, compares the bytes with the text the kernel seeded, and
  prints a marker; stats it and requires size, kind, and the read-only flag
  (`F4`, `F10`, `F16`);
- seeks to 0 with `SET`, reads eight bytes, and requires the file's first eight —
  which is also the only way to see that the read moved the offset at all;
- closes it, then reads the closed handle and requires `-EBADF` (`F5`);
- opens `hello.txt` with `O_TRUNC`, writes 18 bytes, seeks back, reads them, and
  compares — a file it wrote itself (`F12`);
- opens `motd` for writing and requires `-EACCES`, then re-reads it and requires
  the body unchanged (`F13`);
- opens a name that does not exist and requires `-ENOENT` (`F3`);
- opens `/`, calls `file_readdir` with a 16-byte buffer and requires `-EINVAL`,
  then lists with a 32-byte buffer until zero, counting records and requiring the
  seeded names in order — so the refused call also has to have left the offset
  alone (`F17`, `F21`);
- reads the root and requires `-EISDIR`; calls `file_readdir` on a file and
  requires `-ENOTDIR` (`F18`);
- seeks `hello.txt` back to 0 and reads into a pointer that is not mapped,
  requiring `-EFAULT` — seeking first, because a read at the end of a file copies
  nothing and a copy that never happens cannot fault (`F11`);
- calls `proc_exec` on `motd` and requires `-EACCES`: a file, and not an image
  (`F19`);
- opens a 40-byte name and requires `-EINVAL` (`F2`);
- forks: the parent has `shared.txt` open at offset 3 and the child writes through
  its inherited handle at offset 3; the parent, after the wait, reads from its own
  offset 3 and finds the child's bytes there, having written its own before the
  fork (`F7`);
- opens `motd` seven more times, requires `-ENOSPC` from the eighth, and closes
  them (`F5`, `F20`);
- creates entries until the inode table refuses, closing each handle as it goes so
  that the refusal is the inode limit and not the handle limit (`F14`, `F20`).

| Marker | Proves |
|---|---|
| `fs: 8 entries, 6 of them images` | F4 |
| `[ofs-user pid N] read the seeded file` | F10, F16 |
| `[ofs-user pid N] seek moved the offset` | F15 |
| `[ofs-user pid N] a closed handle is not a handle` | F5 |
| `[ofs-user pid N] wrote and read back its own file` | F12 |
| `[ofs-user pid N] a read-only entry kept its bytes` | F13 |
| `[ofs-user pid N] a short buffer gets no half record` | F17, F21 |
| `[ofs-user pid N] the namespace lists what it has` | F4, F17 |
| `[ofs-user pid N] the wrong kind of handle is refused` | F18 |
| `[ofs-user pid N] a bad pointer is not a buffer` | F11 |
| `[ofs-user pid N] exec refuses what is not an image` | F19 |
| `[ofs-user pid N] a long name is refused` | F2 |
| `[ofs-user pid N] a forked child shares the body, not the offset` | F7 |
| `[ofs-user pid N] the tables fill and refuse` | F5, F14, F20 |
| `fs: 0 handles open, 16 inodes, 24 bytes owned` | F9, F20, F21 |
| `fs self test passed` | all of the above together |

The kernel asserts what a program cannot: after the test's process has ended no
handle is still open (`F9`), the table holds the sixteen inodes the program filled
it with (`F20`), and the bodies hold exactly the 24 bytes it wrote — eighteen and
six — so no failed call added any (`F21`).

Frames are deliberately not the measure here, and the first draft of this section
said they were. A write is allowed to allocate, and `F22` says nothing gives it
back, so a successful write that happens to need a new heap frame moves the frame
count and is not a leak. What must not allocate is a *failed* call, and the byte
count is what shows it.

### 5.1 How each was verified

Each assertion was checked by breaking the thing it asserts and confirming the
boot test fails. The "observed" column is what the run actually said, not what was
expected.

| Broken on purpose | Observed |
|---|---|
| a read copies bytes before validating the destination | page fault, vector 14, error `0x2` (a write) at ring 0, `PANIC: unhandled cpu exception` |
| one offset shared by every handle instead of one per handle | the re-opened `motd` reads nothing: status `0x8C` |
| `fork` gives the child offset 0 instead of a copy | the parent's read at 3 finds nothing: status `0x96` |
| `motd` is seeded writable instead of read-only | `file_stat` reports flags `0`, status `0x84` |
| `file_open` on a missing name creates it | `-ENOENT` never arrives: status `0x8D` |
| `file_readdir` fills a short buffer with half a record | the call returns 8 instead of `-EINVAL`: status `0x9A` |
| a process that ends keeps its handles | `fs: 2 handles open`, `PANIC: the filesystem test left a handle open` |
| `exec` accepts a file that is not executable | `cannot exec pid 9: image is too small to be an ELF64 file`, then `PANIC: an image compiled into the kernel did not load` |
| a refused `readdir` moves the offset anyway | the listing starts at the second record: status `0x8F` |

Two of these were wrong the first time and are worth recording:

- The bad-pointer check originally read at the offset the previous check had left,
  which was the end of the file. A read at the end copies nothing, so the kernel
  never touched the pointer and the check proved only that end-of-file is not an
  error. Breaking the validation could not fail it. The test now seeks to 0 first,
  and the break faults.
- The handle-release break was applied to the wrong one of the two places the
  table is emptied. A new process gets an empty table in `create`, and a process
  that ends releases its own in `exit_current`; removing the first changed nothing
  observable, because the second had already done the work. Removing the second
  shows the two handles that were open at exit — the parent's and the collectable
  child's.

The break where `exec` accepts a non-image panics rather than returning an error.
That is this slice's design and not an accident: every executable entry is
read-only and its bytes are the kernel's (`F19`), so an image that fails to load is
a kernel bug, and the kernel says so. When a later slice lets a program `exec` a
file it wrote itself, that becomes `-ENOEXEC` and a program's problem.

## 6. Deliberate limitations

- No subdirectories, no `unlink`, no `rename`, no permissions per user, no
  timestamps, no `O_APPEND`, no symlinks.
- Nothing is on disk. Everything is gone at reboot, and the seed set is the images
  the kernel carries.
- Memory used by written files is never returned, because nothing can delete a
  file. The 64 KiB ceiling and the 16-inode table are what keep that bounded.
- Two processes may hold the same entry at the same time and their writes interleave
  at byte granularity; there is no locking, because there is one CPU and no blocking
  call in this path.
- Handle numbers are indexes, not capabilities: a process cannot pass a handle to
  another process, which is why `fork` copies the table rather than sharing it.
