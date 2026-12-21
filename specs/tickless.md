# A Clock That Does Not Need an Interrupt

**Version:** 0.2 · **Status:** normative for P1 · **Applies to:** `ofs-kernel`
(`time`, `cpu::apic`, `cpu::percpu`, `cpu::irq`, `cpu::idt`, `sched`, `kbd`),
`ofs-libc`

**Implementation state:** stages A and B landed. The clock is the TSC, per CPU,
and no interrupt advances it; `TICKS` and the "only CPU 0 advances the clock" rule
are gone. The APIC timer is one-shot: it is armed to a deadline by the decision
that needs it and masked when a CPU has nothing to run, so an idle CPU takes no
timer interrupt at all and is reached by a wake IPI instead. §5 lists the markers
both stages produce and §6 the breaks each assertion was verified with — including
two that changed nothing, recorded as such.

The slice also found and fixed a bug outside its own subject: `sleep_millis`
divided milliseconds by the tick length in *microseconds*, so a hundred
milliseconds was one tick and every millisecond sleep in the kernel was ten times
shorter than it said (§6, T15).

## 1. Scope

Defines where time comes from, how a process waits for it, and what the APIC
timer is for. It replaces the 100 Hz periodic tick as the *clock* — the tick
stays, but only as a reason to look at the scheduler — with the time-stamp
counter the boot already calibrates against the PIT.

It does not replace preemption with anything: a context that is running must
still be interruptible, and on this hardware that means a timer interrupt.

## 2. Why

The system has two clocks and uses one of them for both jobs.

- **`TICKS`, advanced by interrupt.** `time::ticks()` counts CPU 0's timer
  interrupts, and every deadline in the kernel is expressed in ticks: sleep, tty
  pacing, keyboard timeouts, the SMP test's fifty-millisecond window, the tty cost
  bound the syscall layer prints. That makes the clock a function of interrupt
  delivery. Mask interrupts for a measured interval and the clock stops; the timer
  self test asserts exactly that today, and calls it a feature.
- **The TSC, already calibrated.** `time::calibrate_tsc` measures the TSC against
  the PIT's 10 ms window at boot, and `boot_micros()` uses it to time the boot
  against the 2 s budget. It is read with one instruction, needs no interrupt, and
  is the only clock in the system that keeps running while a CPU is idle.

Using the second as the clock and the first only as a preemption source has three
consequences worth the slice:

1. **Idle costs nothing.** Today every CPU's timer fires 100 times a second
   whether or not there is anything to run — four CPUs, 400 wake-ups a second, on
   a laptop whose whole selling point is that it is old. With a deadline-driven
   timer a CPU that has nothing to do programs its next deadline and halts with
   the timer masked; a system that is waiting for a keystroke produces no timer
   interrupts at all.
2. **Time does not depend on a handler being reachable.** A deadline met while
   interrupts are disabled is still met: the clock advanced, the comparison is
   true, and the code that checks it finds out on the next instruction rather than
   on the next tick. The current model can only report time that a handler
   delivered, which is why the timer test's "the clock froze" assertion exists.
3. **The wall clock stops being one CPU's private counter.** `TICKS` is advanced by
   CPU 0 only, so a timeout computed on CPU 2 is a timeout on a counter CPU 2 does
   not write. That is fine while only the boot CPU asks, and it is a trap for the
   first per-CPU timer queue (`specs/smp.md` M17). A TSC-backed clock with a
   measured per-CPU offset answers on any CPU.

## 3. Model

### 3.1 Two numbers, and only two

| Number | Source | Used for |
|---|---|---|
| `monotonic_micros()` | TSC plus this CPU's offset, minus the TSC at `_start` | everything that asks what time it is: deadlines, durations, the tty cost bound, `clock_get` |
| `ticks()` | `monotonic_micros() / 10 000` | the same number in the 100 Hz unit the ABI and the tests already speak |

`ticks()` stays, and stays 100 Hz, because it is the unit the syscall ABI, the
log lines and every existing deadline use; what changes is that it is *derived*
from the TSC rather than counted. It therefore advances between two reads that no
interrupt separates, which is the point of the slice.

`boot_micros()` — the boot budget's clock — keeps its meaning and its rule that
only CPU 0 may ask (`specs/resilience.md` R4), because a *boot* budget measured on
an application processor would be an offset guess. It is now a thin wrapper over
the same arithmetic.

