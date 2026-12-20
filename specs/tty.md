# The console, input side

Status: normative for phase P1.

## 1. Scope

From "a character is in the keyboard driver's ring" to "a process has it": one
syscall, `tty_read`, the blocking it needs, the wake that ends it, and the shell
that is the reason both exist.

Out of scope: output in the sense a terminal has it (a process already prints
through `log_write`, and this slice adds only `tty_write`, the raw byte channel the
echo needs), line discipline, job control, terminal size, `SIGINT`, escape
sequences, and the second reader of a console in the sense a Unix terminal has
(there is one console and one ring). Pipes are the next slice and are a different
object.

## 2. Why this exists

The keyboard slice ended with a buffer and no reader, which is a demonstration and
not an interface: a program could not ask for a character. What is missing is not
the copy — that is four instructions — but the *wait*: a program that asks for
input when there is none must stop running, and something must start it again when
a key is pressed. That is the first time a process is woken by a device rather
than by another process, and it is what a shell is made of.

The shell is also the first program in this system that a human would recognise
as interactive: it prints a prompt, reads a line, and does something with it.

## 3. Model

The ring is the queue. The tty adds no second buffer, because two buffers mean two
places a character can be lost. A reader takes bytes out of the ring in arrival
order; if there are none it blocks with the reason "input".

The wake is the scheduler's job, not the keyboard handler's. Two things can make a
blocked reader runnable again, and both are outside the interrupt handler:

- a reader that blocked while nothing else was runnable idles on its own kernel
  stack (`sti; hlt; cli`); the character's arrival ends the `hlt`, and the reader
  finds the byte in the ring itself;
- a reader that the scheduler parked while another process ran is made runnable by
  `wake_input_waiters`, called from the timer tick, or from the scheduler's own
  idle loop when it is waiting for something to run and a byte exists.

The kernel neither echoes nor interprets: the byte a user typed is the byte the
program receives, and what it looks like on screen is the program's decision. That
is why the same slice adds `tty_write`: a prompt and an echo have to be printed
without the pid prefix `log_write` puts on every line.

## 4. Requirements

### 4.1 The call

T1. The console input MUST have exactly one queue: the ring the keyboard driver
    fills (`specs/keyboard.md` K9). `tty_read` MUST NOT keep a second buffer, and
    MUST NOT reorder, filter or translate what the driver produced. The ring MUST
    be empty when the readers that were waiting for it have all ended.

T2. `tty_read(buf, n)` MUST validate the whole destination range before it takes
    a character: a range the caller may not write MUST fail with `-EFAULT` and
    consume nothing, including while the ring is empty — the call MUST NOT block
    waiting for a character to spend on a destination it is going to refuse.
    `n == 0` MUST return 0.

T3. When at least one character is available, the call MUST return without
    blocking, with as many characters as are available up to `n`, in arrival
    order, and with the count it moved.

T4. When no character is available, the calling process MUST block. It MUST NOT
    spin, poll, or remain schedulable while it waits: the timer MUST NOT resume a
    process that is waiting, and the wait MUST end only when a character exists.

T5. A process blocked on input MUST be woken within one tick (10 ms) of a
    character arriving, and MUST only be woken while there is a character to be
    had. The wake happens in the scheduler, never in the interrupt handler: the
    handler's job is to take the byte, and a handler that knew about the scheduler
    would have to be correct about the scheduler inside an interrupt.

T6. A character MUST be taken by exactly one reader, and MUST leave the ring when
    it is taken. Two readers waiting for one arrival MUST NOT both receive it: the
    one that runs second finds the ring empty and blocks again.

T7. The kernel MUST NOT echo and MUST NOT interpret what it delivers: every byte
    the driver puts in the ring is delivered, control bytes included. Backspace,
    carriage return and escape are the reader's problem, and this slice has one
    reader.

T8. The call MUST NOT wait for a full buffer: a reader that asks for 2 bytes and
    finds 1 MUST return 1.

T9. A process that ends MUST NOT leave a wait behind. Waking a pid that no longer
    exists MUST be impossible rather than merely unlikely: `wake_input_waiters`
    only looks at processes that are `Waiting`, and a process that has ended is
    not.

### 4.2 The shell

T10. `sh` MUST be a ring-3 program that, in a loop, prints `ofs> `, reads
     characters until a line ends, and runs what the line said. It reads one
     character per call, so that a character typed while the previous line is
     being executed is not swallowed by a buffered read.

T11. A printable character MUST be echoed as it is read. `0x08` MUST erase the
     last character of the line: the byte is removed from the buffer and
     `\b \b` is printed, and an erasing backspace at the start of a line prints
     nothing. `\n` and `\r` MUST end the line.

T12. The commands are `echo <text>` (prints the rest of the line), `help` (prints
     the list), and `exit` (ends the process with status 0). Any other word MUST
     print `<word>: no such command` and prompt again. An empty line MUST prompt
     again and do nothing.

### 4.3 Self test

T13. The kernel's self test MUST create `sh`, inject the scancodes that spell
     `echo hi`, `bogus` and `exit` (through the controller, as
     `specs/keyboard.md` K12 does), wait for the process, and require status 0.
     The boot test asserts the transcript the shell printed.

T14. The self test MUST prove the wait is real and not a coincidence: it MUST
     create two reader processes that each ask for two characters, inject one
     character, and require that exactly one of them received it — the other is
     still blocked — then inject a second character and require that it ends too.
     The block count MUST have risen by at least two, the wake count by at least
     one, and the ring MUST be empty at the end.

T15. `tty_write(buf, n)` MUST print exactly the bytes given: no pid prefix, no
     newline, no translation. It MUST validate the source range first and fail
     with `-EFAULT` without printing anything if it is not readable.

