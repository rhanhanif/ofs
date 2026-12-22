# 02 — Kernel, Filesystem and Init

This document covers the path from power-on to a running desktop. Everything
here is OFS Core.

## 1. Bootloader: `ofs-boot`

### 1.1 UEFI path (primary)

A self-contained **PE32+** EFI application written in Rust `no_std` plus an
assembly entry point. No GRUB, no systemd-boot.

1. Collect the full `EFI_MEMORY_DESCRIPTOR` map into memory that will not be
   overwritten.
2. Open `EFI_GRAPHICS_OUTPUT_PROTOCOL` and record the linear framebuffer. This
   is what lets *any* GPU display output before a native driver exists.
3. Read the GPT, locate the `OFS-Root` and `OFS-Boot` partitions by type GUID.
4. Parse `ofsfs` (read-only) or FAT32 to load `/boot/kernel.elf`.
5. Verify the kernel signature (Ed25519) unless Developer Mode is enabled.
6. Build the boot info block (memory map, framebuffer, ACPI RSDP, SMBIOS,
   command line), see [`specs/boot-protocol.md`](../specs/boot-protocol.md).
7. `ExitBootServices`, disable interrupts, set a temporary CR3 and jump to the
   kernel entry in long mode with a fresh stack.

### 1.2 Legacy BIOS path

Two stages, both **assembly**, in `boot/bios/`. Rust has no real-mode target and
the first thing a BIOS boot needs is 16-bit code, so this path stays in NASM;
the parts that would benefit from Rust (filesystem parsing) arrive with `ofsfs`
in P1.

```
LBA 0                 MBR, 446 bytes of code plus the partition table
LBA 2 .. 33           stage 2, contiguous, 16 KiB reserved
LBA 34 .. 4095        kernel ELF, contiguous (2 MiB max)
LBA 4096 ..           partition 1 (unused by the boot path)
```

1. **Stage 1** (`stage1.asm`): sets up segments and a stack, initialises COM1 so
   there is a log even if everything after it fails, verifies the BIOS has
   `int 13h` extensions, reads stage 2 by LBA into `0000:8000`, checks its
   `OFS2` header and jumps to it with the boot drive in `DL`.
2. **Stage 2** (`stage2.asm`) runs in real mode and:
   - opens A20 through port `0x92` and verifies it by probing `FFFF:0010`;
   - enters unreal mode so a flat `FS` gives 32-bit offsets to the first 4 GiB,
     which is what lets the kernel be copied to its 2 MiB load address, and then
     restores the firmware's `GDTR` so later BIOS calls see the descriptor table
     they installed;
   - collects the E820 map (24-byte entries, `int 15h`, `EAX=0xE820`);
   - finds and sets a VBE linear-framebuffer mode, preferring 1024x768x32, and
     records the pixel format so the boot info matches the GOP path;
   - scans `0xE0000`-`0xFFFFF` for the ACPI RSDP;
   - loads the ELF64 kernel, program header by program header, through a 4 KiB
     bounce buffer (`int 13h` cannot write above 1 MiB in one call), zeroing
     `.bss`;
   - translates the E820 map into OFS entries, splitting at 1 MiB and at the
     end of the kernel image, and marking the framebuffer;
   - builds the same boot info block the UEFI loader builds, CRC-32C included;
   - builds 4-level page tables that identity-map the first 4 GiB with 2 MiB
     pages, enables PAE, `LME`, `NXE` and paging, loads a 64-bit code segment and
     jumps to the kernel with the boot info pointer in `%rdi`.

Both loaders are verified by the same kernel: `scripts/test-boot.sh` boots the
UEFI path and `scripts/test-boot-bios.sh` boots the BIOS path, and the two logs
must contain the same `[ofs-kernel]` lines, asserted from one shared list in
`scripts/lib/boot-markers.sh`.

