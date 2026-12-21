# Processes and scheduling

Status: normative for phase P1.

## 1. Scope

The second process, the address space that isolates it from the first, and the
timer that takes the CPU away from a program that is not finished. It replaces the
single fixed window of [`user-mode.md`](user-mode.md) with one address space per
process, and the single run-to-completion task with a preemptive round-robin
scheduler.

Out of scope: threads, priorities, blocking waits, `wait4`, per-process resource
limits, and SMP. A process here is still one static ELF image started by the
kernel, but there can be several at once and they no longer trust each other.
`fork`, `wait` and the blocking they need are
[`process-lifecycle.md`](process-lifecycle.md); replacing a process's image is
[`exec.md`](exec.md).

## 2. Why this exists

`user-mode.md` ran one program at a time in one fixed window. That was enough to
prove the ring transition, and not enough for anything else: a shell cannot start a
program while it is still running, and two programs share memory the moment they
can run at the same time. Isolation is the property the whole system rests on —
the Win32 and Android personalities will run other people's code, and a personality
whose failures are visible to its neighbours is not a personality, it is a bug.

The second half is preemption. A program that never calls `proc_exit` must still
lose the CPU. If the scheduler only runs when a program asks it to, every program
that hangs takes the machine with it, which is precisely the behaviour an operating
system is supposed to prevent.

## 3. Address space layout

Every process has its own top-level page table. Its contents are:

```
0x0000_0000_0000_0000 ..   the low half         private to this process, empty at first
0x0000_0000_0040_0000 ..   code               private to this process, user, X
0x0000_0000_0060_0000 ..   data               private to this process, user, RW, NX
0x0000_0000_0080_0000 ..   stack              private to this process, user, RW, NX
0xFFFF_8000_0000_0000 ..   direct map         shared with the kernel, not user
0xFFFF_FFFF_8000_0000 ..   kernel image       shared with the kernel, not user
0xFFFF_A000_0000_0000 ..   kernel heap        shared with the kernel, not user
```

The kernel part is a copy, not a second implementation: an address space is built
by copying the kernel's own top-level entries and then supplying its own low half —
a fresh page-directory-pointer table and page directory. Everything the kernel
executes, reads or writes — its code in the top 2 GiB, its stack, the direct map,
the heap — is therefore present and identical in every address space, which is what
makes it legal to load `%cr3` anywhere in the kernel, including in the middle of the
scheduler. The low half is empty because the kernel keeps nothing down there
(`specs/higher-half.md`); before the move it copied the kernel's own low page
directory, which held the identity map the kernel used to run from.

The virtual addresses of the window do not change between processes. Two processes
use the same `0x0040_0000` and reach different physical memory; that is the whole
mechanism, and it is why the loader can no longer write into "the" page table.

## 4. Requirements

### 4.1 Address spaces

S1. Each process MUST have its own top-level page table, and switching to a process
MUST load `%cr3` with it. Two processes MUST NOT run with the same table.

S2. A process's address space MUST contain every kernel mapping the kernel's own
tables contain, with the same permissions, and MUST NOT inherit any low mapping from
the kernel. A kernel that switches `%cr3` and then touches an address it did not map
has faulted in ring 0 through no fault of a program; a process that inherits a
kernel low mapping could read memory that is not its own.

S3. The user window MUST be private: no physical frame in one process's window MAY
also appear in another process's window.

S4. A process's window MUST contain only its own segments and its own stack. Frames
allocated for another process MUST NOT be reachable from it.

S5. A program MUST NOT observe another program's writes through any virtual
address, including one it does not own. This is S3 restated as an observation,
because a page table that is correct in the abstract and shared in practice looks
identical until two programs write to it.

S6. Every user pointer validation MUST walk the address space that is loaded, not
the kernel's. A pointer that is valid in one process and unmapped in another must
produce `-EFAULT` in the second.

### 4.2 Kernel stacks

S7. Each process MUST have its own kernel stack, and it MUST be the stack used by
both paths into the kernel from ring 3: an interrupt, and a syscall. `TSS.rsp0` and
the syscall entry stack MUST both point at the running process's stack, and MUST be
updated on every switch.

S8. A process's kernel stack MUST be 16-byte aligned at the point the compiled
handler is called, and large enough for the handler's own frames.

### 4.3 Scheduling

S9. The scheduler MUST take the CPU away from a running process at the timer tick,
without the process's cooperation. A process that loops forever MUST NOT prevent
another from running. The self test MUST prove this with a process that does
nothing but spin. The tick is not a heartbeat: the timer is one-shot and armed to
the quantum when a context is entered, and a CPU that is not running a context
arms nothing (`specs/tickless.md` T10, T11). Preemption survives that change
because the arm happens on the way into the context, not on a period.

S10. The policy MUST be round-robin over ready processes in pid order: every ready
process MUST run within one turn of the others, and no process MAY be skipped
indefinitely.