### 3.2 The rate is the one the PIT measured

The TSC rate is `TSC_PER_10MS`, measured once at boot against the PIT's 10 ms
window, already used by `boot_micros`. No second calibration, no second source of
rate error: an arithmetic mistake in one place is an arithmetic mistake in both,
which is a property a second clock would not have.

Every conversion goes through one helper that multiplies in `u128` before dividing,
so an hour of 3 GHz cycles does not overflow the numerator. A rate of zero is a
panic — the clock is not usable before calibration, and a boot that asks is a boot
with its steps out of order.

### 3.3 One clock, many CPUs

The TSC is per CPU and the units are not guaranteed to agree, so each CPU carries
an **offset** that maps its readings into the boot CPU's timeline:

```
monotonic_cpu(i) = rdtsc() + offset[i]
offset[0]        = 0
offset[i]        = tsc_at_marker[i] - rdtsc()      // measured once, at bring-up
```

`tsc_at_marker[i]` is written by the boot CPU with its own `rdtsc()` immediately
before it sends the SIPI that starts CPU `i`. The arithmetic therefore folds the
trampoline's duration into the offset: CPU `i`'s clock reads **behind** the boot
CPU's by the time the AP took to reach `ap_main`, which is bounded by the
trampoline's own waits (milliseconds, `specs/smp.md` M4) and is irrelevant to a
100 Hz unit.

The offset is written once, before the AP runs any Rust that asks for time, and is
read-only afterwards, so no lock is needed to read a clock
(`specs/smp.md` M13: a per-CPU slot written by one CPU before the other is online
is the one case where that is safe).

A CPU whose offset was never measured panics on its first `monotonic_micros()`
rather than returning its raw TSC, which would be an arbitrary number in the set
of working answers.

### 3.4 The timer stops being a clock

The APIC timer keeps its job — it is the only thing that can interrupt a ring 3
context on this hardware — and loses the other one. `on_tick` no longer touches a
shared counter; it counts this CPU's interrupts (already there, for the SMP test)
and lets the scheduler loop decide.

Concretely:

- `TICKS` and the rule "only CPU 0 advances it" (`specs/smp.md` M17) are deleted.
  The property M17 protected — a second must not become a quarter of one because
  four timers sum — is now structural: one TSC, one rate, one clock, whatever the
  number of CPUs.
- The timer interrupt's remaining duties are per CPU: preempt a running context,
  wake something whose deadline has passed, and let a halted CPU look at its queue.

### 3.5 A deadline, not a period

A CPU's timer is armed to the **earliest deadline it has**, and masked when it has
none:

```
arm(cpu) = min(next preemption of the running context,
               earliest sleeping context's deadline,
               earliest armed kernel wait)
```

The periodic mode goes: `LVT` is written one-shot, and every expiry reprograms or
masks it. That is what makes idle silent — a halted CPU with no deadline and no
sleepers has `LVT` masked, so nothing fires until an IPI, the keyboard, or another
CPU arms its timer for it.

Three calls do the arming, and nothing else writes `LVT` after calibration:

| Call | Deadline | Who |
|---|---|---|
| `arm_ticks(n)` | `n` ticks from now | `wait_until`, every round, for the remainder of the wait |
| `arm_quantum()` | one quantum (10 ms) | the scheduler loop entering a context, and the idle path when an input waiter exists |
| `mask_timer()` | none | the idle path when nothing a tick could serve is left |

`timer_is_periodic()` reads the mode bit back, and the timer self test asserts it
is clear (`T10`). That assertion is the only thing that can see the mode: parking
masks the LVT, so a periodic timer that is masked is silent, and the idle test
below passes with one. §6's second row is the measurement of exactly that.

A deadline that arrives while its CPU is inside the kernel (interrupts disabled)
is not lost: the timer's one-shot expiry is latched by the APIC, so it is delivered
as soon as `sti` runs. `arm` is never called with a deadline in the past — that
would be asking the APIC for an interrupt it cannot deliver — so a past deadline
is clamped to "now", which delivers on the next instruction boundary.

### 3.6 Idle without a tick

The scheduler loop's idle path becomes:

1. the lock goes back, and a scripted keystroke is offered (`tty::pump`, which
   prints and so cannot run under the lock);