## 5. Verification

| Marker | Proves |
|---|---|
| `tty: pid N blocked on input` (three times) | T4 |
| `tty: N block(s), M wake(s)` | T4, T5 |
| `tty: reader refused a bad buffer` (twice) | T2 |
| `tty: reader refused a bad write` (twice) | T15 |
| `tty: reader got "x"` (exactly one) | T3, T6, T8 |
| `tty: reader got "y"` (exactly one) | T3, T5, T6 |
| `tty: reader pid N exited with status 0` (twice) | T3, T6, T9 |
| `tty: one character reached one reader, the other waited for the next` | T6, T14 |
| `ofs> ` | T10 |
| `echo hi` on a line of its own | T10, T11, T12 |
| `hi` on a line of its own | T11, T12 |
| `bogus: no such command` | T12 |
| `tty: shell pid N exited with status 0` (exactly one) | T13 |
| `tty self test passed` | all of the above |

The count assertions are the point of several rows: `reader got "x"` appearing
twice would mean one character served two readers, and `blocked on input` appearing
fewer than three times would mean a process took a character without ever waiting
for one. The two transcript lines are matched exactly and not as substrings, because
a substring is satisfied by `eecchhoo hhii` as well — the doubled line a kernel that
echoed would produce.

The counts are occurrences, not matching lines. `tty_write` ends no line, so two
readers that report at nearly the same moment print on the same one: the BIOS run of
this slice did exactly that, and the first version of these assertions said
`expected 2, found 1` about two readers whose two lines were both present.

### 5.1 How each was verified

Each assertion is checked by breaking the thing it asserts and confirming the boot
test fails. Recorded with what the run said, not what was expected.

| Broken on purpose | Observed |
|---|---|
| T4: `tty_read` spins on the ring instead of blocking | `QEMU exit status 124`; the log stops at the first `ofs>`, with the typed line, `bogus: no such command`, both readers' guards and the shell's exit all missing. A spin in ring 0 cannot be preempted, so the machine hangs instead of the reader waiting. |
| T5: `wake_input_waiters` returns without waking anybody | `PANIC: deadlock: a character is waiting and no reader can take it`, `QEMU exit status 63`; the first reader still printed `reader got "x"` (it was idling on its own kernel stack and needed no wake), the second never ran, and `reader got "y"` was not found. |
| T6: the reader puts each byte back in the ring after taking it | `QEMU exit status 124`, and the transcript becomes `ofs> ie` / `ie: no such command` / `ofs> txsugoboeih ch` — the shell reads the same bytes again and again and never reaches `exit`. |
| T2: the destination is validated after the character is taken | `reader refused a bad buffer (expected 2, found 1)`, `reader got "x"` not found, `QEMU exit status 124`: the first refused call had already eaten the character it was refused for, so that reader then blocked forever. |
| T7: the kernel echoes every byte it delivers | `FAIL echo hi (the typed line is not on a line of its own)`; the transcript reads `ofs> bboogguuss` and `ofs> eexxiitt`, while `bogus: no such command` still passes — that line is written once by the shell through `tty_write`, not echoed by the kernel. |
| T8: `tty_read` waits for the buffer to fill | `reader got "x"` and `reader got "y"` both not found, and `QEMU exit status 124`: each reader asked for 2 bytes, was given 1, and never returned. |
| T15: `tty_write` prints the range before checking it | `PANIC: unhandled cpu exception`, `QEMU exit status 63`, with `faulting address 0x0000000000001000` in the dump: reading the page the probe passed killed the kernel at ring 0 instead of being refused at ring 3. |

Two more breaks were of the *scheduler* rather than the tty. Both were found by the
boot test while this slice was being built — they are how it got here — but in the
shape it ended in, neither changes what the test says. They are recorded as such
rather than as failures they no longer cause:

| Broken on purpose | Observed |
|---|---|
| `RUNNING` reverted to a plain `static mut` | no difference: `tty self test passed`, `QEMU exit status 33`. The flag only mattered while a wait loop read it; the loops now read the ring's atomic count, so there is no store for the compiler to sink past them. It stays an `AtomicBool` because the tick's decision to preempt is still a read of that flag across a `hlt`. |
| the tick preempts a process that is `Waiting` (the `State::Running` check removed) | no difference: `2 block(s), 1 wake(s)`, exit 33. It cannot be seen with two readers, because a process only reaches the idle loop when nothing else is ready — a waiting process and a ready one never share the path. The check stays because "only a running process is preempted" is the invariant, not because a test fails without it. |

## 6. Deliberate limitations

- One console, one ring, no controlling terminal: every process that calls
  `tty_read` competes for the same keyboard, and there is no notion of which
  process is in the foreground.
- No line discipline: no canonical mode, no `Ctrl-C`, no `Ctrl-D`, no erase
  character set by the tty. The shell implements its own one-character editing
  because the alternative was a kernel that decides what a keystroke means.
- `tty_write` is a raw byte channel, not a terminal: it has no cursor handling, no
  line wrapping of its own, and no way to ask for the screen size. What it writes
  goes through the same console the kernel log writes to, so the two interleave.
- A blocked reader holds its process slot. There is no timeout and no way to
  interrupt the wait other than a character arriving.
- The shell does not fork for a command: `echo` and `help` run in the shell
  itself, which is enough to prove input, and would be wrong for a program that
  could hang.
- The self test types through the controller by injecting bytes into the 8042's
  output buffer, one per tick, because after `run()` the timer is the only code
  still executing in kernel mode. The keystrokes therefore take the real path
  (IRQ 1, the IO APIC, the handler, the ring), but they cannot be typed faster
  than one per tick.
