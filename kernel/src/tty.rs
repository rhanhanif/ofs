//! The console's input side: one queue, one wait, and the shell that wants them.
//!
//! The keyboard driver's ring is the queue (`specs/keyboard.md` K9) and this module
//! adds no second one: a second buffer would be a second place a character could be
//! lost. What it adds is the wait — a process that asks for a character when there
//! is none stops running, and the scheduler makes it runnable again once one
//! exists: on its own kernel stack when it is the only process that could run, and
//! from the timer tick when it was parked for somebody else (`specs/tty.md` T4,
//! T5).
//!
//! Requirements: `specs/tty.md` T1–T15.

use crate::console;
use crate::kbd;
use crate::sched::{self, WaitFor};
use crate::time;

/// Reads up to `buffer.len()` characters, blocking while there are none.
///
/// Returns as soon as one character exists: a reader that asked for a hundred and
/// found one gets one (`specs/tty.md` T8).
pub fn read(buffer: &mut [u8]) -> usize {
    if buffer.is_empty() {
        return 0;
    }
    loop {
        let mut taken = 0;
        while taken < buffer.len() {
            match kbd::read_character() {
                Some(character) => {
                    buffer[taken] = character;
                    taken += 1;
                }
                None => break,
            }
        }
        if taken > 0 {
            // The reader has what it asked for, so offer the next scripted
            // character now: waiting until the process blocks again would make
            // every character cost a block, a kernel log line in the middle of the
            // reader's output, and a wake (`specs/resilience.md` R8).
            pump();
            return taken;
        }
        // Empty, so give up the CPU. The character that ends the wait may have
        // been typed between the check above and here; the loop re-checks
        // before it blocks again, so nothing is stranded in the ring.
        sched::block_until(WaitFor::Input);
    }
}

/// Writes bytes to the console, uninterpreted and without a prefix.
///
/// The echo is the reader's decision, not the kernel's (`specs/tty.md` T7), so a
/// program needs a way to print exactly the bytes it means. `log_write` cannot be
/// it: every call is prefixed with the pid, which is right for a kernel log line
/// and wrong for a prompt.
pub fn write(bytes: &[u8]) {
    console::print_bytes(bytes);
}

// --- Scripted typing for the self tests -------------------------------------
//
// A test that must type after the machine is already running needs something to
// type with, and once `run()` has been called the kernel only gets control from an
// interrupt or when the scheduler loop has nothing ready. So both of them do it:
// `pump` injects the next scripted byte into the controller's own output buffer, and
// the byte takes the real path -- IRQ 1, the IO APIC, the handler, the ring.
//
// What a byte waits for is a *gate*, a condition on the machine rather than a tick
// on the clock: the controller free and the ring with room (`Ready`), two readers
// already blocked (`AfterBlocks`), or the previous byte taken (`AfterDrained`). The
// old rule -- a tick count -- made the test cost 30 ms per character and turned a
// fast boot into a slow one (`specs/resilience.md` R8, R9).

/// What must be true before a character may be injected.
#[derive(Clone, Copy)]
enum Gate {
    /// The controller is free and the ring has room.
    Ready,
    /// ...and this many input waits have blocked since the test reset its counts.
    AfterBlocks(u64),
    /// ...and the ring is empty: the previous character was taken.
    AfterDrained,
}

/// One scripted keystroke and what it waits for.
#[derive(Clone, Copy)]
struct Keystroke {
    gate: Gate,
    character: u8,
}

const MAX_KEYSTROKES: usize = 160;

static mut KEYSTROKES: [Option<Keystroke>; MAX_KEYSTROKES] = [const { None }; MAX_KEYSTROKES];
static mut ARMED: usize = 0;
static mut TYPED: u64 = 0;
/// Input waits that had blocked when the first character of this script was
/// injected, or `NOT_YET` before that.
static mut BLOCKED_AT_FIRST: u64 = NOT_YET;
const NOT_YET: u64 = u64::MAX;

/// Arms one character, in script order.
fn arm(gate: Gate, character: u8) {
    // SAFETY: single-threaded; the self test is the only writer.
    unsafe {
        if ARMED < MAX_KEYSTROKES {
            // The first character of a script is where the count starts over: the
            // number is about *this* script, and the previous one armed characters
            // against a different set of readers.
            if ARMED == 0 {
                BLOCKED_AT_FIRST = NOT_YET;
            }
            KEYSTROKES[ARMED] = Some(Keystroke { gate, character });
            ARMED += 1;
        }
    }
}

/// Forgets every armed keystroke, so a finished test cannot type into the next one.
pub(crate) fn disarm() {
    // SAFETY: single-threaded.
    unsafe {
        KEYSTROKES = [const { None }; MAX_KEYSTROKES];
        ARMED = 0;
        TYPED = 0;
        BLOCKED_AT_FIRST = NOT_YET;
    }
}