2. take the lock again, and in **one** critical section: look for work, scan the
   table, decide whether the machine has finished or deadlocked, decide the
   deadline, arm or mask the timer, and mark this CPU parked;
3. halt on the idle stack with interrupts enabled — the same `idle_wait` as
   today;
4. on return, clear the parked mark and take the lock again.

Steps 2 and 3 being one section is the correctness of the whole thing: a CPU that
read the table, released the lock, and only then halted could miss the last
context ending on another CPU, because that CPU would have found it not yet parked
and sent it nothing. §6 records what that cost when it was written the other way
(a boot that hung with every slot free).

The deadline itself is still only "is anything waiting for a tick":

```
park(cpu) = waiting_input > 0 ? arm_quantum() : mask_timer()
```

An input waiter is the only idle state a tick can end; everything else that could
make work ready runs on the CPU that made it ready and says so with an IPI. The
counters that make this checkable are per CPU: `TIMER_COUNTS`, `HALT_COUNTS`,
`WAKE_COUNTS`, and the two bits `PARKED`/`PARKED_MASKED`. The assertions are
numbers: all other CPUs parked and masked, `TIMER_COUNTS` unchanged across a
measured idle interval, the interval as long as the sleep asked for, and every
parked CPU answering an IPI.

### 3.7 What waits change

`wait_until(target_ticks)` keeps its signature and changes its body: each round it
arms the local CPU's timer for the remainder of the wait and halts. A wait no
longer depends on a periodic tick that happens to arrive: it programs the timer to
the instant it is waiting for, so a wait of twenty ticks costs one interrupt and
not twenty (§6, T14).

`sleep_millis` keeps rounding up to a tick, because 100 Hz is the resolution every
caller already assumes. The rounding was wrong: it divided milliseconds by
`TICK_MICROS`, so `(100 + 9999) / 10000` was one tick. It now divides by
`TICK_MILLIS = TICK_MICROS / 1000`, and the idle test asserts that a hundred
milliseconds of idle is ten ticks of silence (`T15`) — which is what noticed.

The timer self test's assertion "the tick advanced while interrupts were disabled"
is **replaced**, not deleted: with the clock on the TSC that assertion now says the
opposite of the truth. What must not advance while interrupts are disabled is the
*preemption* count; the clock must advance, and the test asserts both.

### 3.7.1 A wait measured in time, not in laps

The masked-clock test needs a wait that no interrupt can end, so it spins instead
of halting. That spin was written as an iteration count — `millis * 2_000_000`
turns of the loop — and an iteration count is a statement about the CPU, not about
time: the same thirty milliseconds took 279 ms under KVM and 11.19 s under TCG, and
the test only asked whether the clock had moved at all. It had. The wait's length
was never asserted, because nothing claimed it and nothing measured it (`T21`).

It is now a wait on the same clock the boot budget is measured with: read
`monotonic_micros`, spin until thirty thousand of them have passed, and assert the
number afterwards. The bound is 30 000–45 000 µs — loose because the TSC's own rate
comes from a ten-millisecond PIT window, tight enough to catch a factor, which is
what the bug was.

This is not decoration. Those 249 extra milliseconds were 12 % of the boot budget,
and they were invisible until the boot was measured step by step: the step-by-step
measurement that was started to justify the storage mount found the mount costing
10 ms and a timer test costing 477 ms. The line is printed, and the marker asserts
that the measurement exists — the value itself is asserted where it can panic.

### 3.8 The wake IPI is not an interrupt slot

`IRQ_BASE..IRQ_BASE+16` are the sixteen IO APIC slots, and the IO APIC computes a
line's vector as `IRQ_BASE + irq` — so ISA line 1, the keyboard, owns `0x41`. The
first version of the wake IPI took slot 1 and registered its handler there: the
keyboard's handler was replaced with a function that counted a wake, and the
keyboard self test injected nine bytes and saw none. The IPI therefore gets
`WAKE_VECTOR = 0x50`, past the slots, with its own one-line stub, and the
dispatcher counts it and writes `EOI`. Nothing routes to `0x50`; the only sender
is `send_wake`, which is a fixed-delivery message from one CPU to another.

It carries no information. The interrupted CPU is halted, and the interrupt frame
is what `hlt` resumes after — that is the entire effect, and it is why a parked
CPU needs no timer to be reachable.

