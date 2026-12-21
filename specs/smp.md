# Four CPUs, one kernel lock

Status: normative for phase P1.

## 1. Scope

Everything the machine already does, on every CPU it has: wake the application
processors, give each one its own kernel stack, TSS, IST stacks, local APIC and
timer, and serialise the kernel's shared state behind one lock so four processes
can run at once.

Out of scope: fine-grained locks, per-CPU run queues, work stealing, NUMA,
hotplug, x2APIC, frequency scaling, and preemption *inside* the kernel. §6 says
why each of those is a later slice and not an omission.

## 2. Why this exists

Every slice so far was built on a lie that cost nothing while the machine had one
CPU: that `static mut` is safe, that "the current process" is a single thing, that
a read-modify-write of a frame bitmap cannot interleave with itself. The hardware
this kernel is meant to run on is a 2013 laptop with two or four cores, and Plasma
starts threads before it draws a single frame. One CPU means the desktop is
allowed exactly one core of the machine it is running on, and every second the
boot test spends proving preemption is a second of one core pretending to be a
scheduler.

There is a second, less obvious reason. A kernel that has never been run
concurrently has never had to say which of its invariants are *global* and which
are merely "true while nothing else runs". Deciding that now — with four cheap
QEMU vCPUs and a test that would hang or corrupt without the answer — is much
cheaper than discovering it when a driver's interrupt handler is the second
writer.

## 3. Model

### 3.1 A CPU is a block of state and a number

CPU 0 is the boot processor; every other CPU is an application processor and is
started by CPU 0. Each CPU has one `PerCpu` block, allocated statically, holding
what must be true of *this* CPU and nothing else:

| Field | Why it cannot be global |
|---|---|
| `index` | the CPU's own number, 0-based, and the identity the scheduler uses |
| `apic_id` | what the MADT calls it; INIT-SIPI addresses by this |
| `kernel_rsp` | the stack `syscall` switches to; one per CPU or two CPUs share a stack |
| `user_rsp` | the ring-3 stack pointer of the syscall in flight on this CPU |
| `current` | the context running here, which is not "the" current context |
| `idle` | the frame this CPU returns to when it has nothing to run |
| `lock_depth` | how many times this CPU has taken the kernel lock |

The block is found through `%gs`, whose base the kernel sets once per CPU
(`IA32_GS_BASE`). Kernel code writes `%gs:offset` and never has to ask which CPU
it is on; a user program cannot change the base, because nothing enables
`CR4.FSGSBASE` and there is no `arch_prctl`.

### 3.2 One lock, taken at the door

Every entry into the kernel — `syscall`, an interrupt, an exception — takes
`KERNEL_LOCK` and every exit from it releases. Ring 3 runs on as many CPUs as the
machine has; ring 0 runs on one at a time. That is a big kernel lock, chosen on
purpose:

- every subsystem in the kernel is already written as if nothing else could run,
  so the lock makes that assumption *true* rather than rewriting the scheduler,
  the allocator, the heap and the console at the same time as bringing up APs;
- the boundaries of the lock are the map for splitting it later, because the code
  that must not run twice is exactly the code inside it;
- the cost is a syscall serialised against another syscall on another CPU, which
  is invisible next to a desktop workload that spends its time in ring 3 — and a
  desktop that wants parallel syscalls is a P2 problem with a profiler on it.

The lock is a ticket spinlock: a CPU takes a number and waits for its turn, so no
CPU can starve another. Waiting spins with `pause`, which is what the instruction
exists for on a machine whose other CPU is about to release a cache line.

