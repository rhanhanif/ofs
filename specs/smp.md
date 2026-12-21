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
| `lock_depth` | how many times this CPU has taken the kernel lock; above zero is also who owns it |
| `idle_rsp` | the top of this CPU's idle stack, where the scheduler loop halts while it has nothing to run |
| `k_rsp`, `k_rbx`, `k_rbp`, `k_r12`–`k_r15` | the continuation the scheduler loop saves, so a context that ends returns to this CPU's own loop |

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

**The lock must not survive a context switch.** The obvious design — keep it and
let the process that resumes release it — wedges the machine: a shell blocked in
`tty_read` would hold the lock until a key arrives, and every other CPU would
spin at its next kernel entry forever. A blocked process is not in a critical
section; it is waiting. So the one place that switches contexts releases the lock
first and takes it again when the process is resumed, which is a condition
variable written with an atomic instead of a queue:

```
switch: lock.leave(); ofs_switch(...); lock.enter();
```

That is also what makes the depth counter correct: a process that ends inside a
syscall (`exit`) never returns, so the exit path releases the lock itself, and no
suspended context is ever holding it.

A nested entry on the same CPU — there is none today, because interrupts are off
inside the kernel and a CPL-0 fault panics — must not deadlock against itself
anyway. The lock has no owner field: the per-CPU block's `lock_depth` is the
ownership fact, because `%gs` names the CPU asking and a depth above zero means
this CPU holds it. A take by the owning CPU increments `lock_depth` instead of
spinning; release decrements and only the last leave actually unlocks. The depth
is what makes "take at entry, release at exit" safe to write as a plain pair of
calls.

### 3.3 The boot CPU wakes the others

The MADT already counts the CPUs; it must also record their APIC IDs, in the
order the firmware listed them, so CPU `n` is the `n`th enabled entry — the same
numbering every other table uses.

Starting an AP is the architectural dance and nothing else:

1. copy the real-mode trampoline (one 4 KiB page, position-independent, below
   1 MiB and above the last thing the BIOS wrote) and remember its physical
   address;
2. send `INIT`, wait 10 ms, send `SIPI` with the trampoline's page number, wait
   200 µs, and send `SIPI` again if the AP has not marked itself online;
3. wait for the AP to say it arrived, with a bounded wait that fails the boot
   with a message that names the CPU rather than hanging it.

The trampoline does what a real-mode CPU can do: it enables protected mode,
enables PAE and long mode with the kernel's own page tables, loads a GDT, and
jumps to `ap_main` with the CPU's index in `%rdi`. It runs on a stack the boot CPU
reserved for that CPU, because an AP has no stack of its own until someone gives
it one.

`ap_main` is short and ordered: GDT (with this CPU's TSS, IST stacks and `%gs`
base), IDT (shared, because it is the same table on every CPU), `syscall` MSRs,
local APIC and its timer, then the kernel lock, then the scheduler. Everything
before the lock is state that belongs to this CPU alone; the lock is taken before
touching anything shared so that "online" is a fact the other CPUs see atomically.

### 3.4 The scheduler admits one runner per context

The table is shared and the lock makes every read of it safe, but a context may
run on exactly one CPU. The `cpu` field on every context records the CPU running
it, or `NONE`; checking it and setting it happen under the lock, so a context is
never picked by two CPUs.

Every CPU runs its own scheduler loop around a per-CPU idle stack. The selection
is round robin from `start` to `end` around the table, skipping anything `Running`
on another CPU, and taking the first `Ready` context. A CPU with nothing to run
releases the lock and halts (`hlt`) on its idle stack with interrupts on; the next
timer wake returns it to the scan. Nothing is spinning on the lock while a CPU is
idle. When a context becomes ready and CPUs are idle, the timer is what notices —
an idle CPU wakes 100 times a second, which is a latency of at most 10 ms and
needs no IPI.

### 3.5 Ticks, time, and preemption are per CPU