## 4. Requirements

| # | Requirement |
|---|---|
| T1 | `monotonic_micros()` MUST be derived from the TSC and this CPU's offset, and MUST NOT depend on any interrupt having been delivered. |
| T2 | `ticks()` MUST be `monotonic_micros() / 10 000`, MUST be non-decreasing on a CPU, and MUST stay the 100 Hz unit every existing caller assumes. |
| T3 | The clock MUST panic, not guess, if the TSC rate was never calibrated or if the reading CPU's offset was never measured. |
| T4 | The conversion from cycles to microseconds MUST be exact to the microsecond for any interval the boot or a test measures (u128 intermediate, one division). |
| T5 | Each CPU MUST carry an offset measured at bring-up against the boot CPU's TSC, and the boot CPU's offset MUST be zero. |
| T6 | The offset MUST be written before the application processor runs any code that reads the clock, and MUST NOT change afterwards. |
| T7 | The difference between two CPUs' clocks, however many CPUs are online, MUST be less than the trampoline's duration stated in the log, and MUST NOT grow with uptime. |
| T8 | `boot_micros()` MUST keep meaning "microseconds since the first instruction of `_start`", MUST keep its boot-CPU-only rule, and MUST NOT go backwards. |
| T9 | `TICKS` and the "only CPU 0 advances the clock" rule MUST be deleted; no shared counter may be incremented by a timer interrupt to advance time. |
| T10 | The APIC timer MUST be one-shot: `LVT` MUST NOT be written with the periodic bit outside the bring-up calibration window. |
| T11 | A CPU's timer MUST be armed to the earliest of its deadlines, and masked when it has none. |
| T12 | A deadline already in the past when `arm` is called MUST be clamped to the present and delivered on the next instruction boundary, never programmed as a count of zero. |
| T13 | A halted CPU with no deadline MUST take no timer interrupt for the duration of its idle, and MUST still be woken by an IPI, a keyboard interrupt, or another CPU arming its timer. |
| T14 | `wait_until` MUST be met to within one tick of the requested instant, with the timer armed for it, whether or not any other CPU is running. |
| T15 | `sleep_millis`/`sleep_ticks` MUST measure real time, and MUST NOT return before the requested interval has passed on the TSC. |
| T16 | The timer self test MUST assert that the clock advances while interrupts are disabled and that the preemption count does not. |
| T17 | The SMP test's fifty-millisecond window MUST remain measured in ticks, and MUST still see preemptions on at least two CPUs. |
| T18 | The tty cost bound and every other duration printed in microseconds MUST come from `monotonic_micros()`, not from a tick difference. |
| T19 | An application processor MUST be able to read the clock for `wait_micros` during bring-up, and a clock read there MUST NOT panic for a reason that is not "the offset was not measured yet". |
| T20 | The number of timer interrupts a CPU takes while idle MUST be observable in the log, so "idle is silent" is a number and not a claim. |
| T21 | A wait MUST be bounded by the clock, not by an iteration count: `busy_wait_millis(n)` MUST take `n` milliseconds to within a factor the calibration window cannot explain, and the self test MUST assert it. |

## 5. Verification

In the order the stages landed. Each marker belongs to the stage that produced it;
where stage B rewrote a line stage A introduced, the row says so and the rewritten
form is in stage B's table.

**Stage A — the clock leaves the interrupt.** Landed. The markers below are in
`scripts/lib/boot-markers.sh` and each one is checked, not just printed.

| Marker | What it proves |
|---|---|
| `timer: clock N tick(s) with interrupts off, M preemption(s)` | T1, T16: a 30 ms `hlt`-free busy wait with `cli` advances the clock and preempts nothing. `N > 0` and `M == 0` are both asserted |
| `timer: thirty milliseconds of spinning took N us` | T21: **added during P2**, and the line that found a bug rather than confirming one. The wait is 30 000–45 000 µs, asserted in the kernel because that is where it can panic; the marker asserts the line exists and puts the number in the log |
| `timer: cpu N offset D us behind, clock C us at bring-up` | T5, T6, T7, T19: each AP measured its own offset against the boot CPU's marker, reads the clock, and is behind by 1 µs..200 ms. All three readings are the same clock to within a second |
| `timer: 20 tick(s) of wall time, 20 timer interrupt(s) on cpu 0` | T2, T10, T17: two independent clocks — the TSC and the 100 Hz APIC timer — agree to within two ticks over twenty. Before this slice this compared a number with itself. **Rewritten in stage B**: with a one-shot timer the same twenty ticks cost one interrupt, and the count that must be zero is the idle CPUs' |
| `smp: timer(s) fired on 4 cpu(s) during the tick window` | T17's other half: every CPU's timer ran, so the agreement above is not one CPU's. **Rewritten in stage B** for the same reason: four firing meant four CPUs taking a tick they did not need |
| `timer self test passed` | T16, behind the replaced assertion |
| `boot: N us to P1 slice complete` | T8: unchanged in meaning, still under 2 s under KVM |

