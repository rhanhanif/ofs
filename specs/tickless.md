# A Clock That Does Not Need an Interrupt

**Version:** 0.1 · **Status:** draft · **Applies to:** `ofs-kernel` (`time`,
`cpu::apic`, `cpu::percpu`, `sched`, `kbd`), `ofs-libc`

**Implementation state:** stage A landed — the clock is the TSC, per CPU, and no
interrupt advances it; `TICKS` and the "only CPU 0 advances the clock" rule are
gone. Stage B — the one-shot, deadline-driven timer and a silent idle — is not
started: the APIC timer is still periodic, so a CPU that has nothing to run still
takes 100 interrupts a second. §5 and §6 carry stage A's markers and breaks;
stage B's rows are marked as its own.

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

A deadline that arrives while its CPU is inside the kernel (interrupts disabled)
is not lost: the timer's one-shot expiry is latched by the APIC, so it is delivered
as soon as `sti` runs. `arm` is never called with a deadline in the past — that
would be asking the APIC for an interrupt it cannot deliver — so a past deadline
is clamped to "now", which delivers on the next instruction boundary.

### 3.6 Idle without a tick

The scheduler loop's idle path becomes:

1. take the lock, look at the table; if there is work, run it;
2. otherwise compute the next deadline from the run queue and the sleepers;
3. arm this CPU's timer to it, or mask if there is none and no other CPU can
   need this one (a parked CPU can always be woken by an IPI, which needs no
   timer);
4. halt on the idle stack with interrupts enabled — the same `idle_wait` as today;
5. on return, take the lock again.

The counters that make this checkable already exist per CPU: `HALT_COUNTS` counts
halts, `TIMER_COUNTS` counts timer interrupts, `PREEMPTION_COUNTS` counts
preemptions. The new assertion is `TIMER_COUNTS` does not move across a measured
idle interval that nothing armed, which is a number the kernel can print and a
break can falsify.

### 3.7 What waits change

`wait_until(target_ticks)` keeps its signature and changes its body: it arms the
local CPU's timer for the target when the deadline is nearer than whatever is
already armed, then halts or spins according to interrupts. A wait no longer
depends on a periodic tick that happens to arrive: it reprograms the timer to the
instant it is waiting for.

`sleep_millis` keeps rounding up to a tick, because 100 Hz is the resolution every
caller already assumes; it returns early only if the clock says the deadline has
passed.

The timer self test's assertion "the tick advanced while interrupts were disabled"
is **replaced**, not deleted: with the clock on the TSC that assertion now says the
opposite of the truth. What must not advance while interrupts are disabled is the
*preemption* count; the clock must advance, and the test asserts both.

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

## 5. Verification

Planned, in the order the stages land. Each marker belongs to the stage that can
produce it; a marker the boot cannot reach yet is listed with that stage.

**Stage A — the clock leaves the interrupt.** Landed. The markers below are in
`scripts/lib/boot-markers.sh` and each one is checked, not just printed.

| Marker | What it proves |
|---|---|
| `timer: clock N tick(s) with interrupts off, M preemption(s)` | T1, T16: a 30 ms `hlt`-free busy wait with `cli` advances the clock and preempts nothing. `N > 0` and `M == 0` are both asserted |
| `timer: cpu N offset D us behind, clock C us at bring-up` | T5, T6, T7, T19: each AP measured its own offset against the boot CPU's marker, reads the clock, and is behind by 1 µs..200 ms. All three readings are the same clock to within a second |
| `timer: 20 tick(s) of wall time, 20 timer interrupt(s) on cpu 0` | T2, T10, T17: two independent clocks — the TSC and the 100 Hz APIC timer — agree to within two ticks over twenty. Before this slice this compared a number with itself |
| `smp: timer(s) fired on 4 cpu(s) during the tick window` | T17's other half: every CPU's timer ran, so the agreement above is not one CPU's |
| `timer self test passed` | T16, behind the replaced assertion |
| `boot: N us to P1 slice complete` | T8: unchanged in meaning, still under 2 s under KVM |

The old `timer: clock N us` and `one clock on N cpu(s)` markers were dropped
while writing the stage: both described numbers nothing compared. The offset line
carries the clock reading instead, and the wall-time line carries the comparison.

**Stage B — the timer follows the deadline.**

| Marker | What it proves |
|---|---|
| `timer: idle N ms, 0 timer interrupt(s) on cpu K` | T11, T13, T20 |
| `timer: the deadline woke cpu K after N ms, M tick(s) late` | T14 |
| `timer: one-shot, count N for the next deadline` | T10, T11 |
| `timer: an IPI woke idle cpu K` | T13's other half |
| `sched: N tick(s), preempted P on C cpu(s)` | T17, unchanged |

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
