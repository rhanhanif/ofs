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
// type with, and once `run()` has been called the only code still executing in
// kernel mode is the timer. So the timer does it: each scripted byte is armed for
// a tick, and `pump` injects it at the controller's own output buffer, which means
// the byte takes the real path -- IRQ 1, the IO APIC, the handler, the ring.

/// One keystroke, and the tick it is due on.
#[derive(Clone, Copy)]
struct Keystroke {
    at: u64,
    character: u8,
}

const MAX_KEYSTROKES: usize = 160;

static mut KEYSTROKES: [Option<Keystroke>; MAX_KEYSTROKES] = [const { None }; MAX_KEYSTROKES];
static mut ARMED: usize = 0;

/// Arms one character for a tick, in script order.
fn arm(at: u64, character: u8) {
    // SAFETY: single-threaded; the self test is the only writer.
    unsafe {
        if ARMED < MAX_KEYSTROKES {
            KEYSTROKES[ARMED] = Some(Keystroke { at, character });
            ARMED += 1;
        }
    }
}

/// Forgets every armed keystroke, so a finished test cannot type into the next one.
fn disarm() {
    // SAFETY: single-threaded.
    unsafe {
        KEYSTROKES = [const { None }; MAX_KEYSTROKES];
        ARMED = 0;
    }
}

/// Types the next scripted character when its tick arrives.
///
/// Called from the timer interrupt with interrupts off. One keystroke per tick at
/// most: the controller's output buffer holds one byte, and a second injection
/// before the handler has taken the first is dropped by the hardware.
pub fn pump() {
    // SAFETY: single-threaded, called from the timer with interrupts off.
    unsafe {
        for index in 0..ARMED {
            let Some(keystroke) = KEYSTROKES[index] else {
                continue;
            };
            if time::ticks() < keystroke.at {
                continue;
            }
            KEYSTROKES[index] = None;
            if !kbd::inject_character(keystroke.character) {
                crate::panic::panic_now("the keyboard has no key for a scripted character");
            }
            return;
        }
    }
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
    let base = time::ticks() + 30;
    for (index, character) in TYPED.iter().enumerate() {
        // Three ticks apart: enough for the handler to take each byte out of the
        // controller before the next one is put there.
        arm(base + index as u64 * 3, *character);
    }

    sched::run();
    disarm();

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

    // The first character is due well after both readers have started, so both are
    // blocked when it arrives: that is what makes "exactly one of them received it"
    // a statement about the queue rather than about who was scheduled first. 400 ms
    // is far longer than two process creations need.
    let base = time::ticks() + 40;
    arm(base, b'x');
    // The second one long enough later that the first reader has taken its byte
    // and the other has gone back to waiting.
    arm(base + 60, b'y');

    sched::run();
    disarm();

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
