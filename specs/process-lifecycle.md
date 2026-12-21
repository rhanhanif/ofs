# Process lifecycle: fork, wait, and blocking

Status: normative for phase P1.

## 1. Scope

The second process created by a *program* rather than by the kernel, the copy of
its memory, and the wait that lets a parent collect what the child reported. It
adds `proc_fork` and `proc_wait` to the core table, and with them the first way a
process can stop running without ending: it can give up the CPU and be resumed
later, inside the same syscall.

Out of scope: threads, priorities, signals, resource limits, file descriptors,
and waiting for anything other than a child process. Replacing a process's image
is [`exec.md`](exec.md), and what a fork does to the *frames* — sharing them until
one side writes — is [`cow.md`](cow.md).

## 2. Why this exists

[`scheduler.md`](scheduler.md) made processes isolated from each other and
preemptible. Both were necessary, and neither lets a program start another one:
every process in that slice was created by the kernel from a static image, and a
process could only leave the CPU by ending.

`fork` is the opposite of a static image in a useful way. It asks the kernel to
copy a *running* program, which no loader can do: the state to copy is in the
registers and on the stack, not in a file. That makes it the first operation that
has to treat a process's in-flight state as the thing being duplicated, and the
first that has to block — a parent that waits for a child has nothing to do until
the child is done, and a kernel that spins instead of switching has invented a
way to waste the machine.

## 3. Model

A process is now one of six states:

| State | Meaning |
|---|---|
| `Free` | the slot is unused |
| `Ready` | runnable, waiting for the CPU |
| `Running` | the process the CPU is in (exactly one, or none) |
| `Waiting` | blocked in `proc_wait`, waiting for a child to end |
| `Dead` | ended, still executing the kernel's exit path |
| `Zombie` | ended, frames returned, status waiting to be collected |

The three new ones are not decoration. `Dead` is the state a process is in while
the scheduler still has to switch away from its stack; `Zombie` is what is left
after that, holding only a pid and a status. A `Ready` process is not a `Zombie`,
because a zombie must never be scheduled again.

Every process records `parent`, the pid of the process that forked it, or `0`
when the kernel created it.

## 4. Requirements

### 4.1 Fork

L1. `proc_fork` MUST return the child's pid in the parent and `0` in the child,
and those MUST be the only observable difference at the point of return.

L2. The child's user window MUST hold what the parent's held: every byte the
parent could read at a window address MUST be readable by the child at the same
address, with the same permissions. The two windows MAY be the same frames, mapped
read-only in both (`cow.md` C1).

L3. No page of the child's window MAY be writable by both processes, and no write
either side makes MAY be visible to the other. A page both may write is a page the
fork failed to separate; the separation happens on the first write, by copying it
(`cow.md` C3, C4).

L4. The child's user registers and flags at its first instruction MUST equal the
parent's at the instruction after the `syscall`, except `%rax`. In particular its
instruction pointer is the instruction after the `syscall` and its stack pointer is
the parent's.

L5. The child MUST have its own kernel stack and its own address space, and its
first entry to ring 3 MUST go through the same interrupt-return path as every other
process (`scheduler.md` S17). There MUST NOT be a second way into a user program.

L6. A write either side makes after the fork MUST NOT be visible to the other
side, through any address.

L7. `proc_fork` MUST fail with `-ENOMEM` rather than half-create a process. Every
frame allocated before the failure MUST be returned.

L7a. The child MUST inherit a copy of the parent's open-file table: the same
entries, and each offset the parent's at the moment of the fork. A write either
process makes through its own handle MUST be visible to the other, because the body
is shared, and the offsets MUST NOT be (`specs/ramfs.md` F7).

### 4.2 Wait

L8. `proc_wait(pid, status, flags)` MUST NOT return until the process named by
`pid` has ended. `pid == 0` means any child.

L9. On success it MUST return the ended child's pid and, when `status` is not
null, write the child's status there. `status` is validated like any other user
pointer and the call MUST fail with `-EFAULT` when it is not writable.

L10. A process that waits for a child that has not ended MUST give up the CPU, and
MUST be resumed when that child ends. A wait that spins is not a wait
(`scheduler.md` S9).

L11. A child that ends before its parent waits for it MUST remain collectable:
its pid and status MUST survive until the parent collects them. Its frames MUST
be returned immediately, so `scheduler.md` S19 still holds at the moment the
process ends.

L12. A pid MUST NOT be reused while it can still be collected.

L13. Waiting for a pid that is neither a live nor a collectable child of the caller
MUST fail with `-ECHILD`.

L14. When a parent ends, its children MUST NOT be left holding slots that only
that parent could have freed: collectable children are freed, live ones are
reparented to the kernel.

L15. Flags other than `0` MUST be rejected with `-EINVAL`. A negative `pid` is
reserved and MUST be rejected the same way.

### 4.3 The kernel stack of a blocked process

L16. A process that blocks inside a syscall MUST be resumed at the instruction
after the call that blocked it, with its kernel stack unchanged. It MUST NOT be
resumed through an interrupt frame it never took.

L17. A process that blocks MUST have its user stack pointer preserved across the
block. No global may hold a value that only one process at a time can own: two
processes in syscalls at once is now possible, and a single saved stack pointer
would let the second overwrite the first.

L18. Every switch, whether it resumes an interrupt frame or a blocked syscall,
MUST run with interrupts disabled and MUST load the destination's address space
before it uses the destination's stack.

## 5. Status encoding

`proc_exit` takes an `int status`, and `proc_wait` writes the child's status as a
32-bit word:

