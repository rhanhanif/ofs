# exec: replacing a process's image

Status: normative for phase P1.

## 1. Scope

`proc_exec` — the third call of the fork/exec/wait triad. It keeps the process and
replaces everything about it that is not identity: its address space, its stack,
its registers, and the image it runs.

Out of scope: passing file descriptors to the new image, signals, `execveat`,
`feexecve`, shebang scripts, and directories below the root. The namespace a path
is resolved in is [`ramfs.md`](ramfs.md).

## 2. Why this exists

`fork` made a copy of a running program; `wait` made the copy collectable. Neither
lets a process become a *different* program, and a system that can only run the
image it was booted with cannot run a shell that starts anything.

`exec` is the operation that cannot be undone. Every other syscall so far either
returned a value or failed leaving things as they were; `exec` succeeds by
destroying the caller's memory and its own return path, so it has to get the order
of destruction exactly right — the arguments must be read out of memory that is
about to stop existing, the new space must be loadable before the old one is
dropped, and the old one must not be dropped while `%cr3` still points at it.

## 3. Model

`exec` is the only syscall that does not return on success. A caller that sees a
return value has been told that the image is unchanged — which is why the failure
path is required to be cheap, complete and observable rather than "unlikely".

A path is resolved in the flat namespace of [`ramfs.md`](ramfs.md), and only an
entry marked executable can be loaded. The seeded images are those entries, which is
the bootstrap exemption (D12) in its last form: the *bytes* are the kernel's, the
*naming* is the filesystem's, and the VFS that replaces ramfs in P2 changes neither
the ABI nor this requirement.

## 4. Requirements

### 4.1 Identity

E1. `proc_exec` MUST replace the caller's image and MUST NOT return on success. On
failure it MUST return a negative error and MUST leave the caller exactly as it
was: same image, same address space, same registers, same return path.

E2. The pid MUST NOT change. Neither MUST the parent, the process-table slot, nor
the kernel stack. `exec` changes what a process *is*, not who it is
([`process-lifecycle.md`](process-lifecycle.md) L11 still applies: a child that
execs is still collectable by its parent).

E3. On entry to the new image the pid MUST be the same number `proc_getpid`
returned before the call.

### 4.2 Memory

E4. The new image MUST run in a new address space. No frame, no page table and no
byte of the old window MAY remain reachable. A program that wrote to its data page
before `exec` MUST NOT find that value after it, at any address.

E5. The old address space MUST NOT be destroyed while `%cr3` still points at it,
and the old user memory MUST NOT be read after the new address space is loaded
(`scheduler.md` S20).

E6. The arguments MUST be copied out of the caller's memory while that memory is
still the caller's.

### 4.3 Registers and the stack

E7. On entry, `%rip` MUST be the image's entry point, `%rsp` MUST be the argument
block described below, and every other general purpose register MUST be zero. No
value the old program held MAY be visible to the new one.

E8. `%rsp` MUST be 16-byte aligned, and the argument block MUST be:
    `[rsp] = argc`, then `argc` pointers to the argument strings, then a null
    pointer, then the environment pointers, then a null pointer, then the strings
    themselves. This is the layout Linux uses, so a Linux-ABI `_start` reads it
    without a translation layer.
E9. `%rsp` MUST be at least 4096 bytes below the top of the stack page, so the
    program has a stack rather than one frame's worth of space.

E10. The entry MUST go through the same interrupt-return path as a process the
kernel created (`scheduler.md` S17). There MUST NOT be a second way into a user
program.

### 4.4 Arguments

E11. `path` MUST be a NUL-terminated string inside the user limit. `argv` and
`envp` MUST be null-terminated arrays of pointers to NUL-terminated strings, or
null, in which case they count as empty.

E12. A path that names no entry MUST fail with `-ENOENT`, before anything is
allocated. An entry that is not a file MUST fail with `-EISDIR`, a file that is not
executable MUST fail with `-EACCES`, and a path that is not a name MUST fail with
`-EINVAL` — the same answers, for the same strings, as `file_open` gives
(`specs/ramfs.md` F2, F19).

E13. A pointer that is not readable by the caller MUST fail with `-EFAULT`. A
missing terminator, more than 8 arguments, or an argument longer than 63 bytes MUST
fail with `-EINVAL`. Those are limits of this slice: the kernel copies into a fixed
buffer of known size, and a limit that can be stated is better than one that is
discovered by exhausting the kernel stack.

E14. `argv[0]` and `envp` are passed through unchanged. The kernel MUST NOT
interpret, merge or reorder them, and MUST NOT add an `argv[0]` of its own.

### 4.5 Cost

E15. A failed `exec` MUST NOT leave a frame allocated, a page mapped, or a slot
changed. The frame count MUST be the same after it as before.

E16. A successful `exec` MUST return every frame of the old window and account for
every frame of the new one: when the process ends, the allocator MUST be back where
it was before the process ever ran.

## 5. Verification