The old `timer: clock N us` and `one clock on N cpu(s)` markers were dropped
while writing the stage: both described numbers nothing compared. The offset line
carries the clock reading instead, and the wall-time line carries the comparison.

**Stage B — the timer follows the deadline.** Landed. Every line below is checked
by `scripts/lib/boot-markers.sh`, with the numbers it demands.

| Marker | What it proves |
|---|---|
| `timer: one-shot, calibrated count N` | T10, T11: the calibration period is over and the timer is one shot at a time. `N > 0` |
| `timer: one quantum N us against 10000 us asked for` | T2, T10: one quantum, armed and timed against the TSC clock, is a hundredth of a second to within a tenth. The measurement, not the calibration constant |
| `timer: rate N cycles per 10 ms, one deadline at a time at 100 Hz` | T2, T11: the calibrated rate and the tick unit agree, and the sentence says what the timer is now for |
| `timer: N tick(s) idle, M of 3 parked cpu(s) took a timer interrupt, B parked with the timer masked` | T11, T13, T15, T20: a hundred milliseconds of a machine with nothing to run. `N >= 10` (the sleep lasted what it asked for), `M == 0` (silence), `B == 3` (every parked CPU had the timer masked) |
| `timer: 3 of 3 parked cpu(s) answered a wake ipi` | T13's other half: silence is not death; each parked CPU is reached and answers |
| `timer: 20 tick(s) of wall time, 1 timer interrupt(s) on cpu 0, 0 on 3 idle cpu(s)` | T2, T14, T17: a twenty-tick wait costs **one** deadline (`1..2`, never twenty), and the three idle CPUs take none. Before this slice this line asserted that all four fired |
| `smp: timer(s) fired on 1 of 4 cpu(s) during the tick window, 3 with no deadline` | T17's other half, reversed by the slice: exactly one CPU had a deadline and exactly one fired |
| `timer self test passed`, `sched: 52 switches, 48 of them on the timer` | T16, T17 unchanged: preemption still happens, and still happens on a timer |

## 6. Verification by breaking

To be filled stage by stage, with the observed run for each break, and with the
rows a boot test cannot reach saying so.

Stage A is complete. Each row is a break that was applied, built, booted and
reverted.