/// Whether this character's gate is open.
fn gate_open(gate: Gate) -> bool {
    match gate {
        Gate::Ready => true,
        Gate::AfterBlocks(count) => crate::sched::block_stats().0 >= count,
        Gate::AfterDrained => kbd::pending() == 0,
    }
}

/// Types the next scripted character whose gate is open.
///
/// Called from the timer and from the scheduler loop before it waits, both with
/// interrupts off. At most one byte per call: the controller's output buffer holds
/// one byte, and the handler that takes it needs the interrupt window that follows.
pub fn pump() {
    if !kbd::can_inject() {
        return;
    }

    // SAFETY: single-threaded; the gate check and the write happen with interrupts
    // off, so nothing else can take the same keystroke.
    unsafe {
        for index in 0..ARMED {
            let Some(keystroke) = KEYSTROKES[index] else {
                continue;
            };
            if !gate_open(keystroke.gate) {
                // Script order is part of the contract: a later character must not
                // overtake an earlier one whose gate is still shut, or `AfterDrained`
                // --- open while the ring is empty --- would let the second
                // character of a two-character script go first.
                return;
            }
            KEYSTROKES[index] = None;
            if !kbd::inject_character(keystroke.character) {
                crate::panic::panic_now("the keyboard has no key for a scripted character");
            }
            // What the first character of this script found waiting. The reader test
            // gates its first character on two blocks, and this is the count that
            // proves the gate was about the machine rather than a clock
            // (`specs/resilience.md` §5.1).
            if BLOCKED_AT_FIRST == NOT_YET {
                BLOCKED_AT_FIRST = sched::block_stats().0;
            }
            TYPED += 1;
            return;
        }
    }
}

/// How many scripted characters have been injected since the last `disarm`.
pub fn typed() -> u64 {
    // SAFETY: plain read of a counter the pump owns.
    unsafe { TYPED }
}

/// Input waits that had blocked when this script's first character was injected.
///
/// `None` before a character of the current script has been injected.
pub fn blocked_before_first() -> Option<u64> {
    // SAFETY: plain read of a value the pump owns.
    let value = unsafe { BLOCKED_AT_FIRST };
    if value == NOT_YET { None } else { Some(value) }
}

// --- Self test --------------------------------------------------------------

/// Runs the shell and the two-reader test.
///
/// Requirements: `specs/tty.md` T13, T14, §5.
pub fn self_test() {
    console::println("[ofs-kernel] tty self test");
    shell_test();
    reader_test();
    console::println("[ofs-kernel] tty self test passed");
}

/// Types a session at the shell and requires status 0.
///
/// Every line is a check of `specs/shell.md`: the four commands, the two refusals
/// that tell a missing name from a file, the double space that proves an argument
/// is taken literally, and the two-word line that proves an unknown command is
/// reported by its first word (`S2`, `S3`, `S4`–`S8`).
fn shell_test() {
    sched::reset_outcomes();
    sched::reset_block_stats();

    if sched::create(crate::user::SH_IMAGE, false).is_none() {
        crate::panic::panic_now("cannot create the shell process");
    }

    // `ls  motd` has two spaces on purpose: the argument is the bytes after the
    // first one, so the name it tries is ` motd` and the answer is "no such file".
    // A shell that trimmed would report `ls: motd: not a directory` instead, which
    // is the marker this line exists to rule out.
    const TYPED: &[u8] = b"echo hi\nls\ncat motd\nps\ncat nosuch\nls motd\nls  motd\ncat aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\nhelp\nbogus arg\n \nexit\n";
    // Every character is armed at once, each `Ready`. The pump injects one whenever
    // the controller is free and the ring has room, so the shell reads type-ahead
    // instead of one character every thirty milliseconds
    // (`specs/resilience.md` R9).
    let started = time::boot_micros();
    for character in TYPED {
        arm(Gate::Ready, *character);
    }

    // The first character is typed *before* the shell runs, so the shell never has
    // to block for it: it wakes from the `iretq` with a character already waiting,
    // exactly like a user who types ahead. That matters for what the transcript can
    // be asserted against -- a shell that blocked on its first read would put a
    // kernel log line between `ofs> ` and the echo, and the line would depend on
    // where the scheduler happened to be (`specs/resilience.md` R9).
    pump();
    if typed() != 1 {
        crate::panic::panic_now("the first scripted character was not typed ahead of the shell");
    }

    sched::run();
    let typed = typed();
    let cost = time::boot_micros() - started;
    disarm();

    console::print("[ofs-kernel] tty: ");
    console::print_dec(typed);
    console::print(" characters typed in ");
    console::print_dec(cost);
    console::println(" us");
    if typed as usize != TYPED.len() {
        crate::panic::panic_now("the shell script was not typed in full");
    }
    // R9's budget: the test costs the shell's own work, not a clock. The old
    // three-ticks-per-character rule put this line at about four and a half
    // seconds; this is a second, which is three times what the slowest harness
    // (TCG) measured, so the bound is about pacing and not about the host.
    if cost > 1_000_000 {
        crate::panic::panic_now("the tty test took more than a second: it is pacing on the clock");
    }

    let outcomes = sched::outcomes();
    let mut exited = 0;
    for outcome in outcomes {
        console::print("[ofs-kernel] tty: shell pid ");
        console::print_dec(outcome.pid);
        console::print(" exited with status ");
        console::print_dec(outcome.value);
        if outcome.faulted {
            console::print(" (faulted)");
        }
        console::println("");
        if outcome.faulted {
            crate::panic::panic_now("the shell was killed by a fault");
        }
        if outcome.value != 0 {
            crate::panic::panic_now("the shell did not exit cleanly");
        }
        exited += 1;
    }
    if exited != 1 {
        crate::panic::panic_now("the shell test did not report exactly one outcome");
    }
    console::println("[ofs-kernel] tty: the shell ran, echoed and exited");
}

