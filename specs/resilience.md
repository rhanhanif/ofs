# A boot inside two seconds, and an hour without a failure

Status: normative for phase P1.

## 1. Scope

The last P1 slice adds no feature. It is the two numbers in the acceptance line —
"one hour of stress without a crash; boot under 2 seconds" — turned into markers, a
budget, and a program that runs until the clock says an hour has passed.

Two things are built: a clock the kernel can measure its own boot with, and a boot
that does not wait for the clock when it is waiting for something else. The third is
the stress run, which is one image doing the calls every earlier slice already
proved, for an hour, with the leak counters compared before and after.

## 2. Why this exists

Measured on this machine under KVM, at the P1 that shipped before this slice
(`b7cd26d`): from the first instruction of `_start` to `P1 slice complete`, **6.05 s**.
The acceptance says 2. Of those six seconds, **4.55 s is one test** — the tty test —
and it is slow for a reason that has nothing to do with the kernel's speed: it types
its script at one character per three timer ticks, which is 30 ms per character, for
a script of about a hundred and forty characters, plus a 400 ms and a 600 ms wait
armed by tick count. The boot is not slow; the test paces itself against the clock
because, once `sched::run()` starts, the timer used to be the only kernel code that
could still run.

That is the whole argument for this slice's shape. A budget nobody measures is a
wish, and a test that sleeps to make itself predictable is a test that hides how long
the machine actually takes. Both get a number.

The second half is that nothing here has ever run longer than a few seconds. Every
slice's test ends when its processes exit, and the frame and heap counters are read
once, immediately after. A leak that needs a hundred forks to show, or a slot that is
never returned, would not have been seen. An hour is long enough for both.

## 3. Model

### 3.1 A clock that starts at the first instruction

The tick counter is the machine's clock and stays that way: it is what schedules
everything. It is not the boot clock, because it starts when the local APIC timer
starts, which is after the boot stub, after paging, after the heap — most of the work
a boot budget is about. A measurement that begins a third of the way in is not a
measurement.

The boot clock is the TSC, and it is read in three places:

| Where | What it is for |
|---|---|
| the first instruction of `_start`, before the stack is even trusted | the zero of the boot |
| the PIT's 10 ms calibration window, which already exists for the APIC timer | one measurement of how many TSC cycles are 10 ms |
| wherever a number is printed | `(now - boot) * 10_000 / cycles_per_10ms` microseconds |

The window is reused rather than added: `apic::start_timer` already programs PIT
channel 2 as a 10 ms one-shot and waits for its output to rise, because the APIC bus
frequency is not documented. The TSC frequency is not documented either, and the same
argument applies, so the same window measures both. Nothing new is programmed and no
second wait is added.

The clock belongs to the boot CPU. The TSC is per CPU; a number measured on CPU 0
and read on CPU 2 is a different number with a different zero. Every reader of the
boot clock is therefore on CPU 0, and reading it anywhere else is a panic rather than
a silently wrong number.

### 3.2 Two numbers, because they answer two questions

| Marker | From | To | Why it is separate |
|---|---|---|---|
| `boot: kernel up in N us` | first instruction | the moment the last subsystem is initialised, immediately before the first self test | this is the part a product boot pays for; a regression here is a real boot regression |
| `boot: N us to P1 slice complete` | first instruction | immediately before `P1 slice complete` | this is the acceptance line, and it includes the self tests |

The budget is on the second, so that a test cannot quietly buy itself time by being
slow: the number the acceptance asks about is the number that is asserted.

The self tests are part of the measured path because they are part of the boot as
this kernel is built today. A product build without them boots faster, so the
measured number is a ceiling on the product's, not a floor — and that direction is
the one that makes the budget honest.

### 3.3 Pacing by progress, not by time

The tty test types at the 8042's own output buffer, so the byte takes the real path:
the controller raises IRQ 1, the IO APIC delivers it, the handler translates it, the
ring holds it, the reader wakes. That stays exactly as it is. What changes is *when*
the next byte is put there.