Every CPU starts its own APIC timer with the same period and counts the timer
interrupts it took in its own counter. The global tick counter is advanced only by
CPU 0's timer, so `time::ticks()` still means "ticks since the timer started" at
100 Hz, is monotonic across CPUs, and has no concurrent read-modify-write. A timer
interrupt preempts the context running on *that* CPU, which is the only context it
can preempt.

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
    it on exit; user mode MUST be able to run on all CPUs at once. An interrupt
    taken from ring 3 MUST therefore find the lock free, and MUST say so when it
    does not: a release that never ran leaves the owning CPU believing it holds a
    lock no other CPU can take, every later entry on that CPU is a nested take that
    never blocks, and the damage surfaces thousands of dispatches later as a
    release at depth zero -- in a frame that names nothing. The dispatcher checks
    the depth before it takes the lock (after the take the answer is one by
    construction) and counts every interrupt that passed the check, so "the guard
    was reached" is a number in the summary rather than a branch nothing proves.

M6. The lock MUST be fair: a CPU that has taken a ticket MUST get the lock before
    a CPU that takes a ticket later.

M7. Taking the lock on the CPU that already holds it MUST increase a depth counter
    instead of spinning, and the last release MUST unlock.

M8. A context switch MUST release the lock before another context runs and take
    it again when the switched-away context is resumed, so a process blocked in a
    syscall never keeps another CPU out of the kernel. A context that ends inside
    a syscall MUST release the lock on its way out.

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

M14. Every CPU MUST have an idle stack of its own and MUST `hlt` on it with
     interrupts on while it has nothing to run, so an idle CPU does not spin on a
     lock its sibling is holding.

M15. A timer interrupt MUST preempt only the context running on the CPU that took
     it, and MUST NOT change the context of another CPU.

M16. A context that blocks MUST give its CPU to another context, and a context
     that becomes ready MUST be picked up by some CPU within one tick.

M17. `time::ticks()` MUST be monotonic across CPUs and MUST NOT lose an increment
     to a concurrent one. The clock is the TSC plus a per-CPU offset, so the rule
     this used to express ("only CPU 0 advances `TICKS`") is structural and has
     been deleted (`specs/tickless.md` T9). What the SMP test asserts about time is
     now the opposite of what it asserted while the timer was periodic: one twenty
     tick window costs the running CPU one deadline, and the idle CPUs take none.

## 5. Verification