/// Two processes ask for one character each, and one character at a time arrives.
fn reader_test() {
    sched::reset_outcomes();
    sched::reset_block_stats();

    if sched::create(crate::user::READER_IMAGE, false).is_none() {
        crate::panic::panic_now("cannot create the first reader process");
    }
    if sched::create(crate::user::READER_IMAGE, false).is_none() {
        crate::panic::panic_now("cannot create the second reader process");
    }

    // The first character waits for the condition the wait was approximating: both
    // readers already blocked, counted by the scheduler. That is what makes
    // "exactly one of them received it" a statement about the queue rather than
    // about who was scheduled first. The second waits for the first to be taken,
    // which is the ring being empty again (`specs/resilience.md` R9).
    let started = time::boot_micros();
    arm(Gate::AfterBlocks(2), b'x');
    arm(Gate::AfterDrained, b'y');

    sched::run();
    let cost = time::boot_micros() - started;
    // The count is read, not stated: the first character may only be injected once
    // both readers have blocked, and a test that printed the number it hoped for
    // would pass with a gate that never held anything back (`specs/resilience.md`
    // §5.1).
    let blocked = blocked_before_first().unwrap_or(0);
    console::print("[ofs-kernel] tty: ");
    console::print_dec(blocked);
    console::println(" reader(s) blocked before the first character");
    if blocked != 2 {
        crate::panic::panic_now("the first reader character did not wait for both readers to block");
    }
    console::print("[ofs-kernel] tty: ");
    console::print_dec(typed());
    console::print(" reader character(s) typed in ");
    console::print_dec(cost);
    console::println(" us");
    let typed_count = typed();
    disarm();
    if typed_count != 2 {
        crate::panic::panic_now("the reader script was not typed in full");
    }

    let (blocks, wakes) = sched::block_stats();
    console::print("[ofs-kernel] tty: ");
    console::print_dec(blocks);
    console::print(" block(s), ");
    console::print_dec(wakes);
    console::println(" wake(s)");

    let mut exited = 0;
    for outcome in sched::outcomes() {
        console::print("[ofs-kernel] tty: reader pid ");
        console::print_dec(outcome.pid);
        console::print(" exited with status ");
        console::print_dec(outcome.value);
        console::println("");
        if outcome.faulted || outcome.value != 0 {
            crate::panic::panic_now("a reader process did not receive a character");
        }
        exited += 1;
    }
    if exited != 2 {
        crate::panic::panic_now("the reader test did not report two outcomes");
    }

    // T4: both readers waited rather than spinning. T5: the second reader could
    // only run again because the scheduler made it runnable -- a parked process is
    // resumed by a wake and by nothing else -- so at least one wake must exist.
    // Both counts are lower bounds, not equalities: a reader that finds the ring
    // already empty again blocks once more, and that is a correct block, not a
    // defect.
    if blocks < 2 {
        crate::panic::panic_now("a reader did not block while the ring was empty");
    }
    if wakes < 1 {
        crate::panic::panic_now("the scheduler never made a blocked reader runnable");
    }
    // T1: the ring is the whole queue, so the test ends with nothing stranded in
    // it. A byte left here is one no reader will ever see.
    if kbd::pending() > 0 {
        crate::panic::panic_now("a character was left in the ring after the readers ended");
    }
    console::println("[ofs-kernel] tty: one character reached one reader, the other waited for the next");
}