The old rule was a tick count: character `i` is due at `base + 3i` ticks. The new
rule is a gate, and a gate is a condition on the machine, not on the clock:

| Gate | The character may be injected when |
|---|---|
| `Ready` | the controller's output buffer is empty and the input ring has room |
| `AfterBlocks(n)` | `Ready`, and at least `n` input waits have blocked since the test began |
| `AfterDrained` | `Ready`, and the ring is empty — the previous byte was taken |

`pump` runs in two places: in the timer, as before, and in the scheduler loop just
before it waits. The second one is what makes the boot fast: a process that blocks on
input returns to the loop, the loop injects the next byte, the pending IRQ 1 is
delivered as soon as interrupts are on again, the reader wakes, and the loop runs it.
The timer stays as the fallback for the case where nothing is blocking at all.

`AfterBlocks(2)` is the reader test's real requirement, and it is what the 400 ms
wait was approximating: both readers must already be waiting when the first character
arrives, or "exactly one of them received it" says nothing about the queue. Counting
the blocks is that requirement stated directly. `AfterDrained` is the second
character's: it may arrive only once the first has been taken.

### 3.4 One image, one loop, a count

The stress run is one program:

- an iteration forks, and the child writes a known pattern into a pipe, reads it
  back, and exits with a value that must be 0;
- the parent waits for the child and checks that value;
- a thread is created, writes into a shared buffer, is joined by yield until it has
  finished, and exits;
- one iteration in four runs `exec` in a child, so the address-space teardown path
  runs as often as the fork path;
- pages are written on both sides of the fork, so copy-on-write allocates and frees
  frames rather than reusing one shared page.

Everything it calls was proved by an earlier slice; what is new is the repetition and
the accounting. After the last iteration the kernel compares:

| Counter | Before | After |
|---|---|---|
| free frames | recorded before the loop | must be equal |
| heap blocks and free bytes | recorded before the loop | must be equal |
| process slots in use | 0 | 0 |
| zombies | 0 | 0 |

The keystroke script is *cleared* before the loop rather than counted after it.
Nothing in the loop arms a keystroke, so a count of what is left could only ever
read zero; a number that cannot move is not evidence, and it was removed instead of
asserted (§5.1).

Duration is a build-time constant, `STRESS_TICKS`, in 100 Hz ticks: 360,000 for an
hour. `build.rs` takes it from `OFS_STRESS_SECONDS` and passes it to `nasm -d`, so
the same source produces the hour run and the CI run, and the marker prints the
target the image was built with — a log that says "60 s" cannot be mistaken for one
that ran an hour.

### 3.5 Where the budget is asserted

| Harness | Accelerator | Asserts |
|---|---|---|
| `scripts/test-boot-budget.sh` | KVM when `/dev/kvm` is writable | `boot: N us to P1 slice complete` < 2 000 000 µs |
| the same script without KVM, and the `budget` job in CI | TCG | the markers parse and the number is reported; **no budget assertion** |
| the same script on a host whose load average is above its CPU count | KVM | the number is reported with the load and **not asserted** |

In TCG the guest's clock is the host's clock, so a boot budget measured there is a
budget on QEMU's emulation speed, not on the kernel. Four emulated vCPUs are an order
of magnitude slower than the 2013 laptop this kernel is aimed at, and asserting 2 s
against them would fail a boot that hardware runs in a third of a second. The script
therefore prints which mode it ran — `budget: kvm` or `budget: tcg, not asserted` —
and a TCG run can never be quoted as a pass.

An oversubscribed host needs the same treatment. Under KVM the guest's clock *is* the
host's, so a vCPU the host does not schedule is time the guest counts and never
spends: the same image measured 1.69 s idle and 2.13 s while a four-vCPU guest ran
beside it. The number is still printed, with the load average that came with it, but
it is not asserted, because it is a measurement of the host's queue.