| Marker | Proves |
|---|---|
| `[ofs-kernel] smp: 4 cpu(s) enumerated, starting 3` | M9 |
| `[ofs-kernel] smp: cpu N online, apic id N` (one line each, N = 1..3) | M9, M10, M13 |
| `[ofs-kernel] faulting address 0x0000000000070000` then `[ofs-kernel] recovering: skipping 3 bytes past the faulting instruction` | M11 (the low map's removal is probed, not assumed) |
| `[ofs-kernel] smp: trampoline 3874 byte(s) at 0x0000000000070000, low identity map removed` | M11 |
| `[ofs-kernel] smp: 4 cpu(s) online` | M10 |
| `[ofs-kernel] smp: per-cpu: 4 block(s), gs base ok, 3 ap stack(s), 4 tss, 4 ist set` | M1, M2, M12 |
| `[ofs-user pid 31] smp: counts 0x11 0x22 0x33 0x44 total 0x00c0 00c0 00c0 00c0 0300` | M5, M6, M8 |
| `[ofs-user pid 31] smp: every writer's byte arrived exactly as often as it was sent` | M5, M6, M8 |
| `[ofs-kernel] sched: pid 31 exited with status 0` | M5, M8 |
| `[ofs-kernel] smp: cpu N ran X context(s), took Y interrupt(s), timer Z tick(s), preempted P context(s), halted H time(s), apic id A` (one line per CPU, counts vary) | M4, M14, M15, M16, M17 |
| `[ofs-kernel] smp: P preemption(s) over C cpu(s)` | M15, M16 |
| `[ofs-kernel] smp: T lock take(s), K contended` | M5, M6 |
| `[ofs-kernel] smp: nested lock depth 3 -> 2 -> 1 -> 0, last release unlocked` | M7 |
| `[ofs-kernel] smp: N interrupt(s) from ring 3 found the kernel lock free on C cpu(s)` | M5, the leaked-release side: `N > 0` is the evidence that a ring-3 interrupt reached the guard at all, and the guard's own panic is the other direction |
| `[ofs-kernel] timer: 20 tick(s) of wall time, 1 timer interrupt(s) on cpu 0, 0 on 3 idle cpu(s)` | M17, as `specs/tickless.md` T14 leaves it |
| `[ofs-kernel] smp: timer(s) fired on 1 of 4 cpu(s) during the tick window, 3 with no deadline` | M17, from the other side |
| `[ofs-kernel] smp self test passed` | all of the above |

The lock is proved by a test whose failure is a *number* and not a hang: one
process with five contexts — four writers and a spinner — on four CPUs. Each of
the four writers writes twelve sixteen-byte blocks of its own byte into one pipe;
the spinner keeps a context ready so the timer preempts on more than one CPU while
the writers are running. The leader reads the pipe back while the other writers
are still writing, and counts each byte; with the lock every count is exactly what
was written.

The writers do not exit when their rounds are written. They spin in ring 3 on a
`release` flag, and so does the spinner, until the leader has held a *window* of
five ticks open; then all five contexts leave. The window is the difference between
a preemption assertion and a preemption accident. A tick only preempts when
another context is ready (`sched::on_tick` returns early otherwise), and a window
that closes as soon as the work is done is a few milliseconds long — usually zero
ticks on any CPU but the one that happens to be interrupted. That version passed
locally and failed a CI run with `smp: 1 preemption(s) over 1 cpu(s)`
(§5.3). The window is measured on the clock `clock_get` reports, so it is the same
five ticks on a fast machine and a slow one; the loop spins `pause` between
readings, because a clock read is a syscall and the kernel lock it takes is what
the four spinning writers are contending for.

Every wait in the program is bounded by the same clock: a wait that is still
waiting past the deadline ends the process with `STATUS_STUCK` (198). A test whose
failure mode is a hang cannot report anything, and this test has hung for real
reasons — a count that never arrived, and a leader that counted itself differently
from the threads (§5.3). With the deadline each of those becomes a line in the log
and a panicking kernel; the break row in §5.1 is the second of them.

The pipe's ring is shared kernel state with a read-modify-write on
`head`, `tail` and `count`, so two CPUs inside `pipe_write` at the same time lose
or duplicate bytes. Nothing needs a new syscall, a new page, or a new kind of
test: threads already share a process, and a pipe is already the one object they
share.

The byte counts check the pipe, not the lock: §5.1 records that removing the lock
from the ring update still produced exact totals in this test, because the
fourteen-instruction critical section is too narrow for this harness to overlap.
What the run *does* prove about the lock is in the counters and in the run that
leaves a CPU with nothing to take: every CPU must have taken interrupts, run a
context, halted, and ticked its timer, at least two CPUs must have preempted a
context, the lock must have been taken and contended, and no CPU may be left with
all the work. The self test then takes the lock twice more and checks the depth
falls 3 → 2 → 1 → 0 and the last release unlocks. Finally it compares a 20-tick
wall interval with CPU 0's own timer delta while all four timers fire.

### 5.1 How each was verified

Each assertion is checked by breaking the thing it asserts and confirming the boot
test fails, recorded with what the run said. A panic ends the run, so every marker
asserted after the one that broke is missing and shows up as a `FAIL` too; the
table lists the first test that noticed and the panic, not the markers that never
got a chance to print.

| Requirement | Break | The run said |
|---|---|---|
| M1 | `set_base` gives every CPU CPU 0's block | `PANIC: an application processor's %gs base is not its own block`; `FAIL 0 application processor online line(s), expected 3 for cpu 1..3`; exit 63 |
| M2 | drop `percpu::set_base` after the `%gs` selector reload in `gdt::init_for` | the same panic: loading the selector zeroed the base and the AP found CPU 0's block |
| M3 | the syscall stub loads one shared kernel stack top instead of the per-CPU one | `PANIC: unhandled cpu exception`; `FAIL 0 well-formed per-CPU line(s), expected 4`; exit 63 — two CPUs on one kernel stack fault |
| M4 | `prepare` records the CPU but the context keeps `NONE` | `PANIC: a timer preempted a context that is not on this CPU` |
| M4 | `pick_ready` treats a context another CPU left `Running` as ready | `PANIC: a context is already running on another CPU` |
| M5/M6 | the lock takes a ticket and never waits for it, and never serves one | `FAIL only 3 of 4 CPUs ran a context`, `PANIC: the timer never preempted a context while more than one CPU was online` |
| M5 | exception dispatch does not take the lock | interleaved console output, `PANIC: unhandled cpu exception` |
| M5/M6 | a contended take is not counted | `FAIL lock takes 3712, contended 0`, `PANIC: the kernel lock was never contended: no two CPUs met` |
| M5 | a take is not counted | `FAIL lock takes 0, contended 124`, `PANIC: the kernel lock was never taken` |
| M5/M6/M8 (bytes) | `pipe::write` updates the ring with the lock released | no difference: `ok [ofs-user pid 31] smp: counts 0x11 0x22 0x33 0x44 total 0x00c0 00c0 00c0 00c0 0300` and the whole test passes; see the notes |
| M6 (fairness) | a test-and-set lock instead of a ticket queue | no difference: full pass; see the notes |
| M7 | a nested take returns without incrementing the depth | `PANIC: releasing the kernel lock a CPU does not hold` |
| M5 (ring-3 guard) | `ofs_syscall_dispatch` returns to ring 3 without its `leave` | `[ofs-kernel] irq: vector 64 from ring 3 at kernel lock depth 6` and `PANIC: an interrupt from ring 3 found the kernel lock held`; `FAIL QEMU exit status 63`, exit 1 |
| M5 (ring-3 count) | the dispatcher counts no ring-3 entry | `PANIC: no interrupt was ever taken from ring 3: the guard proved nothing`; `FAIL no interrupt was ever taken from ring 3: the lock guard proved nothing`; `FAIL QEMU exit status 63`, exit 1 |
| M8 | `ofs_park_release` keeps the lock | `PANIC: a context entered the scheduler holding the kernel lock` |
| M9 | `start_aps` records APIC ID 0 for every AP | `PANIC: an application processor is not the APIC the MADT listed for it` |
| M10 | start none of the enumerated APs | `PANIC: not every CPU the firmware described came online` |
| M10 (second SIPI) | never send the second SIPI | no difference: full pass; the first SIPI always takes on QEMU |
| M11 | keep the low identity map after the trampoline | `PANIC: the low identity map survived the trampoline` |
| M12 (TSS) | every CPU's TSS descriptor points at CPU 0's TSS | `PANIC: unhandled cpu exception` during AP bring-up, before the `two CPUs share a TSS` check |
| M12 (IST) | every CPU's IST entries point at CPU 0's stacks | `PANIC: two CPUs share an IST stack` |
| M12 (AP stack) | every AP is given CPU 0's bring-up stack | `PANIC: releasing the kernel lock a CPU does not hold` and a second `PANIC:` line as one AP's stack write lands in another AP's block, before the stack check |
| M13 (console) | an AP calls `syscall::init()` (which prints) before taking the lock | no difference: full pass; see the notes |
| M13 (online) | mark online and print without taking the lock | `PANIC: releasing the kernel lock a CPU does not hold` (the unmatched release), `FAIL 2 application processor online line(s), expected 3 for cpu 1..3` |
| M14 | no CPU counts its halt | `PANIC: a CPU never halted while it had nothing to run` |
| M15 (preemption) | every CPU's preemption is credited to CPU 0 | `FAIL preemption totals: aggregate 8/1, per-CPU 8/1`, `PANIC: the timer only preempted on one CPU: preemption was not per CPU` |
| M15 (window) | `PREEMPT_WINDOW_MS` set to 0: the writers and the spinner leave as soon as the work is done | no difference in 3 of 3 local runs — the run is a race, and the race did not lose that day. The CI run that did lose it is the evidence (§5.3): `smp: 1 preemption(s) over 1 cpu(s)` with `PANIC: the timer only preempted on one CPU: preemption was not per CPU` |
| M15 (deadline) | the leader does not count its own round in `writers_done`, so the wait asks for a count that only three threads can produce | with `stuck_check` in place: `smp: a writer's bytes did not all arrive`, `pid 31 exited with status 198`, `PANIC: the smp test reported a failed check`, boot test exit 1. The same break without the deadline is the hang recorded in §5.3 |
| M15 (interrupts) | no CPU counts an interrupt | `PANIC: a CPU took no interrupt at all: its timer is not running` |
| M16 | an application processor never takes a context | `FAIL only 1 of 4 CPUs ran a context`, `PANIC: only one CPU ran a context: the test proved nothing about smp` |
| M17 (wall) | the wait arms a quantum per round instead of the deadline (`arm_ticks` ignores its argument) | `timer: 20 tick(s) of wall time, 20 timer interrupt(s) on cpu 0` and `PANIC: the timer fired once per tick instead of once for the deadline`. Before the tickless slice this break was the design, and the row asserted it |
| M17 (timer) | a parked CPU is given a deadline it does not need | `PANIC: an idle cpu took a timer interrupt it had no deadline for`, with `3 of 3 parked cpu(s) took a timer interrupt` |

Four breaks changed nothing, and each is recorded rather than turned into a pass:

- **The pipe byte counts do not distinguish a missing lock.** Unlocking the ring
  around `put`, with the leader already draining concurrently, still produced
  `total 0x00c0 00c0 00c0 00c0 0300` and the `every writer's byte arrived` line.
  The unprotected window is a sixteen-byte copy — a few dozen instructions — and
  four vCPUs inside it at the same instant is something this test cannot force
  under QEMU's TCG. A wider window (sixty-four-byte writes) did not change that.
  The byte counts are therefore evidence that the pipe keeps its promise, not
  that the lock is what keeps it; the lock's evidence is the take/contended
  counters and the run that leaves a CPU with no context. Catching this class of
  bug needs a writer whose critical section is long enough to overlap, which is a
  test to write when there is a way to force the overlap.
- **M6's fairness is not observed.** The test-and-set lock passes the whole
  suite. The unfair variant did inflate `contended` to 380332 against 3731 takes,
  because it counted every spin, but no assertion bounds that number; a lock that
  is fair and one that is merely correct look the same to this run. Fairness is
  chosen by reading the ticket queue, not proved by the boot.
- **M13's console before the lock is not observed.** An AP that calls
  `syscall::init()` and prints before taking the lock still produced well-formed
  online lines: the boot CPU starts one AP and waits for it before starting the
  next, so the ordering is the boot CPU's, not the lock's.
- **M10's second SIPI is not observed.** Skipping it changed nothing; QEMU's first
  SIPI always takes. The retry exists for hardware this test does not have.

The TSS break is worth one more sentence: the crash came before the distinctness
check, so the check itself was not what noticed. The IST break did reach its
check, and the TSS and AP-stack checks stay for the case where sharing the
structure does not immediately fault — a crash is still a failed boot, which is
what M12 asks for.

### 5.3 The preemption assertion that was a coin flip

The M15 marker — *at least two CPUs must have preempted a context* — passed for the
whole SMP slice and then failed the first CI run of the next one, in the `bios`
job, with the other two jobs green:

```
smp: cpu 0 ran 3 context(s), took 32 interrupt(s), timer 30 tick(s), preempted 1 context(s), halted 4 time(s), apic id 0
smp: cpu 1 ran 1 context(s), took 29 interrupt(s), timer 28 tick(s), preempted 0 context(s), halted 29 time(s), apic id 1
smp: 1 preemption(s) over 1 cpu(s)
PANIC: the timer only preempted on one CPU: preemption was not per CPU
```

Every CPU had taken its own timer interrupts; only CPU 0 had one arrive while it
had a context to switch to. The kernel was right — the *test* was timing-dependent:
four writers finish in a millisecond or two, the leader is blocked reading, and a
CPU with nothing else ready has nothing to preempt for. The fix is in
`user/smp.asm`, not in the scheduler: the writers and the spinner now wait in ring 3
until the leader has held a five-tick window open, so the state the assertion is
about exists for 50 ms instead of for however long three writes take. The window
costs about 60 ms of boot time, measured by running the budget with the window at 0
and at 50 ms (1.68 s → 1.74 s).

A second bug came with the first fix and was found by the same boot test: the
leader counted itself in `finished` (four writers) but waited for four entries of
`writers_done`, which only the three *threads* increment. The run stopped with the
leader spinning at `wait_workers`, three CPUs idle and one context running — the
symptom that looks exactly like a scheduler that never picks a ready context, and
was a number in the test program, not in the kernel.

That hang is why every wait in the program now has a deadline. The same break
applied after the deadline existed produces a boot test that fails in two seconds
with `smp: a writer's bytes did not all arrive`, `pid 31 exited with status 198` and
`PANIC: the smp test reported a failed check` — a number, and the row in §5.1.
The difference between those two runs is the whole argument for the deadline: the
first needed a guest stopped in a debugger to see what it was waiting for.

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