S11. A process MUST resume exactly where it was interrupted, with its registers and
its flags unchanged, and in its own address space.

S12. The scheduler MUST NOT switch while no process is running. Kernel bring-up is
not a task, and a tick that arrives before the scheduler starts MUST be an ordinary
tick. Arming the scheduler MUST happen with interrupts disabled, so no tick can see
a process marked running whose address space is not yet the loaded one.

S13. `proc_getpid` MUST return the pid of the calling process, and that pid MUST be
unique among live processes.

S14. `proc_exit` MUST end only the calling process. The others MUST continue, and
their own results MUST be unaffected.

S15. A fault taken at ring 3 MUST end only the process that took it. The fault MUST
be reported with the pid, and the kernel MUST keep running.

S16. When the last process ends, control MUST return to the kernel code that started
the scheduler, with each process's final status available there.

### 4.4 Lifecycle

S17. A process is created with a fabricated interrupt frame on its own kernel stack,
so its first entry to ring 3 returns through the same path as a preemption. There
MUST NOT be a second, separate way to enter a process.

S18. A process MUST NOT be reaped while the CPU is still using its kernel stack. A
dead process MAY therefore stay in the table until a later scheduling decision, and
the test MUST NOT be able to tell the difference except by the frame count.

S19. Every frame a process holds — its window, its page tables, its stack — MUST be
returned when it is reaped. The free frame count MUST return to what it was before
the first process was created.

## 5. Model

A process is one of four states:

| State | Meaning |
|---|---|
| `Free` | the slot is unused |
| `Ready` | runnable, waiting for the CPU |
| `Running` | the process the CPU is in (exactly one, or none) |
| `Dead` | ended, waiting to be reaped |

The scheduler keeps no queue: `Ready` and `Dead` slots are scanned in pid order on
every decision. With a table this size that is cheaper than maintaining an index,
and it makes "every ready process runs within one turn" true by construction
instead of by invariant.

## 6. Verification

Three processes run the same image and one runs the rogue image:

- `user/init.asm` (×3) — writes its pid into its own data page, spins long enough
  to be preempted, reads the page back and fails if it is not still its own pid.
  That is S5: with a shared window the read returns another process's pid. It also
  repeats the checks from `user-mode.md` (`.bss`, writable data, `-ENOSYS`,
  `-EFAULT`, register preservation, flags) because those must still hold when the
  page tables are not the kernel's.
- `user/rogue.asm` (×1) — executes `cli` and must be killed by the CPU alone, while
  the other processes keep running.

| Marker | Proves |
|---|---|
| `sched: kernel stack arena at` | S7 |
| `sched: pid N: page 0x400000 -> 0x… execute` | S3, S4 |
| `sched: process N created in slot S` | S17 |
| `sched: pid N: kernel stack …, address space …, window …` | S1, S2, S8 |
| `sched: 3 of 3 test processes created` | S1 |
| `[ofs-user pid N] hello from ring 3` | the transition still works |
| `[ofs-user pid N] data page is still mine after preemption` | S5, S13 |
| `[ofs-user pid N] attempting a privileged instruction` | S15 |
| `sched: pid N faulted, vector 13` | S15 |
| `sched: pid N exited with status 0` | S14 |
| `sched: 4 outcomes` | S16 |
| `sched: N switches, M of them on the timer` | S9, S11 |
| `sched: frames returned, N free` | S19 |
| `sched self test passed` | all of the above together |

The isolation marker is the one that cannot be faked by bookkeeping: it is a
program reading its own memory after another program has run on the same CPU at the
same virtual address.

### 6.1 How each was verified

Each assertion was checked by breaking the thing it asserts and confirming the boot
test fails:

| Broken on purpose | Observed |
|---|---|
| Every process's data page mapped to one shared frame | the three `data page is still mine` markers fail; the program exits with status 9 |
| `on_tick` never returns another frame | `3 switches, 0 of them on the timer`, then `the timer never preempted a running process` |
| `reap` keeps the address space | `the scheduler leaked frames` |
| Every process given slot 0's kernel stack | the kernel itself page-faults: the processes overwrite each other's saved frames |

A test that cannot fail is not a test, so none of these are recorded as "passed"
without the run that shows them failing.

## 7. Deliberate limitations

- No `fork`, no `exec`: a process is created by the kernel from a static image.
  `proc_fork` and `proc_wait` are implemented in
  [`process-lifecycle.md`](process-lifecycle.md), and replacing a process's image
  in [`exec.md`](exec.md).
- The kernel stack arena is one 2 MiB frame divided into fixed slots, so a process
  slot's stack is reused rather than returned. S19 is about the window and page
  tables; the arena is freed when the last process is gone.
- One CPU. Nothing here is preemption-safe against a second one, and nothing here
  pretends otherwise.