### 3.6 What still waits for the clock, and why

Three waits survive, and each is a case where time is the subject rather than a
substitute for one:

| Wait | Where | What it proves |
|---|---|---|
| five ticks, then two 30 ms windows | `time::self_test` | that the tick counter advances, is periodic, and stops when `RFLAGS.IF` is clear — the clock is the thing under test |
| 20 ticks compared against CPU 0's own timer | `smp_self_test` | that four 100 Hz timers do not add up to 400 Hz, which is a statement about wall time |
| none | every other test | process tests wait on state — a child ending, a pipe filling, a thread finishing — which is what they are about |

The distinction is the one the tty test got wrong: waiting on a clock is a way of
being predictable, and a test that is predictable by sleeping is a test that hides
the machine's cost. The three above cannot be made state-driven without deleting what
they assert.

## 4. Requirements

### 4.1 The clock

- **R1.** The TSC is read at the first instruction of `_start`, before the stack is
  used and before any Rust code, and stored where the kernel can read it later.
- **R2.** The number of TSC cycles in 10 ms is measured in the PIT window that
  calibrates the APIC timer, not in a window of its own, and is reported:
  `timer: tsc N cycles per 10 ms`.
- **R3.** A measured rate below 100 MHz is a panic. A TSC that does not tick, or a
  window that closed too early, would otherwise produce a boot time of zero that
  reads like a fast boot.
- **R4.** The boot clock is read on CPU 0 only, and reading it on any other CPU is a
  panic. Microseconds never decrease between two readings.

### 4.2 The numbers

- **R5.** Two markers, exact grammar, printed as decimal integer microseconds:
  `[ofs-kernel] boot: kernel up in N us` and
  `[ofs-kernel] boot: N us to P1 slice complete`.
- **R6.** The tty test reports what it cost and what it typed:
  `[ofs-kernel] tty: N characters typed in M us`, and the same for the two readers'
  waits. A requirement about a test's cost needs a number from the test.
- **R7.** Under KVM, `boot complete` is under 2 000 000 µs. The boot test asserts it;
  a TCG run reports it and asserts nothing.

### 4.3 Pacing

- **R8.** `pump` injects at most one character per call, only when the controller's
  output buffer is empty and the input ring has room, and is called by the scheduler
  loop before it waits as well as by the timer.
- **R9.** No scripted character carries a tick. `shell_test` arms every character
  `Ready`; `reader_test` arms the first `AfterBlocks(2)` and the second
  `AfterDrained`. The shell test, from its first character to its last, must cost
  under one second of boot clock. One second and not fifty milliseconds because the
  bound has to hold on the slowest harness as well: TCG measured 156 ms for the same
  script, three times the accelerated number. A second is still a third of the
  four and a half seconds that tick pacing cost, so the assertion is about pacing
  and not about the host — which is exactly what it is meant to be.
- **R10.** Every remaining fixed wait on the boot path is listed in §3.6 with what it
  proves. A wait that proves nothing is deleted, not documented.

### 4.4 The stress run

- **R11.** `user/stress.asm` runs the loop of §3.4 for `STRESS_TICKS` and prints
  `stress: N iterations, no failure` with `N` counted, not estimated.
- **R12.** After the loop the kernel compares the four counters of §3.4 with their
  values before it and prints `stress: frames A -> B, heap C/D -> E/F, slots G/H,
  zombies I/J` followed by `stress self test passed`; any difference is a panic that
  names the counter.
- **R13.** `scripts/test-stress.sh` takes `OFS_STRESS_SECONDS` (default 3600), builds
  the image with that target, boots it, and asserts R11, R12, and exit 33. CI runs it
  with 60 seconds; the hour is `make stress`.
