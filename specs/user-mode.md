# User mode

Status: normative for phase P1. The transition and the syscall path are still the
contract; the single fixed window and the one-task-at-a-time model are superseded by
[`scheduler.md`](scheduler.md), which gives every process its own window at the same
addresses and its own kernel stack.

## 1. Scope

The first time the CPU runs code at privilege level 3, and the first time it
returns from it: the ring transition in both directions, the `syscall` entry path,
the ELF64 image the task runs, and the two ways a task ends — a call to
`proc_exit`, and a fault the CPU takes while the task is running.

Out of scope: more than one address space, scheduling between tasks, threads,
`fork`/`exec`, the VFS, and signals. A task here is one static ELF image run once,
which is the smallest thing that makes the transition real.

## 2. Why this exists

Everything above the kernel — `ofs-init`, Plasma, the Win32 and Android
personalities — is a user process. None of it can be written until the CPU can be
moved out of ring 0 and brought back under control, and none of the kernel's
protections mean anything until there is code running that they protect *against*.

This slice is also where the kernel starts having to distrust its caller. Up to
here every pointer the kernel dereferenced was its own. The first syscall
argument is the first pointer that comes from outside.

## 3. Address space

```
0x0000_0000_0000_0000 .. 0x0000_0000_0020_0000   kernel identity map   (not user)
0x0000_0000_0040_0000 ..                         user code             (user, X)
0x0000_0000_0060_0000 ..                         user data             (user, RW, NX)
0x0000_0000_0080_0000 .. 0x0000_0000_00A0_0000   user stack            (user, RW, NX)
0xFFFF_8000_0000_0000 ..                         kernel direct map     (not user)
0xFFFF_A000_0000_0000 ..                         kernel heap           (not user)
```

The window is fixed here and becomes per-process in P2. Three pages, each its own
2 MiB mapping, because that is the only granularity the kernel's page tables have.
A consequence worth stating: a task's writable data cannot share a 2 MiB page with
its code, because one page cannot be both writable and not writable. The loader
rejects an image that asks for it rather than mapping it wrongly.

`0x0000_8000_0000_0000` is the user limit: the highest address a user pointer may
name, and the bound every syscall argument is checked against.

Three fixed pages also mean a segment cannot exceed 2 MiB, and that a program's
code and data are each limited to one page. That is a property of this slice, not
of the format: P2 replaces the static window with a per-process VMA tree and the
limit disappears with it. The loader refuses an image that does not fit instead of
truncating it.

## 4. Requirements

### 4.1 Isolation

U1. Every mapping reachable from ring 3 MUST have the user bit set in all four
levels of its page-table path, and no mapping without it MAY be reachable. A
kernel page an unprivileged program can name is the end of every guarantee the
kernel makes.

U2. The kernel MUST NOT rely on the user bit alone to keep ring 3 away from kernel
memory: the user window MUST lie below the user limit, and the kernel's own
mappings MUST stay above it.

U3. A fault taken at ring 3 MUST terminate the task and be reported. It MUST NOT
panic the kernel, and it MUST NOT be ignored. A fault taken at ring 0 MUST still
panic: in ring 0 it is a kernel bug, and continuing after one is worse than
stopping.

### 4.2 The image

U4. The kernel MUST validate an ELF64 image before using any of it: magic, class,
data encoding, machine, `e_phentsize`, and a program header table that lies inside
the image. A rejected image is reported with the reason and the task is not
started.

U5. A `PT_LOAD` segment's target range MUST lie inside the user code or user data
window. A segment that would load over the kernel, over low memory, or above the
user limit MUST be rejected.

U6. `p_filesz` bytes MUST be copied from the image and `p_memsz - p_filesz` bytes
MUST be zero, so a `.bss` starts at zero. Copying the file image and leaving the
rest is the classic way to leak whatever the frame held before.

U7. Segment permissions MUST come from the segment: an executable segment MUST be
mapped executable, a writable segment MUST be mapped writable, and a segment
without those flags MUST be mapped without them. NX is set by default; executable
is the exception.

U8. Two segments with different permissions MUST NOT share a 2 MiB page. The
loader detects it and refuses the image.

### 4.3 Entering and leaving ring 3

U9. The first entry MUST be an `iretq` that supplies the task's code selector, its
own stack, and `RFLAGS.IF` set, so the task runs with interrupts enabled and can
be preempted by the timer.

U10. Returning to ring 3 after a syscall MUST use `sysretq`, and the return RIP it
pops MUST be canonical and inside the user window. `sysretq` with a bad RIP faults
in ring 0 with the user's address in `RCX`, which turns a user bug into a kernel
panic.