| Value | Meaning |
|---|---|
| `0x0000_0000 .. 0x7FFF_FFFF` | the value `proc_exit` was called with, truncated to 32 bits |
| `0x8000_0000 + vector` | the process was killed by CPU exception `vector` |

The high bit is clear for a process that chose to end, which is what lets a
reader tell "the program said 3" from "the program executed a privileged
instruction and the CPU stopped it at vector 13".

## 6. Verification

One process runs `user/fork.asm`:

- it writes a marker into its data page, forks, and in each side checks what it
  may see:
  - both sides see the marker written *before* the fork;
  - the parent's value is unchanged after the child overwrites its own copy;
  - the child's value is its own after the parent wrote its own;
- the child moves off the stack the parent left it on, so the two stack pointers
  differ and the kernel cannot confuse them (`L17`);
- the child spins for several timer ticks and then exits with status `0x42`, so the
  parent's wait cannot return before the child has ended without the parent having
  blocked first;
- the parent records `%rsp`, waits, requires the same `%rsp` back, checks the pid
  and the status, waits again and requires `-ECHILD`, and exits 0.

Every check exits with its own status, so a failure says which one it was and the
kernel's `fork_self_test` panic prints it:

| Status | Check |
|---|---|
| `0x41` | `fork` returned the parent's own pid |
| `0x51` | the two sides disagree about memory |
| `0x52` | the wait returned the wrong pid |
| `0x53` | the wait returned the wrong status |
| `0x54` | a second wait did not return `-ECHILD` |
| `0x55` | the child did not find the pre-fork copy intact |
| `0x56` | the parent resumed on a different stack |

| Marker | Proves |
|---|---|
| `sched: pid N forked: pid N in slot …, code N page(s), data N page(s), stack N page(s)` | L2, L5 |
| `sched: pid N shares N frame(s) with pid N` | L2, L3 (`cow.md` C1) |
| `sched: cow: page 0x… copied for pid N` | L3, L6 (`cow.md` C4) |
| `[ofs-user pid N] child says the copy is a copy` | L2, L4, L6, L17 |
| `sched: pid N blocked in proc_wait for pid N` | L10 |
| `sched: pid N is collectable by pid N` | L11, L12 |
| `[ofs-user pid N] wait returned the child's pid and status` | L6, L8, L9, L10, L13, L17 |
| `sched: N fork(s), N block(s)` | L10 |
| `sched: pid N exited with status 66` | L5, L8, L9, §5 |
| `sched: fork and wait self test passed` | all of the above together |

The kernel side asserts what a program cannot: every frame in the child's window is
also the parent's and marked read-only in both (`L3`), the fork took no frame but
the new space's tables (`L2`, `cow.md` C2), the parent blocked at least once
(`L10`), both processes reported one non-faulting outcome (`L1`), and the frame
count is back to where it was before the fork (`L7`, `L11`, `scheduler.md` S19).

### 6.1 How each was verified

Each assertion is checked by breaking the thing it asserts and confirming the boot
test fails. Every row below was produced by a run of `scripts/test-boot.sh` with
the break in place; the "seen" column is the actual result, not the intended one.

| Broken on purpose | Seen |
|---|---|
| `clone_space` copies the parent's private pages instead of sharing them | `PANIC: fork took a frame that is not a page table` — the fork's own `L3` assertion, since a copied page is a frame the fork did not have before |
| the child is entered as a kernel continuation (`Resume::Kernel`) instead of its frame | `exception 14 (page fault) error 0x10 rip 0x0` in ring 0, then `PANIC: unhandled cpu exception`; exit 63 |
| `proc_wait` returns `-EAGAIN` instead of blocking | `sched: 1 fork(s), 0 block(s)`; the parent exits `0x52` (`STATUS_WAIT_PID`) and the test panics on the failed check |
| a zombie is freed at once instead of retained (`parent == 0` branch widened to `true`) | the parent's wait sees no such child, exits `0x52`, and `sched: pid N is collectable` never appears |
| the stub keeps the user `%rsp` in the global and restores from it | with the child on the parent's original stack pointer the run *passed*: the two stack pages are copies at the same addresses, so the wrong value is still a valid stack. After the child moves to `rsp - 0x800` the break is caught — the parent exits `0x56` (`STATUS_STACK`) |

The last row is worth keeping. The first version of the stack check compared the
parent's `%rsp` before and after its wait, and it could not fail: a global holding
the child's saved stack pointer restores an address that is mapped and valid in the
parent, because the parent's stack page is a copy at the same address. A test that
only exercises the same value on both sides proves nothing about which side owns
it. The check is only meaningful once the two processes disagree about where their
stack is.

## 7. Deliberate limitations

- A fork is cheap but not free: it takes the new space's three tables and one
  page table per slot that has pages, and nothing else (`cow.md` C2). The pages
  themselves are shared until one side writes.
- What the child sees of the *frames* is decided per page and per write, not per
  range: there is no `mprotect`, no `mmap`, and no way for a program to ask for a
  page to be shared or private (see `cow.md` §6).
- No `exec` here, so a forked child runs the same image as its parent until it
  calls `proc_exec` ([`exec.md`](exec.md)).
- One child at a time can be waited for by pid; there is no `wait4` with options
  beyond `flags == 0`.
- A blocked process holds its kernel stack from the arena for as long as it
  blocks. With one slot per table entry that is bounded by `MAX_PROCESSES`, and
  the arena is 2 MiB for 8 slots of 256 KiB.