- **R14.** A context resumed from another CPU is resumed on a stack pointer inside its
  own kernel stack, and one that is not is a panic that prints the slot, the pointer
  and the range. The stress run is what made two CPUs share a stack reachable; the
  check is the assertion that the fix holds, not a debug print (§5.2).

## 5. Verification

Each marker below is asserted by a boot test; §5.1 records the break that proved the
assertion can fail.

| Marker | Requirement |
|---|---|
| `[ofs-kernel] timer: tsc N cycles per 10 ms` | R2, R3 |
| `[ofs-kernel] boot: kernel up in N us` | R5 |
| `[ofs-kernel] boot: N us to P1 slice complete` | R5, R7 |
| `[ofs-kernel] tty: N characters typed in M us` | R6, R9 |
| `[ofs-kernel] tty: N reader(s) blocked before the first character` | R9 |
| `[ofs-kernel] tty self test passed` | R8, R9 (unchanged meaning) |
| `[ofs-user pid N] stress: N iterations, no failure` | R11 |
| `[ofs-kernel] stress: frames A -> B, heap C/D -> E/F, slots G/H, zombies I/J` | R12 |
| `[ofs-kernel] stress self test passed` | R12 |
| `budget: kvm N us, under 2000000` | R7 (harness line, not kernel) |

### 5.1 How each was verified

Every row below is a break that was applied to the tree, built, booted, and then
reverted. The line after the arrow is what the run printed. Five rows are honest
results that are not a clean failure: one is a removal, one hangs before it can
report, one is a number the host produced, one is a race no boot test reaches, and
one is a harness flake no green run can show. Each says so in place of pretending.

| Requirement | Break | Result |
|---|---|---|
| R13, the target names the image | `stress_seconds()` returned a constant `1` while the loop still ran the target `build.rs` was given | `OFS_STRESS_SECONDS=3` → `FAIL stress target 1 s, asked for 3 s`; the iteration and counter lines still passed |
| R12, the frame counter | `free_after` was taken as `frame::stats().1 - 1` after the loop | `stress: frames went from 126475 to 126474 free` + `PANIC: the stress run leaked frames` |
| R12, the frame counter, by leaking | one `frame::alloc()` per `fork_current` | `PANIC: the fork test leaked frames` — the *fork* test's own C2 budget fires first, because a leak in the allocator is not a property of the loop. Recorded as it happened; the stress counter was broken at the comparison instead, as the row above |
| R14, the stack-membership check in `prepare` | the window was moved to the neighbouring slot (`kernel_top(index) + KERNEL_STACK_SIZE`) | `sched: resume slot 0 at 0xffff800000c3ff50, its stack is 0xffff800000c40000..0xffff800000c80000` + `PANIC: a context was resumed on a stack that is not its own` |
| R11, the iteration line | (already shown by the R12 rows above) | the program's own line is asserted by the harness; three separate breaks in this slice printed it while a kernel assertion failed, so the harness refuses an exit-33 run that lacks it |
| R12, armed keystrokes | removed | no difference: with `tty::disarm()` deleted the counter still printed `0/0`, because nothing in the loop arms a keystroke. Reported honestly rather than asserted, and `tty::armed()` was deleted with it |
| R2/R3, the tsc marker | the kernel printed `cycles / 1000` while calibrating with the real rate | `FAIL tsc 22202 cycles per 10 ms is below 100 MHz` |
| R5, the two boot numbers | `kernel up in` printed `0` | `FAIL boot numbers 0 us and 26699325 us are not increasing` |
| R9, the tty cost bound | `pump` refused to inject a character until 30 ms after the previous one — the tick pacing this slice removed, expressed with the boot clock | `tty: 108 characters typed in 4234548 us` + `PANIC: the tty test took more than a second: it is pacing on the clock` |
| R9, both readers blocked | the first character's gate was lowered to `AfterBlocks(1)` | `tty: 1 reader(s) blocked before the first character` + `PANIC: the first reader character did not wait for both readers to block`, and the harness failed on the marker |
| R9, the reader character count | the second character was never armed | the test hung instead of failing: the second reader waited for a character that no longer existed, the log ended mid-run, and the harness failed on every marker after it. The count assertion is downstream of the wait and cannot be reached by deleting the character, so this row records the hang |
| R7, the budget | the kernel printed twice the boot time it took | `FAIL budget: kvm 4066954 us, over 2000000` |
| R12, slot lifetime (§5.4) | `defer_release` records the slot and leaves its state alone | no difference: `2/2` boot tests green, because the boot never ends a process while a `Ready` thread of its group is in the table. The hour run is the test that reaches it |
| R7, the harness | the boot scripts do not read their images before starting QEMU | no difference in a green run. The evidence is the two boots in ten that never reached the kernel, and the spread a cold image adds between two budgets (§5.4) |
| R7, the budget, honestly | nothing: the same image was booted while another four-vCPU guest ran beside it | `2126434 us`, over the line with no break in the tree. The guest's clock under KVM is the host's, so an idle 1.69 s boot became 2.13 s of a loaded host's queue. The harness now prints the load average and refuses to assert when it exceeds the CPU count, rather than turning a busy host into a kernel defect |