Two images and one process that forks:

- the parent writes a marker into its data page, forks, and the child (still a copy
  of the parent) reads its own pid into the argument list, sets a register to a
  known value and calls
  `proc_exec("/exec-child", {"exec-child", "hello", "4242", pid}, {"OFS=1"})`;
- the child image checks everything a program can check:
  - `argc` is 4 and `%rsp` was 16-byte aligned at entry (`E7`, `E8`);
  - `argv[0..4]` and `envp[0]` hold the exact strings the parent passed, including
    the pid as text (`E14`);
  - the marker the parent wrote is *gone* — the same virtual address reads zero
    (`E4`);
  - the register the parent set reads zero (`E7`);
  - `proc_getpid` returns the pid the child had before the exec (`E2`, `E3`);
- the child exits `0x42`; the parent waits, requires that status, then calls
  `proc_exec("/nobody", ...)` itself, requires `-ENOENT`, checks its own marker is
  still there, and exits 0 (`E12`, `E1`).

| Marker | Proves |
|---|---|
| `sched: pid N exec /exec-child: entry 0x…, 2 segment(s), slot S` | E1, E2, E4 |
| `sched: pid N exec: stack 0x…, argc 4, envc 1` | E8, E9, E14 |
| `[ofs-user pid N] exec was given the arguments` | E14 |
| `[ofs-user pid N] the image before exec is gone` | E4 |
| `[ofs-user pid N] the registers before exec are gone` | E7 |
| `[ofs-user pid N] exec kept my pid` | E2, E3 |
| `[ofs-user pid N] a failed exec left this program alone` | E1, E12 |
| `sched: N exec(s), M attempted` | E1, E12 |
| `sched: exec self test passed` | all of the above together |

The kernel side asserts what a program cannot: exactly one image was replaced, two
calls were attempted, and the frame count is back where it started after both
processes have been collected (`E16`).

Nothing here asserts that the parent blocked. Whether it did is timing: this child
has no reason to run long, so on a fast machine it has already ended when its
parent reaches `proc_wait` and the wait returns without giving up the CPU. That is
a correct wait, not a missed one. Blocking is asserted where it is deterministic —
[`process-lifecycle.md`](process-lifecycle.md)'s test, whose child spins for several
timer ticks on purpose. The first CI run of this slice did assert it and failed on
the faster machine, which is the recording of that mistake.

The pid travels to the new image as an argument string, not as a register or a
global: a register does not survive `exec` by design, and the address the argument
was stored at belongs to the old image.

### 5.1 How each was verified

Each assertion is checked by breaking the thing it asserts and confirming the boot
test fails. The results below are the observed ones, not the intended ones.

| Broken on purpose | Observed |
|---|---|
| the argument strings are read as if from the new, already-zeroed stack (`lengths[index] = 0`) | child exits `117` (`0x75`): `exec was given the arguments` was never printed |
| the entry frame is handed the value the old program left in `%r12` | child exits `115` (`0x73`): `the registers before exec are gone` was never printed |
| the old image's marker is planted in the new space after it is loaded | child exits `116` (`0x74`): `the image before exec is gone` was never printed |
| the entry frame's `%rsp` is the top of the stack page, with no argument block | child dies of a page fault, vector 14, before it checks anything |
| `exec` returns instead of entering the new image | child exits `101` (`0x65`): it kept running as its old self |
| the old address space is not destroyed | `PANIC: the exec test leaked frames` |

Two of these were worth doing properly rather than plausibly. The first attempt at
"`exec` returns" put the return *after* the new address space had been activated
and the new frame built — a state no correct code ever creates. The process resumed
at its old `%rip` in the new space, which in this image happened to be executable
code, so the test passed on one run and failed on another. The break now returns
before anything is touched, and the failure is the one the requirement describes.
The first attempt at the argument break emptied the *path* instead, which fails
with `ENOENT` before the arguments are read at all: the right answer for the wrong
reason.

## 6. Deliberate limitations

- Paths name entries in the flat ramfs, which is seeded at boot with the images the
  kernel carries (`/init`, `/rogue`, `/fork`, `/exec`, `/exec-child`). This is the
  D12 bootstrap exemption and it disappears with the VFS in P2.
- The image is not copied: the loader reads the entry's bytes where they are, which
  is why an executable entry must be read-only (`specs/ramfs.md` F19).
- No file descriptors, so nothing to close and no close-on-exec flags.
- 8 arguments of at most 63 bytes. The limits exist because the kernel copies
  through a fixed buffer, and they are stated rather than implied.
- No `exec` of an image that is already loaded and running by another process:
  each process gets its own frames, always.
- The post-allocation failure path (`ENOMEM` from the loader or the stack) is
  unreachable in this slice, because every image is compiled into the kernel and
  validated at build time. Its cleanup is written (`space.destroy()` and the frame
  is never mapped) but no test reaches it. `E15` is verified through the
  pre-allocation failures, which are the ones a program can actually cause.