Interrupts are already off inside the kernel (`specs/interrupts.md` R9: interrupt
gates and `syscall`'s `FMASK`), so the lock never has to disable them and cannot
be interrupted while it holds them.

The lock survives a context switch. A process that blocks inside a syscall
switches away while holding the lock, and the process that resumes continues
inside the same critical section and releases it at its own syscall exit. The
counter that says "this CPU holds it" moves with the CPU, not with the process,
which is why it lives in the per-CPU block.

A nested entry on the same CPU — a fault while the kernel is holding the lock —
must not deadlock against itself. The lock records its owner (`index`), and a
take by the owning CPU increments `lock_depth` instead of spinning; release
decrements and only the last leave actually unlocks. A fault at CPL 0 still
panics, so the depth only ever unwinds.

### 3.3 The boot CPU wakes the others

The MADT already counts the CPUs; it must also record their APIC IDs, in the
order the firmware listed them, so CPU `n` is the `n`th enabled entry — the same
numbering every other table uses.

Starting an AP is the architectural dance and nothing else:

1. copy the real-mode trampoline (one 4 KiB page, position-independent, below
   1 MiB and above the last thing the BIOS wrote) and remember its physical
   address;
2. send `INIT`, wait 10 ms, send `SIPI` with the trampoline's page number, wait
   200 µs, send `SIPI` again;
3. wait for the AP to say it arrived, with a bounded wait that fails the boot
   rather than hanging it.

The trampoline does what a real-mode CPU can do: it enables protected mode,
enables PAE and long mode with the kernel's own page tables, loads a GDT, and
jumps to `ap_main` with the CPU's index in a register. It runs on a stack the
boot CPU reserved for that CPU, because an AP has no stack of its own until
someone gives it one.

`ap_main` is short and ordered: GDT (with this CPU's TSS), IDT (shared, because
it is the same table on every CPU), `%gs` base, local APIC, timer, then the kernel
lock, then the scheduler. Everything before the lock is state that belongs to this
CPU alone; the lock is taken before touching anything shared so that "online" is
a fact the other CPUs see atomically.

### 3.4 The scheduler admits one runner per context

The table is shared and the lock makes every read of it safe, but a context may
run on exactly one CPU. Two fields do that:

- `cpu` on every context: the CPU running it, or `NONE`;
- a per-CPU idle context, so every CPU always has something to return to and
  `hlt` is what an idle CPU does.

The selection is round robin from `start` to `end` around the table, skipping
anything `Running` on another CPU, and taking the first `Ready` context. A CPU
with nothing to run resumes its idle context, which halts until the next timer.
When a context becomes ready and all CPUs are idle, the timer is what notices —
an idle CPU wakes 100 times a second, which is a latency of at most 10 ms and
needs no IPI.

### 3.5 Ticks, time, and preemption are per CPU

Every CPU starts its own APIC timer with the same period; the tick counter is one
atomic, so `ticks()` still means "ticks since the timer started" and not "ticks
this CPU saw". A timer interrupt preempts the context running on *that* CPU, which
is the only context it can preempt.

## 4. Requirements

### 4.1 Per-CPU data

M1. The kernel MUST have one `PerCpu` block per CPU, indexed by a dense 0-based
    CPU number, and MUST reach the running CPU's block through `%gs` without a
    lookup table or a lock.

M2. `%gs` MUST point at the per-CPU block in the kernel, and the kernel MUST NOT
    rely on `swapgs`: user mode has no GS base of its own in this slice, so the
    base is set once and never changes.

M3. The syscall entry path MUST take the kernel stack and the user stack pointer
    from the per-CPU block. Two CPUs in `syscall` at once MUST NOT share either.

M4. The scheduler MUST record, per context, which CPU (if any) is running it, and
    MUST NOT run one context on two CPUs.

### 4.2 The kernel lock

M5. `syscall`, interrupts and exceptions MUST take one lock on entry and release
    it on exit; user mode MUST be able to run on all CPUs at once.

M6. The lock MUST be fair: a CPU that has taken a ticket MUST get the lock before
    a CPU that takes a ticket later.

M7. Taking the lock on the CPU that already holds it MUST increase a depth counter
    instead of spinning, and the last release MUST unlock.

M8. A context switch inside a critical section MUST NOT lose the fact that the
    CPU holds the lock: the owner is the CPU, not the process.

### 4.3 Starting the application processors

M9. The MADT's enabled processor entries MUST be recorded by APIC ID, in
    firmware order, and CPU `n` MUST be the `n`th entry.

M10. The boot CPU MUST start every other enumerated CPU with `INIT`, `SIPI`,
     `SIPI`, and MUST wait a bounded time for each, failing the boot with a
     message that names the CPU rather than hanging.

M11. The trampoline MUST be position-independent, fit one 4 KiB page, and run
     entirely below 1 MiB, and the boot CPU MUST be able to copy it anywhere it
     chooses.

M12. Each AP MUST get its own kernel stack, its own TSS and its own IST stacks
     before it takes an interrupt.

M13. An AP MUST NOT touch shared state until it has taken the kernel lock, and it
     MUST mark itself online inside that critical section.

### 4.4 Running on more than one CPU

M14. Every CPU MUST have an idle context and MUST `hlt` in it, so an idle CPU does
     not spin on a lock its sibling is holding.

M15. A timer interrupt MUST preempt only the context running on the CPU that took
     it, and MUST NOT change the context of another CPU.

M16. A context that blocks MUST give its CPU to another context, and a context
     that becomes ready MUST be picked up by some CPU within one tick.

M17. `time::ticks()` MUST be monotonic across CPUs and MUST NOT lose an increment
     to a concurrent one.

## 5. Verification

| Marker | Proves |
|---|---|
| `[ofs-kernel] smp: N cpu(s) enumerated, starting N-1` | M9 |
| `[ofs-kernel] smp: cpu N online, apic id N` | M10, M13 |
| `[ofs-kernel] smp: N cpu(s) online` | M10 |
| `[ofs-kernel] smp: lock: N take(s), N contended` | M5, M6 |
| `[ofs-kernel] smp: per-cpu: N stack(s), N tss, N ist set` | M1, M2, M12 |
| `[ofs-user pid N] data page is still mine after preemption` on all CPUs | M4, M15 |
| `[ofs-kernel] smp: N preemption(s) over N cpu(s)` | M15 |
| `[ofs-user pid N] smp: thread N wrote N byte(s)` (one line per thread) | M5, M6, M8 |
| `[ofs-kernel] smp: pipe held N byte(s), expected N` | M5, M6, M8 |
| `[ofs-kernel] smp self test passed` | all of the above |

The lock is proved by a test whose failure is a *number* and not a hang: one
process with four threads, each writing its own byte into one pipe, all four
running at once on four CPUs. The pipe's ring is shared kernel state with a
read-modify-write on `head`, so two CPUs inside `pipe_write` at the same time lose
or duplicate bytes. The reader counts each thread's byte and the total; with the
lock every count is exactly what was written, and without it the totals are short
or long. Nothing needs a new syscall, a new page, or a new kind of test: threads
already share a process, and a pipe is already the one object they share.

### 5.1 How each was verified

To be filled with the breaks and the runs, verbatim, as every previous slice did.

## 6. Deliberate limitations

- One lock. A syscall on one CPU serialises against a syscall on another. That is
  the price of correctness first, and the profiler that would argue with it comes
  with the drivers that need it.
- No preemption inside the kernel: the lock is held for the whole syscall, so
  kernel code cannot be interrupted by another CPU. A long syscall delays every
  other CPU, and the fix is a shorter syscall or a finer lock, in that order.
- No per-CPU run queues and no stealing. The table is small (`MAX_PROCESSES`), and
  a scan under the lock is cheaper than the bookkeeping that replaces it.
- No IPI for wakeups: a context that becomes ready waits for the next timer tick
  on an idle CPU. 10 ms is not a latency a desktop can feel, and an IPI is a
  second way to enter the kernel to get wrong.
- No `swapgs`, no user GS base, no `arch_prctl`. When user mode needs thread-local
  storage, `swapgs` arrives with it.
- No CPU hotplug, no x2APIC, no `MONITOR`/`MWAIT`, no idle governor. `hlt` is the
  idle state, and it is the right one for a 2013 laptop.