### 5.2 What the stress run found

The loop is not only an accounting test; it is the first thing in this system that
runs the scheduler hard enough with four CPUs to expose the SMP races below. Both
were fixed in this slice, and both are recorded here because the *stress run* is
what proved them, not a unit test.

| Symptom | Cause | Fix |
|---|---|---|
| Under TCG, `4/8` boots panicked mid-loop in `prepare` (page fault at `0x12f8`, `%rbx` zero): a context resumed onto a stack image that had never been saved for it | `thread_yield` released the kernel lock *before* `ofs_switch` stored this context's stack pointer. The context was already `Ready`, so another CPU could pick it up and resume the stack pointer it parked with last time — which this CPU then overwrote | the store and the release moved into `ofs_switch`, in the order `ofs_park` already used: store, then release, then enter. Verified: TCG `0/8` → `12/12` and `8/8` clean boots |
| Rarely, `QEMU exit 0` (a guest reset) immediately after `stress: target N s` | `create()` mutated the process table with no kernel lock held. It is the one entry point called by a self test rather than by a syscall, and the application processors are already scanning for work, so an AP could pick the slot up between `state = Ready` and the stack pointer and address space being written | `create()` takes the kernel lock for its whole body (`create_locked`). Verified: `8/8` clean boots, `222` assertions each |

### 5.2.1 The run that passed

```
[ofs-user pid 36] stress: 168726 iterations, no failure
[ofs-kernel] stress: frames 126475 -> 126475, heap 4/2096016 -> 4/2096016, slots 0/0, zombies 0/0
[ofs-kernel] stress self test passed
```

`OFS_STRESS_SECONDS=3600 ./scripts/test-stress.sh`, KVM, four vCPUs, exit 33. The
boot that preceded it measured `1 684 084 us to P1 slice complete`, and the log is
1 550 158 lines (121 MiB, kept in `build/stress-hour/serial-3600s.log`).

The number is the point: the run that this slice started with failed at ~226 900
iterations, and the one after it at ~102 000. This one went past both and stopped
only because the clock said so — 168 726 iterations in 3 600 s, about 47 per
second, each one a pipe, a `fork`, a write and a read through it, a `wait`, a thread
and a join, and every fourth time an `exec`. Nothing leaked in any of them: the
frame count is identical before and after, the heap holds the same four blocks of
its 2 MiB, and no slot or zombie is left behind.

### 5.3 What the hour run found

The first full hour run did not pass, which is the reason it exists. (The run after
it did not either, for a different reason; that one is §5.4.) It ended after
about 226 900 iterations — fifty minutes — with the guest at `rip 0` and no process
behind it:

