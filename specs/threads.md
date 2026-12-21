# Threads

Status: normative for phase P1.

## 1. Scope

A thread is a second execution context inside one process. This document is about
what that means for the kernel: what a thread shares, what it owns, how it starts
and how it ends. Out of scope: thread-local storage, a join primitive, `pthread`
semantics, signals, priorities, real affinity across more than one CPU, and
`fork`/`exec` from a thread — §6 says why each of those is a different slice.

## 2. Why this exists

The scheduler's table has been a process table for four slices, and every one of
them assumed that a slot with an address space is the only kind of thing that can
run. That assumption is about to be tested by two much larger pieces of work: SMP
puts a second CPU in front of the same table, and Plasma starts threads before it
draws anything. A kernel that discovers the difference between "can run" and "owns
a pid" while also learning about per-CPU data is a kernel with two unknowns in one
debug.

So this slice is deliberately small and deliberately early: the switch learns that
the thing it resumes owns a stack but not necessarily an address space, and the
whole table gains a `group` that says who owns what. Nothing here needs a second
CPU to be correct, and everything here is what a second CPU will build on.

## 3. Model

The process table stays one table. A slot is a *context*: it can run, be preempted,
block and be resumed. A slot also has a `group`, the slot of the process that owns
the address space, the handles and the pid. For a process, `group` is the slot
itself; for a thread, it is the slot of whoever created it.

That gives one table, one round-robin scan and one switch, and it makes the
differences explicit rather than structural:

| Owned by the thread | Owned by the process |
|---|---|
| saved context, kernel stack, `tid` | address space, `pid`, open handles, parent, exit status |

The leader is the thread that created the others. When it ends, the process ends,
and every other thread in it dies with it. A thread that is not the leader can end
on its own and the process goes on. There is no join in this slice: a thread that
wants another to be done watches memory, which is what the test does.

Identifiers come from one counter, so a live context never shares an id with
another. A process's pid is its leader's tid — not a second number that could
disagree with it.

## 4. Requirements

### 4.1 A thread is a context in a process

T1. A thread MUST share its process's address space: the code, the data, the heap
    and the stack window are the same mappings, and a write from one thread MUST be
    visible to the others without a call.

T2. A thread MUST share its process's handle table, including each handle's
    position: a handle opened before the thread was created MUST be usable by the
    thread under the same number, and a byte a thread reads MUST advance the
    position the process sees.

T3. `proc_getpid` in a thread MUST return the process's pid, not the thread's tid.
    A thread is not a process.

### 4.2 Creating and ending

T4. `thread_create(struct thread_req *req)` (syscall `0x0020`) MUST create a
    thread in the caller's process and return its tid. `thread_req` MUST be four
    `u64`s: `entry`, `stack`, `argument`, `flags`.

T5. `thread_create` MUST refuse, creating nothing: `flags` that are not zero, an
    `entry` outside the process's code window, or a `stack` outside the stack
    window or not 16-byte aligned (`-EINVAL`); a `req` the caller may not read
    (`-EFAULT`); no free slot (`-ENOMEM`).

T6. The new thread MUST start with every general register zero except `%rsp`, which
    MUST be `stack`, and `%rdi`, which MUST be `argument` — the convention `exec`
    uses, so that a new context has exactly one documented register file.

T7. Each thread MUST have its own kernel stack. A syscall in one thread MUST NOT
    overwrite the saved frame of another.

T8. `thread_exit(int code)` (syscall `0x0021`) MUST end only the calling thread and
    MUST NOT return. The process MUST go on, with its pid, its handles and its
    address space unchanged.

T9. A process MUST end when its last thread ends. The leader ending MUST end every
    other thread in the process, whether they are ready, running or blocked.

T10. A fault in any thread MUST end the whole process, and the process's recorded
     outcome MUST be the faulting vector (`specs/scheduler.md` S15).