U11. A task MUST be able to end in two ways — `proc_exit` and a ring-3 fault — and
both MUST return control to the kernel code that started it, with the status
available there. Neither may halt the machine.

### 4.4 The syscall path

U12. `syscall` does not switch stacks: `%rsp` on entry is still the user's. The
entry path MUST switch to a kernel stack before it pushes anything, and it MUST
save the user stack pointer because the only copy of it is in `%rsp`.

U13. `SFMASK` MUST clear `RFLAGS.IF` on entry. Between the `syscall` and the stack
switch the kernel is running on the user's stack; an interrupt arriving there would
push a frame onto memory the user chose, and the handler would return into it.

U14. The kernel stack used by the syscall path MUST be a static of its own, distinct
from the stack `kmain` runs on, and MUST be 16-byte aligned at the `call` into
Rust.

U15. Every user pointer MUST be validated before it is dereferenced: the range
`[ptr, ptr+len)` MUST lie entirely below the user limit with no wrap. A pointer
that fails returns `-EFAULT` and the task continues.

U16. An unknown syscall number MUST return `-ENOSYS`. It MUST NOT panic and MUST
NOT be reported as an exception: a user program asking for something the kernel
does not have is a normal event.

U17. `sysretq` MUST restore the user's flags from the value the `syscall`
instruction saved, so a task that entered with interrupts enabled returns with
them enabled.

U18. All registers except `%rax` (return value), `%rcx` and `%r11` (clobbered by
the instruction itself) MUST be preserved across a syscall.

## 5. Syscalls in this slice

Only what the test program needs, from [`syscall-ofs.md`](syscall-ofs.md):

| # | Name | Args | Behaviour |
|---|---|---|---|
| `0x0001` | `proc_exit` | `int status` | ends the task; never returns |
| `0x0005` | `proc_getpid` | – | returns 1 for the first task |
| `0x0900` | `log_write` | `u32 level, const char *msg, size_t len` | writes to the kernel console and serial |

`log_write` writes the bytes as given. It exists for exactly this: a program that
has no console of its own yet still needs to say that it ran.

## 6. Verification

Two images are built and run, because one program cannot prove both halves:

- `user/init.asm` — well behaved: writes a line with `log_write`, checks that
  `proc_getpid` returns 1, reads its `.bss` before writing it, stores a byte in its
  writable data segment and reads it back, asks for a syscall that does not exist,
  passes an unmapped pointer to `log_write`, calls `log_write` while holding
  sentinels in `%r8`/`%r9`/`%r10`, checks that interrupts are still enabled, and
  calls `proc_exit(0)`. Each failed check exits with its own status, so a failure
  names itself instead of needing a debugger.
- `user/rogue.asm` — executes `cli`, which is privileged and must raise a general
  protection fault at ring 3.

| Marker | Proves |
|---|---|
| `user: msrs configured` | U10, U13, U14 |
| `user: page 0x… -> 0x… execute` / `write` | U7 |
| `user: loaded N segment(s)` | U4, U5, U6, U8 |
| `user: entering ring 3 at` | U9 |
| `[ofs-user] hello from ring 3` | the whole path: entry, syscall, pointer validation, console |
| `[ofs-user] unmapped pointer returned EFAULT` | U15 |
| `[ofs-user] registers survived the syscall` | U18 |
| `user: exit status 0` | U11, U17, U18 |
| `user: ring 3 fault caught: vector 13` | U3 |
| `user: task terminated by vector 13` | U11 |
| `user: kernel still running` | U1, U2, U3 |
| `user: all N free frames still free` | the loader returns its frames |
| `user self test passed` | all of the above together |

Three of these were verified by breaking the thing they assert, because a test that
cannot fail is not a test. Removing the `%r8` restore from the entry stub makes the
program exit with status 7; removing the `p_memsz - p_filesz` zeroing makes it exit
with status 3, because the loader poisons each page with `0xAA` before writing the
segments and a `.bss` that is merely zero by luck is then visible; and removing the
unmap after a task ends makes the frame count drop across the two runs, which the
kernel reports as `frame count went from N to N-512`.

The register check deserves its own note, because the obvious version of it does
not work. `proc_getpid` returns 1 without touching a single caller-saved register,
so sentinels held across *that* call survive even when the entry stub restores
nothing — the test would pass and prove nothing. It calls `log_write` instead, whose
compiled implementation uses `%r8`, and only then does the missing restore show up.

The `cli` in the second image is the one assertion that cannot be faked: if the
privilege level is not really 3, the instruction succeeds and the kernel sees
nothing.