```
exception 14 (page fault) error 0x0000000000000010 rip 0x0000000000000000
faulting address 0x0000000000000000 (page not present, read)
PANIC: unhandled cpu exception
```

`0x10` is an **instruction fetch**: the CPU was told to execute address zero. The
registers are the shape of a corrupted return — every callee-saved register zero, the
two kernel pointers that were live (`%rdi` at a slot's `kernel_top`, `%rcx` in the
kernel) still in place — and the line before it in the log is a thread created in
slot 1. The same class of crash had already appeared once in the SMP slice (a `ret`
landing mid-`prepare`, `%rbx` zero); both are a `ret` reading a stack somebody else
has written to.

| Symptom | Cause | Fix |
|---|---|---|
| After ~226 900 iterations the guest fetched address 0 in ring 0, one line after a thread was created in slot 1 | `leave()` called `finish()` **while the CPU was still standing on the dying context's kernel stack**, and `finish` → `Process::release()` set `state = Free` and `rsp = 0`. The slot was therefore available to `create`/`thread_create` on another CPU, which wrote a new entry frame at the top of the same stack and pushed its own frames down over the dying context's return address. `ofs_sched_leave` then popped a zero and `ret`urned to it. The function's own doc comment already said "Finishes a context, after the CPU has left it"; the call did not | the slot is no longer released where the context died. `defer_release` records it in a per-CPU row, and `release_pending` returns it from the scheduler loop, which runs on the loop's own stack — so by the time the slot is free, nothing is standing on it. `Process::release` now panics if the slot still names a CPU |
| A thread of a group could have its slot freed while it was running on another CPU, when the leader of the group ended | `exit_current`'s group teardown released every other thread of the group without asking which CPU was on it | such a thread is left alone: the address space is being destroyed under it, so it faults and ends on its own CPU, which returns its slot through the loop. Recorded as a limitation in §6, because the kernel does not stop it, it survives it |

The regression test for the first row is the hour itself: the loop creates and joins
one thread per iteration, so a slot returned while a CPU stands on it is a fault the
run either hits in fifty minutes or does not. There is no shorter unit test for it
that this system can write — which is the argument for the hour being part of the
acceptance line.

### 5.4 What the second hour run found

The first fix (§5.3) was right about *when* a slot may go back to the pool, and
wrong about *what* the slot says until then. The next full hour run ended after
about 102 000 iterations — twenty minutes — with the console interleaved between
two CPUs:

```
[ofs-kernel] sched: cow: page 0x00000000009ff000 copied for pid 36 -> 0x0000000000e00000
[ofs-kernel] PANIC: releasing the kernel lock a CPU does not hold
```

| Symptom | Cause | Fix |
|---|---|---|
| ~102 000 iterations in, a CPU released the kernel lock without holding it, while another CPU was inside `fork`'s copy-on-write | `defer_release` recorded the slot and left its state alone. A thread of a process that is ending is retired while it is `Ready` — that is what `T9` asks for — and `Ready` is exactly what `pick_ready` looks for: another CPU started a context in the slot whose address space had just been destroyed, in a slot the dying CPU was about to return to the pool. Its fault ended a process that had already ended, and the second retirement released a lock the exception dispatcher still held | `defer_release` marks the slot `Dead` before recording it. What waits for the loop is only the return to the pool; the slot stops being runnable the moment it is retired |
| One boot in ten produced no kernel output at all, only the firmware's terminal escapes — twice while this was being written | The ESP is this repository's own directory, served to the guest by QEMU's vvfat driver, so the kernel's 1.2 MB read is the host's read of a spinning disk. When it did boot, the same cold read made the measurement a quarter of a second longer than the run that followed it | the boot scripts read the bootloader, the kernel and the variables file once before starting QEMU. The storage device is not part of a number or a run that is supposed to be about the kernel |

The first row is a race with no test shorter than the hour: it needs enough
iterations to have a process ending on one CPU at the same instant as a
`pick_ready` on another. The second row is the harness's own flakiness, and it is
recorded because a boot test that silently boots nothing is worse than one that
fails.