| Requirement | Break | Result |
|---|---|---|
| T1, T9 | `ticks()` counts a per-CPU interrupt counter again, as it did before the slice, with a `static` beside the TSC rate | `timer: clock 0 tick(s) with interrupts off, 0 preemption(s)` and `PANIC: the clock stopped when interrupts were disabled`. 207 assertions failed — nearly the whole boot, because every deadline in the kernel reads this clock. This is the break the slice exists to make impossible, and it fails on the assertion that used to *assert* the opposite |
| T2, T10, T17 | the APIC timer is started at 200 Hz instead of 100 | `timer: 20 tick(s) of wall time, 39 timer interrupt(s) on cpu 0` and `PANIC: the APIC timer and the TSC clock disagree: the timer is not running at 100 Hz`. 16 assertions failed. Before the clock moved to the TSC this break was invisible by construction: the wall clock *was* the timer count, so 200 Hz just made seconds shorter |
| T5 | `set_tsc_offset(index, 0)` — every CPU pretends its TSC is the boot CPU's | `timer: cpu 1 offset 0 us ahead, clock 18894972 us at bring-up` (×3), 1 assertion failed: `3 offset line(s), 3 implausible`. **The clock reading itself stayed plausible**, because QEMU synchronises its vCPUs' TSCs; the witness is the sign and magnitude of the offset, which the assertion demands be strictly behind by 1 µs..200 ms. On hardware whose TSCs start apart the same break would move every AP's clock by the difference, which is why the number is printed and not just checked |
| T6 | the marker is written *after* the SIPI instead of before it | **No difference**: `offset 557 us behind`, `518`, `555` — the same shape as the unbroken run. The write after `send_sipi` happens nanoseconds later, and the offset is dominated by the AP's own start-up latency, not by where the marker sits around a single register write. Recorded rather than claimed: what T6 actually requires — that the offset exists before the first read — is the next row |
| T3, T19 | the AP measures nothing, and the first reader finds out | `PANIC: the clock was read on a CPU whose TSC offset was never measured`, 23 assertions failed, boot stopped at 221 `ok`. The AP's clock reading at bring-up is the reader that catches it, which is why that reading is in the log |
| T4 | not reachable from a boot test | The requirement is that cycles-to-microseconds is exact for any interval a test measures. Every interval the boot measures is compared against *another* clock (the PIT's 10 ms window at calibration, the APIC timer at 100 Hz, the boot budget against the wall) and none of them is exact enough to see a rounding error in the conversion. A break that truncates the `u128` square would be invisible here and visible only at uptime measured in days |
| T7 | not reachable on this machine | Two CPUs' clocks agreeing over an uptime is a hardware property. QEMU's vCPUs share a synchronised TSC, so an offset that drifted would not drift here; the row above records the same blindness from the other side |
| T8 | `boot_micros` rewritten to use the per-CPU offset | invisible: the boot budget is measured on CPU 0, whose offset is zero, so the two arithmetic paths are the same expression. The boot-CPU-only rule is a panic on the wrong CPU, which nothing in the boot reaches |

Stage B is complete. Each row is a break that was applied, built, booted and
reverted; the two rows that say "no difference" are measurements of a guard being
the only witness, not of a guard being unnecessary.

| Requirement | Break | Result |
|---|---|---|
| T10 | `arm_one_shot` writes `LVT` with the periodic bit | `PANIC: the local APIC timer is in periodic mode`, 37 `ok` / 207 failed. The mode assertion fires before anything else can |
| T10 | the same periodic bit, **with the mode assertion disabled** | **No difference**: 250 `ok`, 0 failed, boot completed. Parking makes the LVT masked, so a periodic timer with nothing to run is silent — the idle test passes with a periodic timer. Recorded because it is the reason the mode assertion exists: nothing else can see the mode bit |
| T11, T13 | `park_timer` always arms a quantum and reports "not masked" | `PANIC: an application processor is idle with its timer armed`, 225 / 19. The first of the two idle assertions, so the one that names the cause |
| T11, T20 | `park_timer` arms one cycle and reports "masked" | the same panic, 225 / 19 — and that is the finding: a parked CPU with a deadline keeps getting interrupted, so it leaves and re-enters the parked state, and the parked flag is what flaps first. The noise count cannot be reached without disabling the check in front of it |
| T11, T20 | the same, with the parked/masked check disabled | `PANIC: an idle cpu took a timer interrupt it had no deadline for`, with `timer: 1 tick(s) idle, 3 of 3 parked cpu(s) took a timer interrupt, 1 parked with the timer masked`. 225 / 19. The number in the log is the assertion |
| T13 | `broadcast_wake` sends nothing | `PANIC: a CPU counted no timer interrupt of its own`, 230 / 14. **Not a hang**, which was the expected result: the boot CPU runs the whole test itself, so the SMP program still completes, and what the break destroys is the APs ever receiving any work. The per-CPU summary catches it as three CPUs with zero timer interrupts. A hang would have been the other possible outcome (`run_since` never returning) and did not happen because nothing waits for an AP |
| T14 | `arm_ticks` ignores its argument and arms one quantum | `timer: 20 tick(s) of wall time, 20 timer interrupt(s) on cpu 0` and `PANIC: the timer fired once per tick instead of once for the deadline`, 228 / 16. The deadline waited for is met and the wait still works — only the count says the timer was programmed for a tick instead of for the instant asked for |
| T13 | `send_wake` writes no `ICR` | `timer: 0 of 3 parked cpu(s) answered a wake ipi` and `PANIC: a parked cpu did not answer its wake ipi`, 225 / 19. Silence without death is not enough: the message has to arrive |
| T15 | `sleep_millis` divides milliseconds by `TICK_MICROS`, the tick in microseconds — the bug this slice found in the tree | `timer: 1 tick(s) idle` and `PANIC: a sleep of a hundred milliseconds returned before ten ticks`, 225 / 21. With the periodic tick this was invisible: the idle interval was still silent, still had zero interrupts, and only its *length* was wrong by a factor of ten |
| T21 | `busy_wait_millis` restored to the iteration count it was written with (`millis * 2_000_000` turns) | `timer: thirty milliseconds of spinning took 11193119 us` and `PANIC: a busy wait for thirty milliseconds did not take thirty milliseconds` — under TCG. The same break under KVM (`scripts/test-boot-budget.sh`) measured `279 ms`. Both are the real bug, booted rather than imagined, and the two numbers are why the requirement is about the clock: the same source produced 11.19 s and 279 ms for the same thirty |
| T21 | `busy_wait_millis` waits a tenth of the time asked for | `timer: thirty milliseconds of spinning took 3000 us` and the same panic. The lower bound is a separate assertion from the upper one and needed its own break |
| T2 | `arm_quantum` arms half the calibrated count | `timer: one quantum 5312 us against 10000 us asked for` and `PANIC: the timer's period is not the hundredth of a second it claims`, 37 / 212. Both the kernel's bound and the marker's bound fail, which is the point of measuring the period instead of trusting the calibration constant |

## 7. Deliberate limitations

- **HPET is not used.** The roadmap line says "TSC/HPET timebase"; the TSC is
  enough for a clock and a deadline, and the HPET would be a second source of rate
  error with no property to show for it. It lands when something needs a clock the
  TSC cannot provide — periodic DMA, or a machine whose TSC is not invariant.
  Invariance is *assumed*, not detected: the rate is calibrated once at boot and
  never re-checked, which is correct on every x86_64 machine this system has been
  run on and wrong on a CPU whose TSC drifts with frequency. Detecting that needs
  CPUID's invariant-TSC bit and a fallback, which is a slice of its own.
- **The resolution stays 10 ms.** `ticks()` is 100 Hz because every caller is.
  Nothing here prevents a microsecond-resolution deadline; the unit is kept
  because changing it changes the ABI, the tests and the log lines for a precision
  no program in P1 asks for.
- **A masked timer can still be late.** A deadline that expires while its CPU is
  in the kernel is delivered when interrupts are enabled again, not inside the
  critical section. That is what makes the lock simple; a kernel that needed
  sub-microsecond wake-up precision would have to interrupt its own critical
  sections.
- **A synchronised-TSC emulator hides a missing offset.** QEMU's vCPUs read the
  same counter, so an offset of zero is arithmetically correct there and the boot
  cannot see it (stage A's T5 row records exactly that). The offset is real on
  hardware whose counters start apart, and the assertion demands its sign and
  magnitude rather than its existence, because only the former is falsifiable on
  this machine.
- **The boot CPU is the reference.** An AP's clock is behind by its own bring-up,
  and nothing corrects for it afterwards. The error is bounded by the trampoline
  and does not grow, so it is a constant offset between CPUs, not a drifting one.
- **A parked CPU is only as reachable as its IPI.** Masking the timer is what makes
  idle silent, and the only thing left that can wake a parked CPU is an interrupt
  from outside: an IPI, the keyboard, or a device line. There is no watchdog and no
  timeout — a lost IPI is a CPU that never runs again, and the boot would hang
  rather than report. §6's `broadcast_wake` row is the empirical side of this: the
  break did not hang there, because that test never waits for an AP, but a test
  that did would have.
- **A machine waiting for a keystroke still ticks.** The idle decision is "does
  anything here need a tick?", and an input waiter does: the tty pump and the
  input timeout are driven by ticks. So the tickless claim is about a machine with
  nothing to run *and nothing waiting for input*, which is what the idle test
  measures. Driving the keyboard entirely by interrupts is a tty slice, not this
  one.
- **The wake IPI does not hand work over.** A CPU that makes a context ready sends
  an IPI and may run that context itself; there is no affinity and no balancing.
  That is deliberate — the lock is the only shared state, and a context that runs
  on the CPU that woke it is the cheapest correct answer for the four CPUs P1
  knows about.