T11. A thread MUST NOT `fork` or `exec`: both MUST return `-EINVAL`. `exec` would
     replace an address space two contexts are standing in, and `fork` would copy
     one; both are decisions for the slice that has thread groups of its own.

### 4.3 Scheduling

T12. Threads MUST be scheduled exactly as processes are: round-robin over the
     table, on the timer tick, with the same preemption budget.

T13. `thread_yield()` (syscall `0x0022`) MUST return `0`, and if another context is
     ready it MUST switch to it before returning. The count of yields that switched
     MUST be countable, because a yield that returns immediately is
     indistinguishable from a working one from ring 3.

T14. A block is per thread, not per process: a thread waiting for input, a child or
     a pipe MUST NOT stop the process's other threads from running.

T15. `thread_setaffinity(tid, u64 mask)` (syscall `0x0023`) on one CPU MUST return
     `0` when `tid` names a thread of the caller's process and `mask` has bit 0 set.
     It MUST return `-EINVAL` for a mask without bit 0 and `-ESRCH` for a tid that
     is not a thread of the caller's process. With one CPU it stores nothing; the
     requirement exists so that the call has a defined answer before there is a
     second CPU to make it mean something.

### 4.4 What the rest of the kernel sees

T16. `proc_list` MUST report processes, not threads: one record per group, carrying
     the group's pid and the state of the process — running if any of its threads is
     running.

T17. `ps` MUST therefore show a process once, however many threads it has: the test
     checks it with two contexts in the table and reads one row.

T18. The kernel MUST count threads created, threads ended, yields and yields that
     switched, and print them, so that a run can be compared with what a program
     claims happened.

## 5. Verification

| Marker | Proves |
|---|---|
| `thread: every create that could not be honoured was refused` | T5 |
| `thread: the new context started at its entry with its argument` | T6 |
| `thread: the thread found the main thread's memory` | T1 |
| `thread: the thread read the handle the main thread opened` | T2 |
| `thread: the thread was told the process's pid` | T3 |
| `thread: fork and exec are refused in a thread` | T11 |
| `thread: yield returned zero` | T13 |
| `thread: a thread ended and the process kept running` | T8, T9 |
| `thread: ps showed one process with two threads` | T16, T17 |
| `thread: affinity was accepted, and a zero mask and a stranger's tid refused` | T15 |
| `thread: the process is still alive with one thread left` | T9 |
| `thread: ps showed the process running while the main thread waited` | T14, T16 |
| `thread: a fault in a thread ends its process` | T10 |
| `[ofs-kernel] sched: pid N faulted, vector 6` | T10 |
| `[ofs-kernel] sched: pid N now has M thread(s)` | T4, T6 |
| `[ofs-kernel] sched: N thread(s) created, N ended, K yield(s), K switched` | T8, T13, T18 |
| `[ofs-kernel] thread self test passed` | all of the above |

Two of these are absences, and they are the only two claims in this slice a log can
prove by not saying something:

| Absent line | Proves |
|---|---|
| `thread: the spinner survived the leader` | T9 |
| `thread: the process survived a fault in its thread` | T10 |

The first is the hard half of T9. The last thread the test creates spins forever, and
the leader then exits; if the exit did not end that thread, it would run on and print.
The second is the same shape for T10: the process whose thread executes an invalid
instruction would print that it survived if the fault ended only the thread. A timeout
would prove the same fact sixty seconds later and would not say which fact it was.

### 5.1 How each was verified

Each claim was checked by breaking the thing it asserts, building, booting, and
reading what the run said. The breaks below are in the order they were made; the
text is what the failing run printed, not what was expected of it.