### 5.5 The release at zero, once more

The same message came back during the tickless slice, and it is recorded here
without a cause because none was found.

| Symptom | What the runs say | What was done |
|---|---|---|
| One long run of the tickless tree ended after about 40 000 iterations with the console interleaved between two CPUs and `PANIC: releasing the kernel lock a CPU does not hold`, from the exception dispatcher's own release, in a frame taken from ring 3 on a slot's kernel stack near its top | The run does not reproduce: 69 754 iterations in 1500 s on the tickless tree, 70 680 in 1200 s on the committed Stage A tree (`df60e82`) as a control, both clean. So the rate is below one in seventy thousand iterations on either tree, and the control shows a bug that the one-shot timer did not obviously introduce | The dispatcher now refuses to run with a leaked take instead of carrying it: an interrupt taken from ring 3 that finds the kernel lock held prints the vector and the depth and panics (`specs/smp.md` M5). It counts every interrupt that passed the check, so "the guard was reached" is a number in the summary — 482 on UEFI, 479 on BIOS — and the boot fails if the count is zero |

Why a guard and not a fix: the message names a release, and a release at zero is
the *end* of an imbalance whose take and whose missing release are both in the
past. The class it belongs to is the one §5.4 fixed — a context resumed in a slot
it no longer owns — and a second member of that class would have exactly this
shape. The guard converts "somewhere, later, in a frame that names nothing" into
"this CPU, this vector, this depth", and it fails a boot that would otherwise run
on with a lock state that is already wrong. Finding the second member is open
work; it needs an instrument that records the take and the release that should
have cancelled it, which is a debugger, not a print.

The harness's own flakiness from §5.4 came back once while this was written, in a
stress run whose firmware reported `BdsDxe: failed to load ... Not Found` and then
sat in its boot manager: `scripts/test-stress.sh` had never been given the warm
read the other boot scripts got, so it now reads the bootloader and the kernel once
before starting QEMU, and a run that boots nothing costs a second instead of
twenty minutes.

## 6. Deliberate limitations

- The boot clock is the TSC as this CPU counts it. On a machine whose TSC is not
  constant across frequency changes the number is a lower bound between two readings;
  QEMU and the 2013 laptop are both constant, and the clock is read on one CPU, so
  the arithmetic never mixes two clocks.
- 2 s is measured to `P1 slice complete`, self tests included. That is a ceiling on a
  product boot, not a measurement of one.
- The stress image is one program repeating five calls. It does not exercise the
  console or a second CPU in a loop; the SMP test does the second, and a console
  stress belongs to the slice that has a driver to stress.
- A thread whose process ends while that thread is running on another CPU is not
  stopped by the kernel: its address space is destroyed under it, so it faults and
  ends on its own CPU, which returns its slot. The slot is never freed under it
  (§5.3), and a thread that is only `Ready` is retired with the rest of the group
  immediately (§5.4). Killing a running context on demand — an inter-processor
  request the scheduler honours at the next entry — is the mechanism that would
  make this orderly, and it belongs to the slice that needs it. Until then such a
  thread is *stale*: its `group` names a slot the leader has already handed back,
  and the table reuses slots, so between the leader's release and the fault the
  field can name a different process. The fault path and any syscall it makes in
  that window (`handles()`, for one) read the slot the number points at, not the
  process the thread belonged to. The window is closed by the same inter-processor
  kill: with it there is no surviving thread to be stale.
- The hour cannot live in CI: the runner would pay an hour per push. CI runs 60 s,
  which catches leaks that show in the first minute, and `make stress` is the hour.
- No HPET and no tickless idle: the boot clock is the TSC and the scheduler's clock
  stays the 100 Hz tick, so an idle machine still takes 100 interrupts a second.
  `docs/06-ROADMAP.md` keeps that as a separate item.