**A combination that has never been tested, and does not work.** Both BIOS suites
boot under TCG, and the only KVM boots in this repository are the UEFI ones, so the
pair "legacy path plus KVM" was never asked a question until it was asked by hand:
`qemu-system-x86_64 -machine q35,accel=kvm -smp 4 -m 512` with the same two drives
`scripts/test-boot-bios.sh` uses prints stage 1, A20, the E820 count and
`vbe 1024x768x32`, and then nothing at all. The guest is alive and executing firmware
code (`0xf000:0xfa6b`, interrupts disabled, inside SeaBIOS's `int 13h` path) rather
than triple-faulting, so this is a stop and not a crash, and it happens with a healthy
disk and with a damaged one, before the ELF loader has printed the kernel's address.
It is written down and not fixed here: the BIOS path is not the path a KVM user boots,
its own suite runs on TCG, and the honest statement is that "boots under BIOS" has so
far meant "boots under SeaBIOS on TCG", which is what the physical laptop will not be.
Diagnosing it is a boot-loader job for the slice that boots the laptop, and inventing a
cause now would be a guess.

### 1.3 Hybrid ISO

`scripts/build-iso.sh` writes `build/ofs.iso`, a single file with two El Torito
entries:

- **BIOS**: `boot/bios/stage1-cd.asm`, loaded at `0x7C00`. Without an MBR there
  is no fixed LBA layout to rely on, so it reads the ISO 9660 Boot Record Volume
  Descriptor at sector 17, follows it to the boot catalog, and learns where its
  own boot image starts. Stage 2 follows at the next sector. The boot image
  itself is 2048-byte aligned: stage 1 in sector 0, stage 2 in sectors 1–2, the
  kernel from sector 3.
- **UEFI**: a FAT image holding `\EFI\BOOT\BOOTX64.EFI` and
  `\EFI\OFS\KERNEL.ELF` — the same tree the disk path stages.

The ISO is for optical media. Written to a USB stick it boots under UEFI (the
firmware parses the El Torito EFI entry through the ISO 9660 filesystem) but not
under BIOS: a legacy BIOS boots a stick through the MBR, and the ISO has no boot
code there. A BIOS USB stick is `build/bios/ofs-bios.img` from
`scripts/build-bios-image.sh`, which is an MBR with a fixed LBA layout. Making
one image serve both would need an isohybrid MBR that loads the El Torito entry
with 512-byte reads and tells the stages about it, which is a separate loader
and not written yet.

`stage2.asm` is the *same file* for both paths, assembled with `-DCDBOOT`. That
flips `SECTOR_SHIFT` (9 → 11), `SECTOR_BYTES` (512 → 2048) and
`BOUNCE_SECTORS` (8 → 2), and makes the kernel's starting LBA come from the boot
catalog instead of a build-time constant. One ELF loader, one memory-map
translator, one boot info builder; the sector size is a build flag.

Acceptance: boots in QEMU with SeaBIOS **and** on a real old laptop.
The QEMU half is automated; the laptop half is manual and still open.

## 2. Kernel: `ofs-kernel`

Hybrid design: monolithic for hot paths (mm, sched, vfs, block and input
drivers), microkernel-style for risky drivers (GPU, USB, network run as
userspace servers).

### 2.1 CPU foundation

| Subsystem | Content |
|---|---|
| Entry | `_start` asm: stack, early GDT/IDT, CR0/CR4 (PAE, SMEP, SMAP, NX), CR3, SSE |
| Paging | 4-level, higher-half split, HHDM direct map, KASLR, guard pages, stack canaries |
| Interrupts | 8259 → APIC (IOAPIC + LAPIC), MSI/MSI-X, per-CPU IDT |
| Timers | TSC calibrated against HPET, LAPIC timer, tickless idle |
| SMP | ACPI MADT, AP trampoline, per-CPU data, one ticket lock (done); fine-grained locks, RCU-lite (later) |
| Syscalls | `SYSCALL`/`SYSRET`, per-personality tables, `swapgs`, strict pointer validation |

#### 2.1.1 What the bring-up slice already does

The table above is the target. Today the kernel has, in its own code:

- `_start`: `cli`, then a boot stub that builds a page table mapping the kernel in
  the top 2 GiB, identity-maps the image just long enough to survive the switch,
  moves to the kernel's own stack, converts the boot info pointer to a direct-map
  address and jumps high;
- a GDT with ring 0/ring 3 code and data, plus a TSS carrying three IST stacks
  (double fault, NMI, machine check);
- an IDT with a stub for every vector: faults that carry an error code and
  faults that do not are normalised to one frame layout, all general purpose
  registers are saved, and the Rust handler can either panic with a full dump or
  return through `iretq`;
- page tables built by the kernel itself: the image at `0xFFFF_FFFF_8000_0000`
  and a direct map of RAM at `0xFFFF_8000_0000_0000`, with `NX` and `CR0.WP`
  enabled. There is no identity map: nothing the kernel owns is below the direct
  map, so a physical address used as a pointer faults instead of working;
- a bitmap physical frame allocator covering up to 8 GiB, safe against double
  free, feeding frames through the direct map;
- a text console on the boot framebuffer, mirrored to serial, with a font stored
  as an editable 5x7 grid;
- the 8259 pair remapped to `0x20..0x2F` and masked, so no legacy IRQ can arrive
  on an exception vector;
- the local APIC located through the ACPI MADT (RSDT or XSDT, checksummed),
  enabled through `IA32_APIC_BASE`, with its MMIO window mapped into the direct
  map first because it sits above the guaranteed region;
- a 100 Hz periodic local APIC timer, calibrated against the PIT, driving a tick
  counter through a real interrupt gate: the kernel now returns from asynchronous
  interrupts, not only from faults it provoked.

The layout and its invariants are normative in
[`specs/address-space.md`](../specs/address-space.md). The buddy allocator, the
heap, demand paging and the per-process VMA tree are P1 work and replace these
pieces without changing that layout.

#### 2.1.2 Interrupts and time

[`specs/interrupts.md`](../specs/interrupts.md) is the contract. The short
version:

```
0x00..0x1F   CPU exceptions
0x20..0x2F   the 8259s live here and are always masked
0x40..0x4F   APIC interrupt slots (16); 0x40 is the timer, 0x41 the keyboard
0xFF         catch-all, reported rather than silently ignored
```

Discovery goes RSDP → XSDT or RSDT → MADT, and every table is checksummed
before its contents are used. The local APIC base comes from the MADT, not from
the architectural default, and the MSR is read back and compared: firmware may
move it, and the MSR is the authority. `CPUID.1:EDX[9]` is checked before any
APIC register is touched, so a machine without one stops with a message instead
of faulting on an unmapped MMIO page.

The timer is calibrated rather than assumed, because the PIT frequency is a
documented constant (1.193182 MHz) and the APIC bus frequency is not. A 10 ms
PIT one-shot on channel 2 runs alongside an APIC one-shot from `0xFFFF_FFFF`;
when the PIT output rises, the difference is the APIC count for 10 ms, which
becomes the periodic reload value for 100 Hz. The result is checked against a
plausible lower bound, and the self test then proves four separate things: the
interrupt fires, it keeps firing, `cli` really stops the counter, and `sti`
starts it again.

#### 2.1.3 The IO APIC, and the first device that asked for something

[`specs/interrupts.md`](../specs/interrupts.md) R20–R27 and
[`specs/keyboard.md`](../specs/keyboard.md) are the contracts.

The local APIC delivers the timer because the timer is *inside* the processor.
Everything else — every wire, every key, every disk — arrives through the IO
APIC, and the difference is where the kernel stops being self-sufficient: up to
this slice every interrupt was one the kernel caused.

The IO APIC is one register window and a table of redirection entries, reached
two accesses at a time (write the register index to `0x00`, then the value
appears at `0x10`). Each entry says which vector a line raises, whether the line
is edge or level, high or low, and which processor should take it. Four decisions
came out of that:

- **The line number is not the vector, and the IRQ number is not the line.** The
  MADT's interrupt source overrides say which global system interrupt a legacy
  ISA IRQ actually reaches, and the kernel prints them because a line that is not
  where its number says is discovered late and blamed on the device. On this
  machine IRQ 0 reaches GSI 2 — the timer's own number belongs to the local APIC,
  so nothing was ever listening there — IRQ 1 reaches GSI 1, and IRQs 5, 9, 10 and
  11 are level-triggered, which is what firmware says about PCI's legacy lines.
  Programming the entry for the wrong GSI is a break with a recorded result: the
  keyboard routed to GSI 0 interrupts zero times.
- **The entry is written masked, and unmasked later**, after a handler exists.
  The API makes that hard to get wrong: `route` writes the entry with the mask
  set and returns, `unmask` is a separate call. A line that is live with nothing
  to serve it is a machine interrupting about something nobody can answer.
- **A masked line does not lose its edge.** The byte a key produces while
  interrupts are off waits in the controller and is delivered when they come
  back, which the self test demonstrates by injecting one under `cli` and
  requiring it to arrive afterwards, in order.
- **The 8259 pair stays masked for good.** Two paths to the same line would
  deliver one press twice, and the boot test asserts that no interrupt ever
  arrives on a vector with no handler, which is what a second path would look
  like.

The keyboard behind it is the 8042 controller: a status port that says whether it
is ready, a data port that must be read once per byte, and an output buffer that
holds exactly one of them. The driver reads the controller's configuration byte
rather than assuming what firmware left, and decodes **both** scancode sets,
because translation is a bit firmware sets or does not: this machine's QEMU
leaves it translating (set 1) and the code path for the other is written, tables
included. Refusing one would work on half the machines that exist.

The handler is four dozen instructions and no printing: read the status, take the
byte, translate it into at most one character, push it into a 64-byte ring. The
ring is the interesting part, because it is the first object in the kernel with
two users at once — the handler writes it and any reader reads it, with interrupts
enabled:

- **one index each.** The handler owns `HEAD`, the reader owns `TAIL`, and neither
  touches the other's. That ownership is why no lock is needed, and why the count
  is not kept in a third variable: a counter both sides increment is a counter
  both sides can lose an update to the first time one is interrupted inside it.
- **one slot is sacrificed** so that "empty" and "full" are distinguishable from
  the two indices alone: 64 bytes, 63 characters, and the 64th is dropped and
  counted rather than overwriting a character the reader has not seen.
- **the publish is a release store** and the read is an acquire load, so a reader
  that sees the new index sees the byte behind it.

Two things went wrong, and the second is the kind that only a boot test finds.

The first was mine: the driver read the configuration bit named
`CONFIG_TRANSLATION_OFF` and then decided the scancode set from it inverted, so
the first run of a translated controller refused to start — a panic whose message
was true about the bit and wrong about the meaning. The bit means *translation
disabled*; the code now says so in the constant's name and reports the set it
chose.

The second was the wait. The self test injected nine bytes and then waited for
the buffer with `while pending() < 4 && ticks < deadline {}` — an empty body over
two reads of plain `static mut` state. The compiler read that state once, the loop
became a comparison rather than a wait, and the test compared counters before the
machine had delivered a single byte: `0 characters`, twice, on a keyboard that
worked. The fix was two changes and one of them is the real one — the ring's state
became atomics, which the compiler may not fold, and the loop now `hlt`s until the
next tick, which is what stops a 200 ms wait from burning a core. Either alone
passes; the atomics are the correctness argument.

#### 2.1.4 The console, and the first process that waited

[`specs/tty.md`](../specs/tty.md) is the contract.

The keyboard slice ended with a buffer and no reader. Handing a character to a
process is four instructions; making a process *wait* for one is the whole slice,
and it turned out to be four separate problems.

**The wait itself.** A process that asks for a character when the ring is empty
gives up the CPU with the reason `Input` — the same `block_until` that `proc_wait`
already used, with a second reason worth distinguishing, because a child and a
byte are woken by different things. If nothing else can run, the process idles on
its own kernel stack: `sti; hlt; cli` in a loop, with the loop's condition taken
from the ring's atomic count and not from the process's own state. That choice is
the lesson from the keyboard slice applied one level up: a plain read of state in
a wait loop is a read the compiler may hoist out, which turns the wait into a spin
that never notices its own end.

**The wake, in the scheduler.** `wake_input_waiters` makes every process waiting
on `Input` runnable when a character exists. It is called from the timer tick, and
from the scheduler's own idle loop, and never from the keyboard handler: the
handler's job is to take the byte, and a handler that knew about the scheduler
would have to be correct about the scheduler inside an interrupt.

The third problem was not a tty problem at all, and it is the same lesson a third
time. The scheduler's `RUNNING` flag was a plain `static mut`, written immediately
before a wait loop that halted; the compiler sank the store past the loop, so the
tick still believed a process that had already ended was running, and switched away
from it in the middle of `proc_exit`. The process's slot was never freed and the
next exit found a dead process in the ready set. The flag is an `AtomicBool` now,
and — more to the point — no wait loop reads it any more: both of them wait on the
ring's atomic count, which is state the compiler cannot fold and which is also the
thing they actually care about.

The fourth was the reverse: the tick preempted a process whose frame happened to be
on the current stack even when that process was `Waiting`, which made a wait
schedulable and hid a missing wake. `on_tick` now requires `State::Running` before
it touches a process, so a blocked reader is resumed by a wake and by nothing else.

Both were found by the boot test while this slice was being built. Neither is
observable in the shape it ended in — reverting either one leaves the test green,
and [`specs/tty.md`](../specs/tty.md) §5.1 records that as "no difference" rather
than pretending the test still catches them. The atomic and the state check stay
because they are the invariant, not because a test would fail without them.

**The output side, in one call.** A prompt and an echo have to be printed exactly
as the program means them, and `log_write` is not that: it prefixes the pid and
ends the line, which is right for a kernel log and wrong for `ofs> `. `tty_write`
prints the bytes and nothing else, which is what makes the shell's transcript
readable — and what makes the kernel's refusal to echo a decision the reader can
see.

**The shell.** `sh` is a ring-3 program: prompt, read one character, echo it,
handle `0x08` by printing backspace, space, backspace, end the line on `\n`, and
run `echo`, `help` or `exit`. One character per call on purpose, so that a key
typed while the previous line runs is not swallowed by a buffered read.

The self test types through the controller rather than around it. After `run()`
the timer is the only code still executing in kernel mode, so each scripted byte
is armed for a tick and injected into the 8042's output buffer; the byte then
takes the real path through IRQ 1, the IO APIC, the handler and the ring. That is
slower than a direct poke and it is the difference between testing the console and
testing a copy of it.

#### 2.1.5 Pipes: one ring, two counts, and the end of a file

[`specs/pipe.md`](../specs/pipe.md) is the contract.

A pipe is the first object in this kernel whose content belongs to two processes.
The bytes are easy — a 1024-byte ring with a head and a tail — and the slice is not
about them. It is about two questions the ring cannot answer.

**"Empty" is not one state.** A reader that finds nothing has to know whether a
writer is still coming. That is what the two counts are for: `readers` and `writers`
live with the pipe, not with a process, because "this pipe is open for writing" is
true while *some* handle somewhere points at its write end, and which process holds
that handle is the table's business. With a writer left, an empty pipe blocks; with
none, it returns 0, and that zero is the only end-of-file a pipe has. Closing an end
decrements a count and wakes every waiter, because the close is often the event the
waiter was waiting for: the last writer closing is exactly what turns a parked
reader into a reader at the end of the file.

Because the counts are the truth, there is no separate step that frees a slot: a
pipe whose two counts are zero *is* a free slot, and `pipe` overwrites whatever the
dead pipe left in the ring. An earlier version had a `release_if_unused` that zeroed
the buffer as well, and breaking it changed nothing the boot test could see — the
function was removed rather than kept as an unobservable invariant
([`specs/pipe.md`](../specs/pipe.md) §5.1 records the run).

**A handle is an object, not an entry index.** The filesystem's handles were an
`Option<u8>` naming an inode. A pipe end is not an inode and has no name, so the
handle became a tagged `Object` — `File(u8)`, `PipeRead(u8)`, `PipeWrite(u8)` — in
the same table, with the same numbering and the same `file_close`. That is the
decision that shapes the rest: a process has eight handles in total, not eight of
each, `fork` counts every pipe end it copies, and a process that ends closes every
handle it holds before the scheduler chooses the next one. A child that dies without
closing its write end must not leave its parent waiting forever, and the only place
that can be fixed is the exit path.

**What an image change keeps.** `exec` replaces the memory of a process and leaves
its handle table alone, and that was true before pipes existed only because nothing
checked it. The exec test now makes a pipe with one byte in it before the call and
the replacing image reads that byte out of handle 1: the pipe, its byte and both
counts are the same afterwards, which is one line of assembly in each image and the
only place `specs/pipe.md` P13 can be observed.

**Waiting without the hardware.** A console waiter may idle on its own kernel stack,
because a key will arrive from outside the scheduler. A pipe's state can only change
because a process ran, so a pipe waiter that idles is a waiter that will never be
woken. `WaitFor::Pipe` therefore refuses to idle: if nothing is runnable and nothing
is waiting on the console, the kernel reports the deadlock instead of halting. Two
different deadlock messages are reachable this way and both are in the log of the
break runs.

The test is a ring-3 program that forks four times. In the longest case the child
reads a byte at a time and checks that the bytes are `0, 1, 2, …`, the parent writes
1025 of them through a loop that accepts short counts, and 1025 is one more than the
ring holds. It then checks the three refusals that make a pipe usable — the wrong
end, `seek`, and a write with no reader — and that a process ending closes its end by
forking a child that dies without writing, then reading the pipe it left behind.

A wait that a test never reaches is a wait nobody has tested, and "never reaches" is
what a fast reader gives you: if the reader keeps up, the writer never has to stop,
and a `block_until` removed from the write path still delivers every byte. So both
waits are forced by the order the two processes are given — the reader of the 1025
bytes spins a few ticks before its first read, which fills the ring with nobody
draining it, and a second pipe exists only to have its reader ask *before* the writer
writes. Each of those spins turns a race into a fact.

Three of the test's own bugs were found by breaking the kernel under it, which is the
point of the exercise: the case for "closing wakes the reader" first let the child die
before the parent had read, and the 1025-byte case first let the reader start at once,
so the same break passed on one run and failed on the next; the `-EFAULT` probe first
passed the bad pointer as the handle instead of the buffer, and the test caught its own
mistake with `STATUS_READ`. The empty-pipe wait of P6 had no case at all until the
break of it passed — which is the version of "test the test" that matters most.

### 2.1.6 The shell, and the one call it needed

P1's acceptance line ends with "shell provides `ls`, `cat`, `echo`, `ps`", and the
interesting word is *provides*. A command that needs a `PATH`, an argument
convention shared between programs, and a child that inherits the console is three
decisions that belong to the slice that adds a second executable. So `sh` runs its
four commands itself, out of one line format: a command word, one space, and an
argument taken literally. `ls  motd` — two spaces — asks for a file whose name
begins with a space and is told there is none, which is the assertion that the
shell trims nothing, and `bogus arg` is reported as `bogus: no such command`,
which is the assertion that an unknown command is named by its first word.

Three of the four commands needed nothing new from the kernel: `ls` is
`file_readdir` in a loop, `cat` is `file_read` in 256-byte chunks, `echo` is
`tty_write`. `ps` is the one that did. There was no way for a ring-3 program to
*look* at the process table — `proc_getpid` tells a process only about itself — so
this slice adds `proc_list(buf, n)` at `0x0007`, the smallest call that answers the
question: 16-byte records of pid, parent and state, as many as fit, and the number
of bytes written.

`proc_list` is the first call whose buffer is written *into* without a handle or a
name in front of it, and so the first place a length has to be validated against
the record size. It refuses a length that is not a whole number of records with
`-EINVAL` and a buffer the caller may not write with `-EFAULT`, both before a byte
is written. Those two refusals are checked in `user/fs.asm` rather than through
the shell, because the shell is typed at by a human who has no way to make a
mistake on purpose: the filesystem test asks for 24 bytes and gets `-EINVAL`, asks
for 16 bytes at an unmapped address and gets `-EFAULT`, and then asks for a whole
table and finds its own pid in the running state. Breaking the buffer check
produces `PANIC: unhandled cpu exception` — a kernel writing to a user address it
never validated faults at CPL0 — which is the difference between an unchecked
pointer here and a refused one.

The state numbers are written into the ABI as `1..4` instead of being taken from
the kernel's `State` enum's order. An enum's order is an implementation detail that
any reordering would silently change; a number in `specs/syscall-ofs.md` is a
decision that has to be changed on purpose.

One assertion was written, broken, and removed. A command that opens a handle
should close it, but `exit_current` closes everything a process leaves behind
(`specs/pipe.md` P12), so a leak inside the shell is invisible from outside: the
check happens after the process that would have leaked has ended, and eight
handles are more than one session of four commands can exhaust. The requirement
stays in the spec as an implementation rule; the break that showed it is
unobservable is recorded in `specs/shell.md` §5.1 next to the ones that are not.

#### 2.1.7 Threads, and the question two contexts ask at once

A thread is not a second kind of process. It is the same table slot with three
fields saying what it is: a `tid` of its own, a `pid` of zero, and a `group` naming
the slot of the process it runs in. The leader of a group is the slot whose `pid` is
not zero and equals its own `tid`; everything else about a process — its address
space, its handle table, its pid — belongs to the leader and is reached through
`group`. That one decision is what makes the rest small: `handles()` looks up the
group and returns *its* table, so the eighth handle is the process's eighth handle
and not the thread's, and `current_pid` returns the group's pid, so a thread asking
who it is is told the truth about the process rather than a number only the kernel
knows.

The address space follows from the same place. A thread is created with no
`space` of its own, and `prepare` loads the group's when the context is scheduled;
a process created by `fork` gets both a slot and a space, which is exactly the line
between the two. Nothing in the switch knows how many contexts a process has.

**The parts that had to be decided, not derived.** Three questions had no answer in
the code and each was answered in `specs/threads.md`:

- *Does a thread's exit end its process?* No, except for the leader, which owns the
  pid, the space and the stack the others stand in. The leader's exit therefore ends
  every other context in the group, and the test's last act is to create a thread
  that spins forever and then exit: if the group loop is missing, that thread
  prints and the boot test fails on a line that must not exist — no timeout, and a
  message that names the mistake.
- *Does a fault end one context or the group?* The group. A fault is a fact about
  the memory or the code, and both are shared; leaving three contexts running in an
  address space whose fourth just executed `ud2` would be a process with no way to
  know its own state is gone. The outcome recorded for the process is the faulting
  vector, so `ps` and the log agree about what happened.
- *What does `proc_list` show?* One record per leader, with the state of the
  process: running if *any* of its threads is running. A program that asks what is
  on the machine is asking about processes, and four records for four contexts would
  be four answers to a question about one.

**The handle table was the bug that would not show.** With one context per process,
`handles()` returning "the current slot's table" is correct; with threads it becomes
the same table four times and each context reads the file from its own offset. The
thing that makes it visible is a shared position: the test opens one file, seeks to
zero, and has the worker read a byte while the main thread then reads the next one.
A copy of the table gives both threads the first byte. Breaking the group lookup is
therefore caught by one line of output, and by the yield counters, because the
worker then takes a different path through its own code.

**The yield that has nowhere to go.** `thread_yield` returns zero whether it
switched or not, so a counter of calls proves nothing: the kernel counts the yields
that found a ready context and the switches it made, and the test's worker yields
only while the main thread spins on a flag. That pair is the assertion, and the test
prints both numbers. It is also why the counter is not incremented in the
no-ready-context case: a yield with nowhere to go is not evidence about a yield that
had somewhere, and counting it would make the two numbers disagree for a reason that
is not a bug.

**What a thread cannot do, and why it is refused rather than ignored.** A thread
cannot `fork` or `exec`. A `fork` from a thread would have to copy an address space
that other contexts are running in, and an `exec` would pull the memory out from
under them; both return `-EINVAL` before anything is allocated. `thread_setaffinity`
exists with a defined answer — zero for a thread of this process with bit 0 in the
mask, `-EINVAL` for a mask without it, `-ESRCH` for a stranger's tid — and stores
nothing, because there is one CPU to be affine to. The call is in the ABI so that
the programs written later do not have to guess what it will mean.

**Four create requests that must create nothing.** A refusal that leaves a context
behind is worse than a refusal: the caller never learns the id, and the table holds a
thread nothing can name. So `struct thread_req` is read as a whole before a slot is
taken, and the test checks each refusal — non-zero flags, an entry outside the code
window, a stack outside the window, a stack that is not 16-byte aligned, a request
block the caller may not read — and then checks the kernel's own count: five threads
created for five creates that were honoured, and not six.

### 2.2 Memory management

- Physical allocator: buddy plus per-CPU page cache.
- Virtual memory: per-process VMA tree; `mmap`, `munmap`, `mprotect`, `mremap`.
- Demand paging and COW `fork` (also used by snapshots and sandboxes).
- Typed slab allocator; Rust `Box`/`Vec` via `GlobalAlloc`.
- `madvise` subset, 2 MiB huge pages, memory pressure reclaim, in-memory
  compression (zram-like) — necessary for 2 GB machines.
- Accounting per *resource domain* (replacement for cgroups): RAM, CPU and IO
  limits per application.

#### 2.2.1 What the memory layer already does

[`specs/heap.md`](../specs/heap.md) is the contract for the heap.

- A bitmap frame allocator: one bit per 4 KiB frame, 1 = in use, starting fully
  allocated so only memory the firmware calls usable is ever handed out. It can
  also find a 2 MiB-aligned run of 512 contiguous frames, which is what the heap
  needs and what a 4 KiB-at-a-time allocator cannot provide.
- A kernel heap in its own address window at `0xFFFF_A000_0000_0000`, one PML4
  slot away from the direct map, growing 2 MiB at a time from those runs. Blocks
  carry a size header and a matching trailer, so `free` merges forwards and
  backwards in constant time and the block before any block is reachable without
  a scan.
- `#[global_allocator]` over it, so `Box`, `Vec` and `String` work — which is the
  point: the process table, the VMA tree and the driver registry stop being
  fixed-size static arrays.

The heap's self test is a deterministic pseudo-random sequence of allocations and
frees across 96 slots, each block filled with a tag and verified before it is
returned. It then asserts that the arena collapses back into exactly one free
block covering the whole window, that alignments up to 4 KiB are honoured by
splitting rather than by rounding, that a zero-sized request returns a pointer
`dealloc` accepts, that `realloc` keeps its contents, and that the arena did not
grow for a working set that fits in one chunk. That last assertion is not
decoration: a split that gives up on an alignment gap too small to be a block still
returns correct pointers, and the only visible symptom is an arena that quietly
grows to its 256 MiB cap while being almost entirely free.

#### 2.2.2 What user mode already does

[`specs/user-mode.md`](../specs/user-mode.md) is the contract for the ring 3
transition.

The kernel now runs a program at privilege level 3 and takes control back from it
two ways: a syscall that ends the task, and a fault the task causes. Everything
above the kernel will be a user process, so this is the point where the kernel
starts having to distrust its caller — the first syscall argument is the first
pointer that came from outside.

- **The window.** Code at `0x0040_0000`, data at `0x0060_0000`, stack at
  `0x0080_0000..0x00A0_0000`, each its own 2 MiB mapping. Code and data cannot
  share a page because one page cannot be both writable and read-only; the loader
  rejects an image that asks for it. `0x0000_8000_0000_0000` is the user limit and
  the bound every syscall pointer is checked against.
- **The loader** validates magic, class, encoding, machine, `e_phentsize` and the
  program header table's bounds before it maps anything; then it checks that every
  `PT_LOAD` segment lands inside the window, copies `p_filesz` bytes, and zeroes
  the rest, so a `.bss` starts at zero. Permissions come from the segment: code is
  executable and read-only, data writable and NX. It gives its frames back when the
  task ends, so a second run reuses the same memory rather than leaking it.
- **Entering** is an `iretq` that provides the user selectors, the task's own
  stack, and `RFLAGS.IF` set. **Leaving** is `sysretq`, which does not validate
  anything: the kernel sets `STAR` so the CPU derives the right selector pair, and
  it checks the return RIP itself, because a bad one faults at ring 0 with the
  program's address in `%rcx` — a user bug turned into a kernel panic.
- **The syscall path.** `syscall` does not switch stacks, so the entry stub saves
  the user's `%rsp` and switches to a static stack of its own before pushing
  anything; `SFMASK` clears `IF` so no interrupt can arrive while the kernel is
  still on the user's stack. The stub then saves the registers the compiled
  handler is free to clobber and restores them on the way out, so a syscall changes
  only `%rax` plus the `%rcx`/`%r11` the instruction itself consumes.
- **Errors are returns, not faults.** An unknown syscall number returns `-ENOSYS`;
  a pointer outside the window, past the limit or inside an unmapped page returns
  `-EFAULT`. A wild pointer that reached the kernel as a dereference would be a
  page fault at ring 0, and ring 0 faults still panic — the test program proves
  the difference by passing one on purpose.
- **`STAR` is the trap worth remembering.** `SYSRET` derives `CS` and `SS` from
  `STAR[63:48]` by adding 16 and 8 and does not check the result. Writing the user
  data selector there makes `CS` the TSS descriptor; the task then runs with a
  non-code segment, everything that does not touch a segment appears to work, and
  the fault surfaces much later at an address nobody can place. The kernel asserts
  the GDT layout at compile time and stores the base, not the selector.

The test program checks the kernel's claims from the other side of the boundary —
the syscall path, `getpid`, a zero `.bss` on a poisoned page, a writable data
segment, `-ENOSYS`, `-EFAULT`, register preservation and that interrupts are still
enabled — and exits with its own status for each failure, so a break names itself.
The rogue image executes `cli`, which is privileged, and must be stopped by the CPU
with a general protection fault; if the privilege level were not really 3 the
instruction would succeed and the kernel would see nothing.

#### 2.2.3 What the scheduler already does

[`specs/scheduler.md`](../specs/scheduler.md) is the contract. It replaces the
single fixed window with one address space per process, and the single
run-to-completion task with preemptive round-robin.

- **An address space is the kernel's own tables with the low half replaced.** The
  kernel runs in the top 2 GiB and reaches everything else through the direct map,
  so every address space has to contain the kernel exactly as the kernel's tables
  do. Copying the top-level entries and then giving the process its own low half —
  a fresh page-directory-pointer table and page directory — means the kernel is
  present and identical in all of them, which is what makes it legal to load `%cr3`
  anywhere in the kernel, including in the middle of a switch. The alternative, a
  second set of kernel tables per process, would mean the kernel could only run in
  the space it happened to be built for.
- **The virtual addresses of the window do not change between processes.** Two
  processes both use `0x0040_0000` and reach different physical memory. That is the
  whole mechanism of isolation, and it is why the loader now takes an address space
  instead of writing into "the" page tables.
- **Switching is the return from an interrupt.** Every process that is not running
  has an interrupt frame sitting on its own kernel stack. The scheduler picks the
  next one, loads its `%cr3`, and hands that stack pointer to the assembly
  epilogue, which pops the frame and `iretq`s. A new process starts from a
  fabricated frame of the same shape, so there is exactly one way back into a
  process and exactly one layout to get right.
- **Preemption comes from the tick.** Only the timer vector offers a switch; every
  other interrupt returns to whatever it interrupted. A program that loops forever
  therefore loses the CPU, which is the property the whole slice exists for.
- **Two paths into the kernel, one stack per process.** `TSS.rsp0` and the syscall
  stub's stack pointer are both set on every switch, because both land on the
  stack of the process that is running and there is only one place to say so. The
  arena they come from is one 2 MiB frame divided into 256 KiB slots.
- **A dead process is reaped only after `%cr3` has moved on.** Freeing the tables
  the CPU is still using is a use-after-free performed by the hardware, so the
  scheduler loads the next space first and destroys the old one second.
- **Three bugs this slice found, all of the same shape.** A physical address used
  as a pointer: `%cr3` holds one, and `user_pages_present` was dereferencing it
  directly — correct while every table was a static in the identity-mapped image,
  a page fault at ring 0 once tables came from the frame allocator. A partial
  context save: `ofs_sched_leave` restored `%rsp` and left the callee-saved
  registers holding whatever the last process had put in them, so a local the
  compiler kept in `%rbx` read back as zero. And a privilege bit: `iretq` refuses a
  code selector whose RPL says ring 0 while returning to ring 3, with the selector
  as the error code, before the process has run an instruction.

The self test creates three processes from one image and one from the rogue image,
runs them, and checks four things a reader cannot check by looking: each process
reads back its own pid from its own data page after the others have run at the same
virtual address; the timer preempted them without any of them asking; the rogue was
killed while the rest finished; and every frame the four held is back in the
allocator.

#### 2.2.4 The higher half

[`specs/higher-half.md`](../specs/higher-half.md) is the contract. The kernel used
to run at the physical address the loader copied it to, on a long-mode identity map
the firmware happened to leave behind. That worked, and it was the source of three
separate bugs in the scheduler slice: on an identity map a physical address and a
virtual address are the same number, so using one where the other belongs *works*
until the day a table comes from the frame allocator and it does not.

The kernel is now linked at `0xFFFF_FFFF_8000_0000` and loaded at physical 2 MiB.
The distance between the two is a constant, so an address is translated by
subtracting it — `kernel_to_phys` — and nothing else in the kernel is low.

- **The boot stub does the move.** It is the first bytes of the image, at its
  physical address, and runs before any of the kernel's own tables exist. It builds
  a page table with two mappings: the image at `KERNEL_BASE`, and the first 4 GiB of
  RAM at the direct-map base. It also identity-maps the image for exactly as long as
  it takes to execute the instruction after `mov cr3` — that instruction is fetched
  at its physical address, because `%rip` still points there. It then switches to the
  kernel's own stack (the loader's stack is above the direct map's low window), adds
  the direct-map base to the boot info pointer so the rest of the kernel sees an
  ordinary pointer, loads `%cr3`, and jumps high.
- **`paging::init` finishes the job.** It rebuilds the tables from the pools at the
  real image size, maps the direct map to the top of physical memory, and reloads
  `%cr3` — which deletes the stub's identity window for good. After this there is no
  mapping below the direct map that is not a user window, so a physical address used
  as a pointer is a page fault with a name on it.
- **The assertion is a read that must fail.** `paging: low memory unmapped` comes
  from reading `0x0020_0000` in the kernel's own high-half context and requiring the
  fault handler to skip it. A kernel that still had the identity map would read the
  bytes and say so; that is the one assertion a passing boot cannot fake.
- **A process's space has no kernel low half to copy.** Before the move, a process
  address space copied the kernel's own page directory for the first GiB, because
  the user window and the identity map shared it. There is nothing to share now, so
  `mem::address_space` builds an empty page directory for the low half and the whole
  first GiB belongs to the process.

The move was verified by breaking each claim, as the spec's §5.1 records: the
identity map back in `paging::init` makes the probe read instead of fault; a 1 MiB
load address puts a reserved bit into a huge-page entry and the jump triple faults;
writing a pool's virtual address into a table entry faults in ring 0 on the next walk;
skipping the stack switch, or dropping the stub's identity window, triple faults
before a single serial byte.

#### 2.2.5 Fork, wait, and the first block

[`specs/process-lifecycle.md`](../specs/process-lifecycle.md) is the contract. Up
to here every process came from a static image the kernel loaded, and a process
could only leave the CPU by ending. `fork` breaks both: it copies a *running*
program, whose state is in registers and on the stack rather than in a file, and
it needs a caller that waits, which is the first thing in the kernel that gives up
the CPU without ending.

- **The copy is eager.** Every mapped window frame is replaced by a fresh frame
  and 2 MiB are copied into it. Sharing the parent's frames would be cheaper and
  would be a fork that is wrong exactly until the first write; copy-on-write is a
  slice of its own, because a COW fault has to be told apart from a program's bad
  pointer. Permissions travel with the frame — `AddressSpace` records them per slot
  instead of deriving "slot 0 is code" — so a copy cannot quietly make the data
  page executable.
- **The child is entered through the same frame as everyone else.** `fork` builds
  an `InterruptFrame` from the syscall frame: same `%rip` (after the `syscall`),
  same `%rsp`, same callee-saved registers, same flags, zero in `%rax`. The child
  then `iretq`s into ring 3 through the ordinary return path. There is no second
  entry mechanism, which is what keeps "one layout to get right" true.
- **Blocking needed a second kind of switch.** A waiting parent has no interrupt
  frame — it is a Rust call deep on its own kernel stack — so `ofs_switch` saves
  the callee-saved registers and the stack pointer and enters the next process,
  which may be either kind. Resuming the parent pops that image and returns from
  the call that blocked. Mixing the two up is not a wrong answer but a wrong
  *shape*: a frame resumed as a continuation pops the frame as registers and
  returns to whatever happened to be on the stack, which is a page fault at
  address zero, in ring 0, in the middle of a switch.
- **The user stack pointer had to move into the frame.** It used to live in a
  global that the stub wrote on entry and read on exit. With one process that was
  fine; with a blocked parent and a running child, the child's last syscall
  overwrites the value the parent needs. `SyscallArgs` grew from 9 to 16 qwords and
  now carries every general purpose register and the user `%rsp`, which is also
  what makes `fork` able to reproduce the parent's registers at all.
- **A process that ends before its parent waits is a zombie.** Its frames are
  returned the moment it ends, so the "everything came back" claim holds at that
  moment, and only its pid and status survive. The pid cannot be reused until it is
  collected: a pid that named one child and later names another is a `wait` that
  reports someone else's exit.

The self test runs one program that forks. The child finds the marker its parent
wrote before the fork, overwrites it, and exits `0x42`; the parent checks it cannot
see that write, waits, gets the pid and the status back, and requires `-ECHILD`
from a second wait. The kernel asserts what the program cannot: the child's three
window frames are distinct, the parent blocked at least once instead of spinning,
and the frame count is back where it started.

One thing the test nearly missed is worth recording. The parent originally checked
that its `%rsp` was the same before and after its wait, and that check passed even
with the kernel keeping one user stack pointer for all processes — because the
child's stack page is a copy at the *same address*, so the wrong value is still a
valid stack in the parent. The child now moves 2 KiB down the stack after the fork,
and only then does the parent have something that can disagree.

#### 2.2.6 exec, and the order in which things are destroyed

[`specs/exec.md`](../specs/exec.md) is the contract. `fork` copies a running
program and `wait` collects it; neither lets a process become a *different*
program, so a system with only those two can never start one. `proc_exec` is the
third call of the triad and the only syscall that does not return on success: a
caller that sees a return value has been told the image is unchanged.

- **What survives is identity, not memory.** The pid, the parent, the table slot
  and the kernel stack stay; the address space, the window, every register and the
  old image go. A child that execs is still collectable by its parent, because it is
  still the same child.
- **The arguments are read while they are still the caller's.** A path
  (`/exec-child`) is looked up in the flat filesystem, and the entry it names holds
  the bytes of an image the kernel carries — the D12 bootstrap exemption, replaced
  by the VFS in P2 without changing the ABI — and `argv`/`envp`
  are copied into kernel buffers before anything is allocated. Reading them after
  the switch would read the *new* space's zeroed stack: a valid pointer to an empty
  string, which is the kind of bug that produces a program that runs with no
  arguments instead of a crash.
- **New space loaded, old space destroyed, never the other way round.** `%cr3` has
  to stop pointing at the old tables before they are freed, or the kernel frees the
  memory it is standing on. The new space is built, loaded and activated first; only
  then is the old one returned.
- **The entry frame is built in a static, not on the kernel stack.** Every other
  entry frame lives at the top of the process's kernel stack, and the process that
  is calling `exec` is *using* that stack: the syscall that got here is running on
  it. Writing 176 bytes over the frame that the current call is standing on and then
  returning into code whose locals may have been in that range is a self-inflicted
  overwrite, so the frame is assembled elsewhere and handed to the same
  `ofs_isr_return` path.
- **The argument block is Linux's**, so a Linux-ABI `_start` reads it unchanged:
  `argc`, the argument pointers, a null, the environment pointers, a null, then the
  strings, with `%rsp` 16-byte aligned above `argc` and at least 4 KiB of stack below
  it. The pid is passed as an argument string, because a register does not survive
  `exec` by design and neither does the page a global would live on.

The self test forks, has the child read its own pid into the argument list and call
`exec`, and then checks from inside the new image that the arguments arrived, that
the pid is unchanged, that the marker the previous image wrote now reads zero, and
that the register the previous image set is zero. The parent then asks for an image
that does not exist, requires `-ENOENT`, and checks it is still itself. The kernel
asserts what a program cannot: exactly one image was replaced, two calls were
attempted, and the frame count is back where it started.

Two of the deliberate breaks were rejected before they were recorded. Breaking
"`exec` never returns" by returning after the address space had already been
switched left the process resuming at its old `%rip` inside the *new* image, which
happened to be executable code: the test passed on one run and failed on another.
And breaking the argument copy by emptying the *path* failed with `ENOENT` before
the arguments were read at all — the right answer for the wrong reason. Both breaks
were rewritten until the failure was the one the requirement describes.

#### 2.2.7 A namespace, so a path means something

[`specs/ramfs.md`](../specs/ramfs.md) is the contract. `exec` had been resolving
paths against a table compiled into the kernel, which proved the mechanism and was
useless for anything else: nothing could list it, read it, or write it, and the
first thing a shell needs is to read a file whose name a user typed.

The slice is a flat namespace in kernel memory, seven calls, and one decision that
everything else follows from: **the entry owns the bytes, the handle owns the
offset.**

- **Two handles on one file, two positions.** `open` twice and each handle starts
  at 0 while the body is shared, so two programs can read the same file without
  taking turns. `fork` copies the table — same entries, same offsets — which is
  what makes a forked child start where its parent was, and a write by either one
  visible to the other.
- **A handle is an index into the process's own table**, not a capability that can
  be passed around: eight slots, `1..=8`, `0` never valid, and a closed slot
  answers `EBADF` instead of being reused by accident.
- **The bytes cost nothing until they are written.** A seeded file is a slice of
  the kernel image and is read-only by construction, which is also what makes
  `exec` safe to point at it: the loader hands the entry's bytes to the page
  mapper, and a body that a program could rewrite after the load would be an image
  changing under the process running it.
- **Every limit is a refusal, not a truncation**: 16 inodes, 8 handles, 64 KiB per
  body, 23 bytes per name. The test fills both tables and requires `ENOSPC` from
  the call that would have exceeded them, because a limit that silently truncates
  is a limit nobody can rely on.
- **Nothing is freed.** The bodies a program writes are never returned, because
  nothing can delete a file in this slice; the ceiling and the inode count are what
  bound the cost. That is stated in the spec rather than discovered later.

Three things went wrong in the build, and each is a mistake worth its own line:

- The table was allocated with room for sixteen entries and only ever had the root
  pushed into it, so the third seed panicked with "the seed set does not fit". A
  free slot has two shapes — one that exists and is unused, and one past the end —
  and only the second can happen while nothing deletes.
- `open` with `O_CREAT` made the entry and then looked for a handle slot. A call
  that fails because the handle table is full would have left behind a file nobody
  asked for, so the slot is found first and the entry made second.
- The seeded names were stored with the leading `/` that the table used to have,
  and lookups strip one leading `/`, so `exec` of `/exec-child` was `ENOENT` while
  the entry sat there under a different spelling. The namespace stores names; a
  path is normalised into one.

The test had its own two, and they were the same shape: a read at the end of a file
copies nothing, so the bad-pointer check never touched the pointer it was supposed
to reject, and three string literals compared with `streq` were not
NUL-terminated. Both were found by breaking the thing the check asserted and
watching the check pass anyway.

#### 2.2.8 Pages, promises, and the write that separates two processes

[`specs/cow.md`](../specs/cow.md) is the contract. Three changes arrive together
because they are one mechanism: the window's slots become page tables of 512
four-KiB pages, the stack starts as a *promise* rather than a mapping, and `fork`
stops copying and starts sharing.

**Why the page size is the whole argument.** With one 2 MiB mapping per slot, a
promise would be filled by the first stack push and the machine would learn
nothing: a program always touches its stack. At 4 KiB, the pages a program costs
are the pages it touched — a 3 KiB program is three pages instead of 6 MiB per
process. The price is one more level of table, and a fault for every page that
arrives.

**A page is a state, and the state is what the fault handler reads.** `Absent`,
`Promise { writable, executable }`, `Private { … }`, `Shared { … }`. The
interesting field is the one `Shared` keeps: it records the permissions a *private*
copy would have. A shared code page therefore keeps `writable: false`, so a write
to it is a permission violation that ends the process rather than a copy — the
shared bit says who owns the frame, and the recorded bit says what the segment
allowed. Without that, a fork would quietly make every code page writable.

**Frames are counted, not owned.** A byte per frame, two mebibytes of static for
8 GiB, the same bet the allocator's bitmap makes. Every frame starts at one;
`free` refuses a frame whose count is not one, so a shared frame cannot go back
through the wrong door; `release` decrements and only the last owner frees.
`clone_space` shares the parent's pages, retains each, and makes the parent's entry
read-only in the same pass — the parent is left holding a read-only page that the
TLB may still believe is writable, which is why the fork re-activates the parent's
space before returning to it.

**The kernel has to fill promises too.** A syscall receives pointers, and a program
is entitled to hand it a stack page it has never written; the kernel reads it
through the direct map, where a not-present page is a panic at CPL 0 and not a
fault. So every user range the kernel touches goes through `touch_user_range`,
which fills promises, and makes a shared page private *before* writing it, for the
same reason the fault path does: the program asked for the write, and the kernel
may not write a frame another space can see. The test's own clock is that page —
one side signals with a byte read out of a page no instruction ever touched, and
the other side's byte arrives on one. `exec` is the third such path: it writes the
argument block into pages the new image has never touched, and it files those
fills under the same counter and the same log line, so every page a process was
given has a line behind it.

**What the handler must refuse is as important as what it serves.** A page inside
a slot that no segment covers is `Absent`, and a page outside every slot is not
this process's memory at all; both end the process and log the address. Two
programs exist only to fault that way, because a process that is killed cannot
report on its own behalf: each prints a line, and the line it would print if it
survived must never appear.

Four of the first attempts at proving this changed nothing, and each was fixed
rather than recorded as a pass:

- A break that answered a fault outside the window by pointing at slot 0 page 0
  still killed the process — that page holds code, so the fault was never served.
  The program had to be written before the requirement could be observed.
- A break that filled an absent page and *still* returned "not served" answered
  the same way as before. The break has to answer, not just fill.
- The fill count was asserted as "at least two", so an extra count was invisible.
  It is now an exact number of pages the program can name.
- A break that removed one report line left the other path printing the same
  words, so the marker still matched. Both paths now go through one reporter.

#### 2.2.9 Four CPUs and one lock

[`specs/smp.md`](../specs/smp.md) is the contract. Every slice before this one was
allowed to assume `static mut` was safe and "the current process" was a single
thing; this is the slice where those assumptions become a sentence with a lock
around it.

**Starting a CPU is an architectural conversation and nothing more.** The MADT's
enabled processor entries are recorded by APIC ID in firmware order, so CPU `n`
is the `n`th entry. The boot CPU copies a position-independent real-mode
trampoline to a page below 1 MiB, sends `INIT`, waits 10 ms, sends `SIPI`, and
sends a second `SIPI` only if the CPU has not said it arrived. A bounded wait
turns a dead CPU into a message that names it instead of a hang. The trampoline
enables protected mode, PAE and long mode with the kernel's own tables and jumps
to `ap_main`. The temporary identity map it needs is removed once the last AP is
past it, and the removal is *probed*: a read of the page must fault, and the run
records the fault before it records the removal.

**What is per CPU is chosen once.** A 120-byte block found through `%gs` holds the
syscall stack, the user stack of the call in flight, the running context, the
lock depth, the idle stack and the scheduler continuation. Each CPU builds its own
GDT, TSS, three IST stacks and bring-up stack before it takes an interrupt; each
starts its own APIC timer. Only CPU 0 advances the wall clock, because four 100 Hz
timers summing into one counter would make a second last a quarter of one.

**One ticket lock, taken at the door.** `syscall`, interrupts and exceptions take
`KERNEL_LOCK` on entry and release it on exit, so ring 3 runs on every CPU and ring
0 on one at a time. The lock must not survive a context switch: a blocked process
is not in a critical section, so parking releases it and resuming takes it again.
Ownership is the per-CPU depth, not an owner field — a take by the CPU that
already holds it increments the depth, and only the last leave unlocks. That is
what makes "take at entry, release at exit" safe to write as a plain pair of
calls, including the paths that never return.

**The dispatcher now says when that pair is broken.** A ring-3 interrupt that
arrives with a depth is the first symptom of a release that never ran: the owning
CPU then believes it holds a lock no other CPU can take, every later take on it
nests instead of blocking, and the damage appears thousands of dispatches later as
a release at zero, in a frame that names nothing. The check costs one comparison
and one counter, it prints the vector and the depth before it panics, and the
summary quotes how many interrupts passed it — 482 on UEFI, 479 on BIOS — so "the
guard was reached" is a number rather than a branch nothing exercises. Breaking
the syscall path's release produced `vector 64 from ring 3 at kernel lock depth 6`
and the panic; removing the counter produced `no interrupt was ever taken from
ring 3: the guard proved nothing` (`specs/smp.md` §5.1).

**The test found the bug the rule existed for.** The scheduler loop now refuses to
run a context that reached it holding the lock, and that invariant caught `exec`
returning to ring 3 without releasing: one CPU would have carried the kernel lock
into user mode with no kernel frame left to release it. `exec` now releases before
`iretq`, and its return frame is per CPU because a second CPU may enter `exec`
while the first is still popping its frame.

The byte-count half of the lock test did not distinguish an unlocked pipe ring
from a locked one — the unprotected window is a sixteen-byte copy, too narrow for
this harness to overlap. [`specs/smp.md`](../specs/smp.md) §5.1 records that
honestly, together with the four other breaks that changed nothing; what the run
does prove is the per-CPU counters, the contended take, the missing owner check
and the empty CPU that must take work.

**A window, not a coincidence, and a deadline, not a hang.** The claim "the timer
preempted on more than one CPU" used to rest on how long three writes took: four
writers finished in a millisecond or two, leaving nothing ready to preempt except
on the CPU that happened to be interrupted. It passed for a whole slice and then
failed a CI run, which is the definition of a flaky assertion. The writers and the
spinner now wait in ring 3 for a fifty-millisecond window that the leader holds
open on the clock, so the state the assertion is about exists for five ticks
instead of for however long the writes take. Every wait in the test is bounded on
the same clock: a count that never arrives ends the process with status 198 instead
of spinning forever, because a test whose failure mode is a hang reports nothing —
and this test has hung twice for real reasons
([`specs/smp.md`](../specs/smp.md) §5.3).

#### 2.2.10 Boot budget and the stress run

P1 ends with a number and a loop, not with an opinion.

**The number.** `_start` reads the TSC as its first instruction, and the PIT's
10 ms window — already there for the APIC calibration — measures its rate. The
tick counter is the only clock the system had, so "how long did the boot take" was
a question nothing could answer; the tick's 10 ms grain is also why the boot looked
slower than it was. `boot: N us to P1 slice complete` is now measured from that
first instruction to the last self-test marker, self tests included, because those
are boot. Under KVM it reads **1.6–1.8 s** against the 2 s the specification asks
for — the spread is the host's, because under KVM the guest's clock is the host's —
and `scripts/test-boot-budget.sh` refuses a run over the line. CI does not
assert it: a TCG run of the same image takes ~19 s and says so, because the number
is a claim about the kernel's work and not about the emulator's speed.

**What still waits.** Nine fixed waits were on the old path; what is left is
listed in `specs/resilience.md` §3.6 with the reason each one is there. The tty
one is the interesting one: it was a 10 ms sleep per character, and it is now a
gate on machine state (`Ready`, `AfterBlocks(n)`, `AfterDrained`), pumped by the
scheduler loop, the timer, and the read path itself. Typing two characters went
from 4.5 s to about 50 µs — the cost of the machine being ready, not of a delay
somebody chose.

**The loop.** `user/stress.asm` runs pipe, fork, write, read, exit, wait, thread,
join, and every fourth iteration an `exec`, until the clock says the target has
passed. It runs on every boot (the build default is one second) and prints how many
times it managed it; the kernel, which is the only party that can see the
allocators and the table, compares free frames, heap blocks and free bytes, slots
and zombies before and after. Any difference is a panic that names the counter.
The target is a build parameter (`OFS_STRESS_SECONDS`), so the image that runs is
the image the log describes; `make stress` is the hour, `scripts/test-stress.sh` is
the same loop with whatever target you ask for.

**It paid for itself before it was finished.** Running the loop with four CPUs
found two SMP bugs that four slices of tests had not: `thread_yield` released the
kernel lock before it had stored its stack pointer, so another CPU could resume
the continuation it parked with *last* time — two CPUs on one kernel stack, which
under TCG panicked about half the time. And `create()` — the one table mutation
that does not arrive from a syscall, because a self test calls it directly —
took no lock at all, so an application processor could pick a slot up between the
state and the stack pointer. Both are fixed and recorded in
`specs/resilience.md` §5.2.

**The hour found a third, and it is the one that justifies the hour.** The first
full run ended after fifty minutes with the guest trying to execute address zero
in ring 0. A context ends on its own kernel stack; `leave` marked it dead and
called `finish`, which returned its slot to the pool — and then the CPU had still
to step off that stack through `ofs_sched_leave`. Another CPU was free to create a
context in the slot in that window, write a new entry frame at the top of the same
stack, and push its own frames down over the return address the dying context was
about to pop. The function's comment already said it ran "after the CPU has left
it"; the call site did not. Slots are now returned by the scheduler loop, which
runs on the loop's own stack, and `Process::release` panics if the slot still names
a CPU (`specs/resilience.md` §5.3). No unit test this system can write produces a
fifty-minute race, which is the whole argument for `make stress` being part of the
acceptance line rather than a nice-to-have.

**The third run passed, and the number is the verdict:**
`168 726 iterations, no failure` in 3 600 s, `frames 126475 -> 126475`,
`heap 4/2096016 -> 4/2096016`, `slots 0/0`, `zombies 0/0`. The two runs before it
had stopped at ~226 900 and ~102 000 iterations with a crash; this one stopped only
because the clock said so. That is what "resilient" means here: not that the loop
ran, but that it ran past the point where the last two versions died.

**The next run found a fourth, and it was mine.** Deferring the release was right
about *when* a slot may go back to the pool and wrong about what the slot says until
then. A thread of a process that is ending is retired while it is `Ready` — that is
what `T9` asks for — and `Ready` is exactly what `pick_ready` looks for, so another
CPU started a context whose address space had just been destroyed, in a slot the
dying CPU was about to hand back. Twenty minutes in, a CPU released the kernel lock
it did not hold, while another was inside `fork`'s copy-on-write. `defer_release`
now marks the slot `Dead` before recording it: what waits for the loop is the return
to the pool, and the slot stops being runnable the moment it is retired
(`specs/resilience.md` §5.4). The same round of testing found the boot harness
itself flaky — one boot in ten started the firmware and nothing else, because the
ESP is served from this repository's spinning disk — which is why the scripts read
their images once before booting.

Two assertions in the timer and the console were also found to be unfalsifiable
and were deleted rather than kept: a keystroke counter that nothing in the loop
could ever increment, and a reader count that was a literal `2` printed by the
kernel. `specs/resilience.md` §5.1 records both, and the count that replaced the
second one is measured.

#### 2.2.11 The memory a program asks for

[`specs/vma.md`](../specs/vma.md) is the contract. Until this slice a process's
low half was three windows the loader had chosen — `0x400000` code, `0x600000`
data, `0x800000` stack — and nothing could change them. `malloc` that grew,
`mmap` of a file, a mapping given back, a debugger listing what a process has: all
of it needed the list to be the process's, not the kernel's.

**The container came first, as its own commit.** A region is a base, a length, a
permission pair and one `Page` per page; the space holds an ordered,
non-overlapping `Vec` of them, and the fault path is a binary search instead of a
three-way slot choice. Permissions live on the region and are copied into each
entry when one is installed, so a region cannot disagree with itself. That commit
touched nothing functional and kept every marker green — which is what made the
second commit a small diff in a moved-into place.

**The allocator has no memory.** `mmap` walks the regions from the top of the
covered gigabyte and steps below every region in its way; each step strictly
lowers the top, so it terminates, and the highest gap is found without a free
list. The first version kept a `mmap_top` field, which was a second copy of the
answer: after a `munmap` in the middle of a mapping the field still pointed at the
old end, and the next `mmap` would have been placed into the hole it remembered
wrongly. Deleting the field deleted the class of bug.

**`munmap` gives frames back, and that is not free.** Removing a range clears its
entries and releases its frames; a range in the middle splits a region in two; and
a page table whose 512 entries are all zero is freed with its directory entry
cleared, so an `mmap`/`munmap` pair leaves the frame count where it started. The
table count is printed after every call, because it is the only witness to the
last part: a run that leaks two tables does not leak frames on the *next* run,
which finds them present at the same address and reuses them (§6 of the spec
records that break).

**What the program cannot see is asserted by the kernel, and what neither can see
is made bigger than the machine.** `user/vm.asm` maps, writes, reads back, splits
a mapping, kills two children — one that reads the hole, one that `exec`s a
program which never had the mapping — and gives everything back. The kernel
asserts the counts (four mappings, six removals, five fills, one copy, ten shared
pages) and the frames. Laziness is the hard one: a lazy `mmap` and an eager one
look identical from inside until the eager one runs out of memory, so the program
asks for **half a gigabyte on a machine with 128 MiB**. An `mmap` that allocated
its pages up front cannot answer that call, and the run says so — with the honest
limitation in the spec that on a machine with more than 512 MiB free the same
number would prove less, because the structure is the claim and the number is only
this boot's evidence.

**Two runs, because the heap never shrinks.** The first run of the program is a
warm-up: a 512 MiB mapping costs 131 072 `Page` values, 128 KiB of heap, and the
arena does not give it back. Comparing frames before and after *one* run would
then be a measurement of the allocator's first growth. The second run makes the
same requests against an arena that already has room, and only there does
"the frames came back" mean the ranges gave theirs back. Both runs' totals must
also agree with each other, which is the check that catches a leak of a constant
size the first run could hide.

**The breaks paid for themselves, and one of them taught a lesson about tests.**
Six requirements were broken, booted and reverted: eager fill (the 512 MiB mapping
answered `-ENOMEM`, exit 213), no empty-table free (seven tables instead of five),
no frame release (the program passed every marker — only the kernel's frame count
saw it), a clobbering `MAP_FIXED` (exit 214), a `munmap` that left the region
promised (the hole child exited 221 instead of faulting), and an `exec` that
copied the old space over (the `vmchild` read the parent's magic, exit 225). A
seventh attempt changed nothing at all: preserving only `Promise` pages across
`munmap` was invisible because the parent had already read the page and it was
`Private` by then. That is recorded in the spec, because a break that does nothing
is a fact about the test.

#### 2.2.12 A clock an interrupt cannot stop, a timer that stops when idle

Until this slice the kernel had one clock, and it was an interrupt count. `TICKS`
was incremented by the boot CPU's timer handler a hundred times a second, every
deadline in the kernel was a number of those ticks, and the timer self test
asserted — as a **feature** — that disabling interrupts stopped time. That is a
faithful description of what the code did, and it was wrong: a deadline met inside
a critical section was a deadline the kernel could not see until it left.

The clock is now the time-stamp counter. It was already there: `calibrate_tsc`
measures it against the PIT's 10 ms window at boot so the budget in
§2.2.10 has something to measure a boot with. `monotonic_micros()` reads it,
adds this CPU's offset, subtracts the reading taken at the first instruction of
`_start`, and multiplies in `u128` before dividing by that rate. `ticks()` is
that number over 10 000 — still 100 Hz, because the ABI, the log lines and every
existing deadline speak in ticks, and the unit was never the problem.

**The offset, and why it is measured the way it is.** The TSC is per CPU and two
CPUs' counters need not start together. The boot CPU writes its own `rdtsc()` into
a per-CPU slot immediately before the SIPI that starts an AP; the AP's first act,
before its GDT and before anything that might ask the time, is
`offset = marker - rdtsc()`. The trampoline's duration lands in the offset instead
of in a gap, so an AP's clock reads *behind* the boot CPU's by a few hundred
microseconds and never drifts. The AP prints the offset and its first clock reading
at the moment it announces itself online, inside the lock, and the boot asserts
that the offset is behind by 1 µs to 200 ms and that the three readings are the
same clock to within a second.

**What the timer kept.** Its remaining job is to interrupt a running ring-3
context, which on this hardware nothing else can do. It no longer advances
anything: `on_tick` counts this CPU's interrupts for the SMP test and returns.
`TICKS` is gone, and with it `specs/smp.md` M17's rule that only CPU 0 may advance
the clock — a rule that existed to stop four timers making a second last a quarter
of one. One TSC and one rate make that structural. The old assertion, "the wall
delta equals CPU 0's timer delta", compared a number with itself, and the
intermediate one — two independent clocks, the TSC and a 100 Hz APIC timer,
allowed two ticks of slack — asserted agreement between a clock and a periodic
ticker. Stage B deleted the ticker, so the assertion is now about the property
the one-shot timer exists for: one deadline, one interrupt. A twenty-tick wait
must show at least twenty ticks of wall time, at least one interrupt on the CPU
that armed it, and at most two — and the CPUs with no deadline must show none.

**Five breaks, and what each bought.** Counting interrupts again (the code the
slice deleted) turned the masked-wait assertion into `clock 0 tick(s)` and a panic,
207 assertions failing — every deadline in the kernel broke at once. Running the
timer at 200 Hz produced `20 tick(s) of wall time, 39 timer interrupt(s)` and a
panic; that break used to be invisible, because the wall clock *was* the timer
count. Giving every CPU offset zero produced `offset 0 us ahead` three times and
one failed assertion — while the clock readings stayed plausible, because QEMU
synchronises its vCPUs' TSCs, which is exactly why the assertion checks the sign
and magnitude of the offset rather than its existence. Writing the marker after
the SIPI instead of before it changed nothing at all: the offset is dominated by
the AP's start-up latency, not by where the marker sits around one register write,
and that is recorded as a break that does nothing rather than dropped. Finally,
measuring no offset at all made the AP's first clock reading panic with its own
name, 23 assertions in.

**The timer follows the deadline.** The periodic mode is gone. `LVT` is written
one-shot by three calls and nothing else: `arm_ticks(n)` for the remainder of a
wait, `arm_quantum()` for a preemption, and `mask_timer()` when a CPU has nothing
to run. A wait therefore costs one deadline instead of one interrupt per tick — a
twenty-tick wait takes one interrupt, and the log says so — and a CPU that parks
takes none at all.

**A parked CPU needs a way back.** Masking the timer is only safe if something else
can wake the CPU, so the slice added a wake IPI. Its vector is `0x50`, **not** an
interrupt slot, and that is a bug found by the boot: slots are `0x40..0x4F` and the
IO APIC computes a line's vector as `IRQ_BASE + irq`, so ISA line 1 — the keyboard —
owns `0x41`. The first version of the IPI took slot 1 and replaced the keyboard's
handler; the keyboard self test then injected nine bytes and saw none. The IPI now
has its own stub, its own vector and one job: interrupt a `hlt`. Every site that
makes a context `Ready` broadcasts it to the CPUs that are parked, and the idle
path makes the whole decision — work, machine state, deadline, parked mark — inside
one critical section, because a CPU that looked at the table, released the lock and
only then halted could miss the last context ending elsewhere. It did: the first
version hung the boot with every slot free and the boot CPU parked.

**What idle looks like in the log.** `timer: 10 tick(s) idle, 0 of 3 parked cpu(s)
took a timer interrupt, 3 parked with the timer masked` is the claim as a
measurement: a hundred milliseconds with nothing to run, and no CPU took a tick it
had no deadline for. The wake line follows it — every parked CPU answering an IPI —
because silence is not death. Both are asserted, and the local APIC's mode bit is
asserted too, since parking masks the LVT and a periodic timer is otherwise
invisible: a break that restored the periodic bit and disabled that one assertion
passed the whole boot.

**A bug this slice found.** `sleep_millis` divided milliseconds by `TICK_MICROS`,
the length of a tick in *microseconds*, so `(100 + 9999) / 10000` was one tick:
every millisecond sleep in the kernel was ten times shorter than it said. Nothing
noticed while the clock was an interrupt count, because the idle interval was still
silent and still had zero interrupts — only its length was wrong. The idle test
prints the length, and asserts it, and the conversion is now `TICK_MILLIS`.

### 2.2.13 A disk, before there is a filesystem

The layer under OFSFS is three things and no more: numbered sectors, a way to know
that a write is durable, and a partition as a device with an offset. Everything a
filesystem needs and nothing it does not (`specs/block.md`).

**virtio-blk, one request at a time.** The driver walks the PCI capability list for
four memory-mapped areas — common configuration, notifications, interrupt status,
device configuration — offers an empty feature set except `VIRTIO_F_VERSION_1`,
brings up one eight-descriptor queue, and polls the used ring after every request.
A request is three descriptors: header, data, status. `flush` is a fourth request
type and never a write of zeroes; a write that returns `OK` means the device has
the bytes, and only a flush says the medium does.

Three things only a boot could teach, all of them in the spec's break table now:

- **A 64-bit BAR is not a 32-bit one.** Bits 2:1 of a memory BAR's first dword read
  `00` for 32-bit and `10` for 64-bit. q35 puts the modern virtio control area above
  4 GiB, so a driver that reads `10` as "32-bit below 4 GiB" finds base zero and
  reports a device with no control areas at all.
- **The direct map is RAM, not MMIO.** A BAR at `0x00000080_00000000` is not mapped
  by it, and touching it is a page fault inside a driver that has not printed
  anything yet. The window the capability declares is mapped first; SeaBIOS places
  the same BAR below 4 GiB, so this is a fault the UEFI path takes and the BIOS path
  cannot demonstrate — one of the few places the two firmwares differ in behaviour
  and not only in timing.
- **A request bigger than the frame is split.** The GPT entry array is 16 KiB and
  the data frame is 4 KiB, so the driver carries eight sectors per request and
  loops. Refusing the larger request made every table on every disk unreadable while
  the arithmetic was perfect.

**The table, checked in the contract's order.** The protective MBR first, then the
primary header: signature, size 92, its own CRC over the header with the CRC field
zeroed, then the entry array's CRC. A header that fails any of those is replaced by
the backup at the last LBA, checked the same way, and the log says which one was
used. An entry that runs past the device is reported and skipped, never clamped: a
clamp turns a wrong table into a partition that looks plausible.

**A partition is a device.** `PartitionDevice` holds the underlying device, the
partition and the offset, implements the same five methods, and range-checks in the
partition's own numbering. It names itself `vda0`, not `vda`: an error that named the
disk and not the partition sends a reader to the wrong place on a disk with four of
them. The self test reaches the disk only through it — the magic, the partition's own
last sector, and a read one sector past the end that must be refused. That last one is
asked for on purpose, because the sector past this partition's end is the gap before
the next and the disk would hand it over without a word.

**The hash, and why it came before the mount.** The superblock's checksum is BLAKE3,
so there was no verifying a filesystem block without one. The kernel implements the
default hash only — 1024-byte chunks, 64-byte blocks, an unbalanced binary tree — and
boots by checking four of the published vectors: the empty message, exactly one
chunk, one byte into the second chunk, and a ragged 31 KiB tree. The third is the
one that matters: it is the first length that needs a parent node, and the first
version of this code had the parent's block length at 128 instead of 64 and passed
the first two. The writer in `scripts/mkdisk.py` is separate code that checks six
vectors, and the 64 KiB superblock is the length no vector file contains — that one
is checked by the two implementations agreeing, which is the only thing that can
check it.

**The mount.** `ofsfs::mount` is the first code in this kernel allowed to believe a
block, and it earns that in a fixed order: the checksum, the magic, the version, the
block size, then `block_count` against the device (`specs/ofsfs.md` F1). Then the
copy rule: both copies are read, always, and the higher generation that verifies
wins (F2). Then the feature word: a filesystem that uses a bit this kernel does not
implement is refused rather than read (F3). Nothing is written, so a disk the
firmware or another kernel has touched can be mounted safely (F4).

Two properties of that order are worth the prose. First, a copy that fails its
checksum is never asked for its generation, because a generation read out of an
unverified block is a number a damaged sector chose. Second, the order decides the
*diagnosis*: a magic byte damaged without the checksum being recomputed is a bad
sector and the log says `its checksum does not match`; a block whose checksum is
recomputed over a wrong magic is a foreign filesystem and the log says `not a
superblock`. Swap the two checks and one damaged byte gets reported as the other
thing — which the break table records, because it was done.

**The walk, and what makes "walked" a check.** A mount that verified one block could
print `mounted` about a filesystem whose trees are rubble, so `ofsfs::walk` descends
all four of them — the root tree, the subvolume tree, the free-space tree, the
pending-free tree — before the word is printed (`specs/ofsfs.md` F10, §7.2). Every node
is checked before any of its bytes is used: the checksum; that its kind and its level
agree with each other; that its level is one less than the level it was reached at;
that every item fits inside the block; that its keys are strictly increasing and their
pads are zero; that every key lies in the range its parent routed to it; that its
generation is not newer than the superblock that names the tree; and that no block is
reached twice within one tree — the last of those being the difference between a walk
and a hang, since a child that points back at its ancestor is a cycle. Then, per item,
the type: a value shorter than its type's fixed part, or longer where the format fixes
the length, is refused, as is a type this kernel does not implement and a type the tree
does not hold.

The walk is iterative on purpose. A node is 64 KiB and the kernel's stack is 16 KiB,
so a recursive walk would spend one block of stack per level, and the level is exactly
the number a damaged disk controls.

Fourteen of those rules were then removed one at a time and the image that exists to
break them booted against the hole. Twelve of the fourteen let the corrupt tree mount,
which is what a missing check looks like; the checksum's absence did not — the parse
shifted and a *different* rule refused, with the wrong diagnosis; and the item bound's
absence **panicked**, which is the one check whose loss is not a wrong answer but a
read past the buffer. Two of the rules turned out to cover for each other: the visited
set's image, a child pointing back at its ancestor, is refused by the level rule first,
so the visited rule needed a second image where the levels agree — one empty leaf
reached by two children, inside any range, at the right level, and visible only as a
block counted twice. `specs/ofsfs.md` §7.3 is that table.

**What a walk costs.** The boot's disk used to be two blocks — the superblock's two
copies — and is now ten: the eight nodes of its four trees are read through the same
partition device, 16 requests of 4 KiB each, so the walk measures 48 065–51 552 µs
over three runs against the mount's 9 772. The walk is inside the boot budget with it,
which is the honest position: a product boot reads its filesystem's metadata, and the
number should say so.

**The image grew a tree so that the counts mean something.** `scripts/mkdisk.py` used
to write four zero roots, which is a legal filesystem and proves only that a function
was called. It now writes a root tree three levels deep — one root, two internal nodes,
three leaves, five inodes and four dirents — so a walk that handled leaves only fails
here, and a walk that assumed depth 1 fails on the first child. A host-side reader
written from `specs/ofsfs.md` §7.1 alone printed the same counts before the kernel was
asked, which is the same two-implementations-agree discipline the checksum got.

**The read path asks the questions a mount only promises to answer.** A filesystem that
walks is a filesystem whose trees are well-formed; it is not one anybody can read a file
from. The second half (`specs/ofsfs.md` F17–F23, §7.4) resolves a path one component at
a time — the name's FNV-1a 64 for the key, the name bytes as F9's tie-break when two
names collide — and reads a file's bytes from its extents, tiled, with a hole that reads
as zeroes and a gap that is refused rather than read as zeroes. A lookup verifies every
node it touches with the walk's own `load`, so there is one definition of what a node
must satisfy and not two, and the line a fault prints names the file that needed the
block: `ofsfs: /hello.txt: block 12: its checksum does not match`. Four refusals are
asked for on purpose on a healthy disk — a path through a file, `..`, and a directory's
bytes — because a boot that never asks for a refusal never proves the check exists.

A read has to be bounded by what it can hold, and the bound is not the file's: `size` is
four bytes of a block a damaged disk can rewrite, and the reader sizes its buffer from it
before an extent has proved anything. F23 refuses a size larger than the filesystem or
than the arena, which is the same argument F19 makes about an extent's `count` one level
down, and the break table records what its absence does — `Vec::with_capacity` asks the
allocator for the terabyte the disk claimed, and the panic that follows cannot even print
the number, because the allocator's message is formatted and this kernel's handler prints
static ones. A file is still read whole into one `Vec`, so what this version can read is
bounded by the arena rather than by the file; a window is what removes that, and it is
the VFS's `read(2)` that needs one (`specs/ofsfs.md` §10).

The image grew a fourth file so the hole is tested and not described: `sparse.bin`,
65 539 bytes, one data block and one hole, so the boot prints the three bytes before the
hole, the three after it, and the hole's own three zeroes. Writing it is what produced
two of the rules: a dirent's `ftype` has to agree with the inode's `mode` — two answers
about one file, one of them a lie — and a key is a claim about the name, so an entry
keyed below its own name's hash is an entry no lookup can ever find.

Seventeen of the read path's rules were then removed one at a time, as the walk's had
been, and the image that exists to break each was booted against the hole
(`specs/ofsfs.md` §7.5). The results are less uniform than the walk's and worth the
space: the extents-tile rule's absence does not refuse at all — `sparse.bin` reads
`48656c` where `4f4653` belongs, a file whose first bytes are somebody else's; the
end-of-file gap rule's absence turns an 18-byte file into an empty one while its size
still says 18; the name-length rule's absence **panics**, the third check in this project
whose loss is a crash rather than a sentence; the size rule's absence is a crash too, and
the worst of the four, for the reason argued above; and the hole's-`phys` rule's absence
changes no byte at all, because it is a statement about the disk and not about the read.
Three of the seventeen have no image, because F22's refusals live on a healthy disk:
removing one does not unmake a refusal, it lets a question through that should never
have been answered.

Three of the seventeen came out of writing the tests rather than out of the code. A file's
extent tree is a tree like any other and a fault in it has to name *it* — the first
version passed the string `root` down both descents, so an inode in a file's data tree
was reported as `an inode in the root tree, which does not hold one`, the one line whose
job is to say where the damage is saying the wrong place. And a damaged disk chooses an
extent's `count` as freely as it chooses anything else: without a bound against the
blocks the file has left, an 18-byte file whose extent claims five blocks is read as if
the claim were true, and a count of four billion would ask the allocator for 256 TiB
before the medium was touched — except that it cannot, because the filesystem-bound check
adds `count` to `phys` first. That asymmetry is written down in the table rather than
smoothed away: the two rules cover the same field from different sides, and the image
uses five because four billion never reaches the rule that exists for it. The third is
the same argument one level up, and needs no second telling: a file's `size` is a number
the same disk chooses, and the reader sized its buffer from it before an extent had proved
anything, so a terabyte inode was a terabyte allocation. That is F23, and the image that
proves it is a terabyte on a filesystem of eight megabytes.

**The writer's first block is checked against the host's writer.** A commit is only as
good as the bytes it writes, so the encoder came before the commit: `ofsfs::write` builds a
leaf in a 64 KiB buffer, refuses a pad that is not zero, a key that is not after the one
before it, and items that do not fit, and seals the block with the checksum the walk will
check when the file is read back. The evidence that it builds what the format says is not
its own reader: a leaf of two extents at generation 7 is 128 bytes with checksum
`16875adba41edd5e`, and `scripts/mkdisk.py` computes that number from its own code — the
same agreement the BLAKE3 vectors get, applied to the block layout.

**The allocator reads the free space before anything writes to it.** A tree of runs is a
tree of intervals, and an interval can be wrong in ways a checksum cannot see: empty,
starting inside the superblock's own two blocks, ending past the last block, or overlapping
the run beside it. F13a refuses each by name and, more importantly, refuses to allocate at
all — a filesystem whose free space contradicts itself is one whose next write corrupts it.
F13b asks the same question of the pending set, because a block that is free now and pinned
by a snapshot is a block that would be handed out twice. The five breaks are in
`specs/ofsfs.md` §8.1, and two of them are why the rule is not decoration: with the
boundary check removed the allocator hands out `blocks 126..136` on a filesystem of 128
blocks, and with the superblock check removed it hands out `block 1`, which is the
secondary superblock.

Allocation itself is first-fit with splitting over the runs read once per transaction, and
the boot asks it the four questions that make the arithmetic observable: one block from the
front of a 112-block run, five more, a request one block larger than what is left (refused,
with the free space unchanged), and then the rest, after which the list is empty. The
questions run after the budget line with the read path's, for the same reason: a boot reads
its filesystem, and a boot does not ask an allocator what it would hand out.

**A commit writes a file, and the next boot finds it.** The transaction is F15's order:
every new block first — a data block, the file's extent leaf, the rebuilt root tree, the
new free-space leaf — then the superblock copy that names them, a flush, the second copy, a
flush. The file is then read back through the read path after a second mount, which is the
only evidence that matters: a commit that wrote blocks a reader cannot find passes every
count and is still useless. The root tree is rebuilt whole rather than path-copied, so a
commit costs the tree's height in blocks per insert instead of one, and a rebuild collapses
what the image built deep on purpose — eleven items fit in one leaf, and the second mount
says `3 nodes, 14 items` where the image's own mount said `8 nodes, 11 items`.

Two bugs came out of running it rather than out of reading it. The second commit built on
the superblock the first one was given, so both wrote generation 2 and the snapshot's roots
— read before the file existed — silently undid the file; `Tx::finish` now returns the
superblock it committed and the next transaction builds on that. And the kernel outgrew the
BIOS image's 2 MiB reserve by carrying 1.6 MB of debug sections the loader never reads, so
the image now gets a stripped copy (643 KB) while the target binary keeps its symbols.

**And the rollback is the other half of the snapshot.** F12's operation is one insert into
the subvolume tree: the root subvolume's record is pointed at the snapshot's root and
generation, no block is copied and none is deleted, and the blocks the file used stay
reachable from the snapshot that named them before the file was written. The boot asks the
three in the order that makes the last one mean something — snapshot at generation 2, file
at 3, rollback at 4 — and the second mount reads `6 nodes, 9 items` while the read path
says `/written.txt: no entry named "written.txt" in inode 1`. Three commits cost 625 362 µs
in the run that measured them, which is 1.8 s of boot plus the writer, and the writer is
outside the budget for the reason the flush always had.

**A commit does not leak what it replaced.** A whole-tree rebuild leaves the previous tree
untouched and unreachable: copy-on-write's price. Those blocks are not free, because a
snapshot taken before the commit can still reach every one of them, so they go into the
pending-free tree keyed by the freeing generation and wait. A run is released only when its
generation is below the floor, and the floor is the higher of two statements — what the live
subvolume records say, and what the superblock records as `oldest_live`. The boot's own image
sits at a floor of 1, so nothing is released and the second mount counts three pending runs;
an image that names `oldest_live: 5` releases the six blocks the file's commit orphaned and
says so: `6 pending blocks came back at generation 4, and 0 still wait for a snapshot`. The
bug this guards against is the one that only shows up later — a floor that never rises turns
a filesystem that commits into one whose free space only shrinks.

**A handle keeps the offset, and that is the whole of a file interface.** `open` resolves a
path once and returns the inode, the size and offset 0; `read` reads from that offset and
moves it; a read at the end returns zero rather than refusing. The boot asks it in the shape
that makes the offset observable — three reads of eight bytes from an 18-byte file come back
8, 8 and 2, and the third is the case a reader that insisted on filling its buffer would have
refused — then a fourth read that returns 0. The handle deliberately keeps no extent root:
it carries the inode number and the reader resolves it on every call, because a root kept
across a commit is a read of somebody else's blocks, and this slice commits.

**A snapshot is a call, and the call's id is a number the medium already has.** `snap_create`
and `snap_activate` are the first two syscalls that reach the filesystem on the disk, and
they found two bugs the self tests could not: the id they returned was the generation the
commit was about to write, while the record stores the generation of the tree it points at —
so a snapshot made at generation 2 answered 2 and the record said 1, and nothing could find
it again; and a name that already existed came back as success, because the commit path
treats a duplicate as a no-op. The first is fixed by reading the id back out of the record,
the second by refusing before the transaction. The third is the same bug one level up and the
worst of them: `commit_self_test` never put its committed superblock back into the mount, so
the test that ran after it rebuilt from generation 1 and silently replaced the three commits
before it — visible only as generation numbers going backwards in the log.

**A package is read by the kernel that has to install it.** `scripts/mkpkg.py` writes a
`.ofs` container — fixed header, canonical CBOR metadata, TOML manifest, `ofsarc` payload,
SBOM — and the kernel reads the same file through `storage::pkg::Header::read`, printing the
four numbers the format publishes (`specs/pkg-ofs.md` §8.1): 652 bytes, metadata at 64,
manifest at 320, payload at 527. Two implementations of one layout agreeing on one file is
the same evidence the checksum vectors give, and the only kind available while the kernel is
also the only thing that can install what it reads. A reader that disagreed would install
somebody else's bytes under a valid name.

**An install is a file on the medium, and the next boot's listing says so.**
`storage::install_self_test` takes the package the kernel carries, makes `/system` if it is
not there, walks the payload, and writes the objects with `create_in` — the same commit path a
test uses — then reads one back through the read path, because "installed" must be a claim
about bytes and not about a return value. Each file is stored as `obj-<hash of its content>`
inside that directory, so an object already on the medium is reused and never written twice:
the boot installs the package, then installs it again and says `nothing to write, 2 object(s)
were already there`.

Making a directory is a writer feature that only existed as a reader's expectation until now:
`commit::create_dir` allocates an inode with mode `0o040755` and a dirent of type 2, and the
read path resolves `/system/obj-…` through it without any change — a node the writer never
made was a case the reader could never be asked about.

The payload walk found a real disagreement: the reader took `file_count` as a varint where the
format says `u32`, and answered `the payload ends inside a record` for a payload that was
correct. The writer was right and the reader was wrong — the direction a cross-implementation vector
exists to catch, and the reason the vector is a file both sides read rather than a description
both sides interpret.

What the install does not do is in `specs/pkg-ofs.md` §8.3 rather than left to be discovered:
no content-addressed store, no app view, no sandbox definition, no signature check, and a
package with more than one payload file is refused by name instead of half-installed.

**What a damaged disk proves.** `scripts/test-storage.sh` boots fifty-three of them: the
fifteen this slice's earlier commits needed — bad header CRC, bad array CRC, missing
signature, no primary header at all, an ordinary MBR, an entry past the end, a damaged
superblock copy, both copies damaged, a wrong magic with a valid checksum, a wrong magic
with a stale one, a version 2, a 4096-byte block size, a block count that is not the
device's, an unknown feature bit, and a secondary copy that is newer — eighteen images
of the trees, one per check a walk makes, fourteen of the read path, one per rule a
lookup or a read keeps, five of the allocator, one per way a free run can lie, one whose floor releases what a commit freed, and two boots of one disk. Each
asserts the line that names the problem and that the boot went on to finish; each tree
case is built wrong and then
sealed, so its checksum verifies and the check named in the test is the one that fires.
The tree cases also assert what must *not* be there: `mounted read-only`, because a
refusal that still printed it would pass on its fault line alone.

This is where the slice found that **EDK2 repairs a corrupt primary GPT before the
kernel runs**, so an earlier version of that test was reading a disk the firmware had
already fixed. The refusal test boots SeaBIOS, which does not touch the disk; the
coverage of the damaged cases is a property of the firmware and had to be discovered,
not designed.

It is also where the suite stopped throwing its evidence away. One run at host load 5.6
reported `entries-crc` as a panic; the same case boots clean three times in a row on an
idle machine, and the log that would have said which panic it was had already been
overwritten by the next case, because the suite reused one file for forty-seven boots.
A flake with no evidence is a flake somebody guesses about, so every failing case now
keeps its own `build/storage/fail-<name>.log`, the run prints them all instead of the
last one, and the host's load is printed before the first boot. The same file taught a
second lesson the hard way: bash reads a script as it runs it, so editing `test-storage.sh`
while it is booting dislodges every line after the edit — one run reported a broken case
with a zero-byte log because the edit had shifted the QEMU invocation, and the case booted
correctly the moment it was run on its own. A suite is a file being read, not a program that
was loaded. And the file had a third fault of the same family: its `fail` check sat above
the persistence section, so those five assertions could print `FAIL` and the run still
exited 0 — a test that reports a failure and passes anyway is worse than no test, because it
teaches a reader to ignore the word. The check now comes after the last assertion the run
makes, and a persistence failure keeps its own log like every other case. The cases are emulated,
not accelerated: a busy host can make the kernel's own timer test fail, which is a fact
about the machine and not about the disk, and the number beside the failure is what lets
a reader tell the two apart.

**The read sits inside the boot budget and the write does not, and the difference is
what the number is for.** Through the first two commits every storage line came after
the budget marker: a flush is 462 758 µs of the guest waiting on the host's medium,
against 27 510 µs for the whole read path, and inside two seconds that wait pushed the boot over the clause three
runs running. With the mount, the boundary moved, because a product boot really does
read its root filesystem before it is finished — the hash's vectors, the table, both
superblock copies and the mount now run in step 7c, before the marker, and only the
scratch write stayed behind it. A boot reads its disk; it does not write a scratch
sector to prove a driver works.

That cost 27 ms — the table, both superblock copies and the mount, at half a
millisecond per request — and it arrived when the boot had three milliseconds of room
under the clause. The obvious fixes were both wrong: taking the read back out of the
budget would have meant the number never measured the thing a product boot does, and
shortening a self test to make room would have bought margin with coverage.

So the boot was measured step by step, and one of the lines in it was not a test but
a bug. The masked-clock test needs a wait no interrupt can end, so it spins instead
of halting; the spin was an iteration count (`millis * 2_000_000` turns), which is a
statement about the CPU and not about time. It **took 279 ms to wait the thirty it
was asked for** under KVM, and 11.19 s under TCG. The test asked whether the clock
had moved — it had — and nothing asked whether the wait had lasted what it claimed.
Waiting on the same clock the budget is measured with, and asserting the wait
(30 000–45 000 µs), took 468 ms out of the boot and put in a number where a claim had
been (`specs/tickless.md` §3.7.1, T21).

The read path's ten *questions* then pushed four runs over the clause on their own, and
the answer was the one the writer had already given: a boot reads its root filesystem —
the table, both superblock copies, the mount and the walk stay inside the number — and a
boot does not ask whether a hole reads as zeroes. Those probes moved out, next to the
writer, and the line they print says what they cost: 125 017–136 493 µs across the runs
measured for it. An earlier set reached 335 478 µs, three times as much, because this
repository lives on an external HDD and the first probe of a cold image pays for the
whole track. Moving the boundary did not hide the cost; it put a number where a claim had
been, which is the same move the masked-clock test needed.

The boot now measures 1 812 068–1 956 927 µs over six runs at host load 1.41–1.84, with
the mount and the walk inside it and 43–188 ms of room. The margin is thinner than it was
because this host is busier than it was: three further runs at the same load went to
2 215 625–2 345 624 µs while a browser's renderer held one core, and the difference between
those and the six is the machine and not the kernel. The allocator's own questions cost
11 185–12 232 µs, which is where they belong: outside the number. The margin is still printed as a
range with the load beside it on every run: the argument for measuring it was never that
the number should be close.

**A machine with no disk still boots**, which is what a live image needs: the self
test prints `storage: no virtio-blk device` and the boot proceeds. The stress run is
the one that asserts it, because every other boot carries a disk and therefore proves
the present branch.

### 2.3 Scheduler

What ships in P1 is above: round-robin over one shared table, every CPU pulling
from it, no priorities. What P2 adds:

- One runqueue per CPU with work stealing.
- Classes: `idle`, `normal` (EEVDF-lite), `realtime` (FIFO/RR, reserved for
  audio and the compositor).
- Nice levels −20..19 plus `cpu.weight` per resource domain.
- Latency: preemption points inside the kernel; no long-held locks on syscall
  paths.

### 2.4 IPC and capabilities

- **Ports** (endpoints) with message queues; handles (fd, memory, port) can be
  transferred between processes.
- Zero-copy shared memory (`shm_create`, `shm_map`).
- Every resource access requires a capability such as
  `cap.fs.read:/apps/x`, `cap.net.out`, `cap.input.global`, `cap.camera`.
- Futex-compatible wait/wake because glibc and ART require it.

### 2.5 VFS

| Filesystem | Target status | Why |
|---|---|---|
| `ofsfs` | native, read-write, snapshots | system filesystem |
| `ext4` | read (P3), write (P5) | dual-boot and reading Linux disks |
| `FAT32` | read-write | ESP, USB sticks |
| `exFAT` | read (P6) | large removable media |
| `iso9660` | read | installer and live media |
| `tmpfs`, `procfs`, `sysfs`, `devfs` | native | Linux ABI requirements |

### 2.6 Driver priority

| Phase | Drivers | Purpose |
|---|---|---|
| P1 | GOP/VBE framebuffer, PS/2 keyboard, 16550 serial | shell |
| P2 | PCI/PCIe, ACPI, AHCI, virtio-blk/net/gpu | QEMU plus real laptops |
| P3 | xHCI, USB HID, NVMe, RTC | real input and storage |
| P4 | Intel i915 (KMS subset), AMD amdgpu (KMS subset), HDA audio | old GPUs |
| P5 | e1000e/rtl8168, WiFi (subset), thermal and battery | mobility |
| P6+ | additional userspace drivers as needed | long term |

GPU drivers are the heaviest part of the project. The staged strategy is in
[`04-GRAPHICS.md`](04-GRAPHICS.md) §1: a dumb-buffer path that works on every
GPU comes first, acceleration later.

### 2.7 Networking

- The TCP/IP stack lives in **userspace** (`ofs-netd`); NIC drivers are
  userspace servers. Network bugs must not panic the kernel.
- The kernel provides the Linux socket ABI and forwards to `ofs-netd` over a
  shared ring.
- IPv4/IPv6, TCP, UDP, DHCP, DNS; TLS in the C library, not the kernel.

## 3. OFSFS — copy-on-write filesystem with snapshots

One mechanism for packages, sandboxes, rollback and atomic updates.

- COW B-tree, per-block checksum (truncated BLAKE3), 64 KiB blocks.
- **Subvolumes:** `/system`, `/apps`, `/state`, `/home`.
- **Snapshots:** O(1) per subvolume, read-only or writable.
- **Reflink/clone:** instant installation of packages.
- **Transparent compression:** fast LZ4-like for system data, zstd-like for
  user data.
- **Optional per-block dedup:** valuable when many Android and Windows
  applications share the same runtimes.
- **Scrub and self-heal** where redundant copies exist.
- Operations `snap create|list|delete|activate` are used by `ofs-snap` and by
  `ofs-store` (a package transaction is: snapshot, apply, commit, prune).

## 4. Init: `ofs-init` (PID 1) — no systemd

### 4.1 Model

- Units are declared in TOML with explicit dependencies (`after`, `requires`,
  `wants`) forming a target graph, not runlevels.
- Socket activation, watchdogs, restart policies, per-domain resource limits.
- Structured logging to `ofs-log` (ring buffer plus files). A journal-compatible
  read API is exposed for software that expects it.

```toml
[unit]
name = "ofs-audiod"
exec = "/system/bin/ofs-audiod --socket /run/audio/socket"
after = ["ofs-udev", "ofs-log"]
requires = ["ofs-log"]
restart = "on-failure"
domain.cpu_weight = 200
domain.mem_max = "64M"
caps = ["cap.device.audio", "cap.ipc.audio"]
```

### 4.2 Required services, and why

| Service | Function | Why it is required |
|---|---|---|
| `ofs-udev` | device manager, **uevent netlink-compatible** socket | libinput, Mesa and KWin subscribe to udev uevents |
| `ofs-dbus` | D-Bus bus daemon plus client ABI | Plasma, portals and logind are all D-Bus |
| `ofs-logind` | seats and sessions, `org.freedesktop.login1` | KWin and Plasma session management need it |
| `ofs-portal` | xdg-desktop-portal (file chooser, screenshot, screencast) | sandboxed apps and Plasma |
| `ofs-audiod` | audio server speaking the **PulseAudio protocol** | Qt Multimedia and Plasma use it |
| `ofs-netd` | network stack and resolver | every application |
| `ofs-store` | package installation and updates | the store |
| `ofs-snap` | snapshots and rollback | the "you can always go back" guarantee |
| `ofs-polkit` | privileged action authorisation | Plasma requires polkit |
| `ofs-greeter` | login and session start | avoids depending on Plasma Login Manager, which is tightly bound to systemd |

Research note: KDE's Plasma Login Manager (PLM) targets systemd's logind and
existing shims such as elogind are not a guaranteed drop-in. OFS therefore
ships its own greeter that talks to `ofs-logind` natively and then hands the
session to KWin.

## 5. Acceptance criteria

| Subsystem | Passing test |
|---|---|
| UEFI boot | QEMU plus real laptop reach a shell prompt in under 2 seconds |
| BIOS boot | QEMU with SeaBIOS plus an old laptop |
| MM | 1000 concurrent `fork`s, COW stress, zero leaks (leak detector) |
| Scheduler | 8 CPU-bound threads plus realtime audio for one hour without xruns |
| VFS/OFSFS | 1M files, 1000 snapshot generations, clean scrub, crash consistency |
| IPC | over 1M messages/second, under 5 µs latency |
| Init | clean reboot; a failed service never takes the system down |
| Linux ABI | `tests/linabi` suite passes for the claimed subset |