| Broken | Requirement | What the run said |
|---|---|---|
| the new context is given an address space of its own | T1 | `PANIC: the thread test leaked frames`, exit 1 |
| `handles()` returns the calling context's table instead of the group's | T2 | `FAIL thread: the thread read the handle the main thread opened`; `fail the thread counters line: [sched: 2 thread(s) created, 2 ended, 0 yield(s), 0 switched]` |
| `current_pid` returns the context's own `pid` | T3 | `FAIL thread: the thread was told the process's pid` |
| the argument is not loaded into `%rdi` | T6 | `FAIL thread: the new context started at its entry with its argument` |
| a thread is given its leader's kernel stack | T7 | `PANIC: unhandled cpu exception` |
| `thread_exit` in a thread ends the process | T8 | `FAIL thread: a thread ended and the process kept running` |
| the leader's exit leaves the other contexts in the table | T9 | `FAIL thread: the spinner survived the leader (present, and it must not be)` |
| a fault in a thread ends only that thread | T10 | `FAIL thread: the process survived a fault in its thread (present, and it must not be)`; `PANIC: the thread test reported a failed check` |
| a thread may `fork` | T11 | `FAIL thread: fork and exec are refused in a thread`; `fail the thread counters line: [sched: 8 thread(s) created, 8 ended, 0 yield(s), 0 switched]` |
| `next_ready` skips contexts that have no `pid` | T12 | `FAIL thread: the new context started at its entry with its argument` |
| `thread_yield` returns without switching | T13 | `fail the thread counters line: [sched: 5 thread(s) created, 5 ended, 0 yield(s), 0 switched]`; `PANIC: a yield returned without switching to a ready context` |
| `thread_setaffinity` accepts a mask without CPU 0 and any tid | T15 | `FAIL thread: affinity was accepted, and a zero mask and a stranger's tid refused` |
| `proc_list` reports a record per context, not per process | T16 | `FAIL thread: ps showed one process with two threads` |
| the record's state ignores the group's running threads | T16 | `FAIL thread: ps showed the process running while the main thread waited` |
| `thread_create` accepts flags that are not zero | T5 | `FAIL thread: every create that could not be honoured was refused` |
| `thread_create` accepts an entry outside the code window | T5 | same marker |
| `thread_create` accepts a stack that is not 16-byte aligned | T5 | same marker |
| `thread_create` accepts a stack past the top of the window | T5 | `PANIC: the thread tests did not report two clean exits and one fault`, with the process's exit status naming the range check |
| `thread_create` reads a request the caller cannot read | T5 | same marker |

T4 and T18 are counts, not claims about behaviour: the `tid` a create returns is the
number the next create is given, and the kernel's four counters are asserted directly
in `thread_self_test`. Breaking the counter (not incrementing on a thread's exit) is
the T8 break above, which the counters line names.

Not every break is a proof of a separate thing: the four `thread_create` refusals all
fail through the same marker, because the test's claim is "every create that could not
be honoured was refused" and its evidence is that no extra thread exists. That is one
claim with four causes, and breaking any one of them makes the process exit with a
status that names the field. The count in the next line of the log -- five created,
five ended -- is what turns "refused" into "created nothing".

## 6. Deliberate limitations

- No `thread_join`, no thread can collect another's exit status: a status passed to
  `thread_exit` is kept on the thread's outcome and never read. Waiting for a thread
  is done by watching memory the thread writes, which is what the test does.
- No TLS, no `%fs` base per thread, and no `pthread` ABI. Those belong to the slice
  that makes a libc run on this, not to the one that makes the switch understand a
  second context.
- No cancel, no signals: a thread ends when it says so, when its process ends, or
  when it faults.
- `thread_setaffinity` accepts and stores nothing: with one CPU there is nothing to
  migrate to, and pretending otherwise would be a second kind of lie.
- A thread that is not the leader cannot `fork` or `exec`. A `fork` from a thread
  would have to copy the address space of a group that is still running in another
  context, and an `exec` would pull the memory out from under it.
- Threads and processes share the eight slots of the table and the ids of one
  counter: a program with six threads leaves room for two processes, and `ps` is the
  honest answer to "what is in the table".
- The kernel stack is 256 KiB per context from a shared arena, allocated for every
  slot whether it is a process or a thread: thread stacks in ring 3 are the caller's
  to place inside the stack window.
