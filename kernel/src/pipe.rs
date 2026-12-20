//! Pipes: one ring, two counts, and the wait between them.
//!
//! A pipe is the first object whose *content* belongs to two processes. The ring is
//! where the bytes are; the two counts are what make "nobody has written yet" and
//! "nobody will ever write again" different states of the same object, which is the
//! difference between a reader that waits and a reader that is at the end of the
//! file (`specs/pipe.md` P1, P6, P9).
//!
//! Requirements: `specs/pipe.md` P1–P18.

use crate::console;
use crate::fs;
use crate::sched::{self, WaitFor};

/// Pipes that can exist at once (`specs/pipe.md` P3).
pub const MAX_PIPES: usize = 8;
/// How many bytes fit in one pipe before a writer has to wait (`specs/pipe.md` P2).
pub const PIPE_SIZE: usize = 1024;

struct Pipe {
    readers: u32,
    writers: u32,
    /// Next byte to read, and next byte to write, both modulo `PIPE_SIZE`.
    head: usize,
    tail: usize,
    count: usize,
    buffer: [u8; PIPE_SIZE],
}

impl Pipe {
    const EMPTY: Self = Self {
        readers: 0,
        writers: 0,
        head: 0,
        tail: 0,
        count: 0,
        buffer: [0; PIPE_SIZE],
    };

    fn used(&self) -> bool {
        self.readers > 0 || self.writers > 0
    }
}

static mut PIPES: [Pipe; MAX_PIPES] = [const { Pipe::EMPTY }; MAX_PIPES];

/// SAFETY: single-threaded; `index` is in range for every caller.
fn pipe(index: u8) -> &'static mut Pipe {
    // SAFETY: the index comes from a handle, which was checked when it was made.
    unsafe { &mut PIPES[index as usize % MAX_PIPES] }
}

/// Makes a pipe with one reader and one writer, and returns its index.
///
/// `None` when every slot is taken, which is `-ENOSPC` to the caller
/// (`specs/pipe.md` P3).
pub fn create() -> Option<u8> {
    // SAFETY: single-threaded.
    unsafe {
        for index in 0..MAX_PIPES {
            if !PIPES[index].used() {
                PIPES[index] = Pipe::EMPTY;
                PIPES[index].readers = 1;
                PIPES[index].writers = 1;
                return Some(index as u8);
            }
        }
    }
    None
}

/// Counts one more reader, for a handle table that was copied by `fork`.
pub fn add_reader(id: u8) {
    pipe(id).readers += 1;
}

/// Counts one more writer, for a handle table that was copied by `fork`.
pub fn add_writer(id: u8) {
    pipe(id).writers += 1;
}

/// Gives up one reader.
///
/// There is no separate "free the slot" step: a pipe whose two counts are zero is
/// the same thing as a free slot, and `create` overwrites whatever a dead pipe
/// left behind. Keeping the counts as the only truth is what makes a slot that is
/// reused and a slot that was never used indistinguishable -- which is the
/// property a pool needs.
pub fn close_reader(id: u8) {
    let pipe = pipe(id);
    pipe.readers = pipe.readers.saturating_sub(1);
}

/// Gives up one writer. When this was the last one, a reader waiting on the pipe
/// is waiting for the end of the file.
pub fn close_writer(id: u8) {
    let pipe = pipe(id);
    pipe.writers = pipe.writers.saturating_sub(1);
}

/// How many handles still hold the write end.
pub fn writers(id: u8) -> u32 {
    pipe(id).writers
}

/// How many handles still hold the read end.
pub fn readers(id: u8) -> u32 {
    pipe(id).readers
}

/// Moves what is there into `dst`, and says how much.
fn take(id: u8, dst: &mut [u8]) -> usize {
    let pipe = pipe(id);
    let count = core::cmp::min(dst.len(), pipe.count);
    for slot in dst.iter_mut().take(count) {
        *slot = pipe.buffer[pipe.head];
        pipe.head = (pipe.head + 1) % PIPE_SIZE;
    }
    pipe.count -= count;
    count
}

/// Moves what fits out of `src`, and says how much.
fn put(id: u8, src: &[u8]) -> usize {
    let pipe = pipe(id);
    let count = core::cmp::min(src.len(), PIPE_SIZE - pipe.count);
    for byte in src.iter().take(count) {
        pipe.buffer[pipe.tail] = *byte;
        pipe.tail = (pipe.tail + 1) % PIPE_SIZE;
    }
    pipe.count += count;
    count
}

/// `file_read` on a read end: bytes, zero at end of file, or a wait (`specs/pipe.md` P6).
///
/// Blocking is the reason this is not a three-line function. The loop re-checks the
/// pipe after every wake, because a wake says "look again", not "there is something
/// for you": a second reader can take the byte first (`specs/pipe.md` P14).
pub fn read(id: u8, dst: &mut [u8]) -> Result<usize, i64> {
    if dst.is_empty() {
        return Ok(0);
    }
    if !pipe(id).used() {
        return Err(fs::EBADF);
    }
    loop {
        let taken = take(id, dst);
        if taken > 0 {
            // Room appeared, so a writer that was waiting may proceed.
            sched::wake_pipe_waiters();
            return Ok(taken);
        }
        // Empty. If no writer is left, that is the end of the file and not a wait:
        // this is the only end-of-file a pipe has (`specs/pipe.md` P6).
        if writers(id) == 0 {
            return Ok(0);
        }
        sched::block_until(WaitFor::Pipe);
    }
}

/// `file_write` on a write end: how many bytes were accepted (`specs/pipe.md` P8).
///
/// A short count is normal: the caller asked for more than the ring could take, and
/// the rest is its to send again. Blocking happens only when not one byte fits.
pub fn write(id: u8, src: &[u8]) -> Result<usize, i64> {
    if src.is_empty() {
        return Ok(0);
    }
    loop {
        // Checked on every pass, not once: the last reader can close while a writer
        // waits for room, and then the room never comes (`specs/pipe.md` P9).
        if readers(id) == 0 {
            return Err(fs::EPIPE);
        }
        if !pipe(id).used() {
            return Err(fs::EBADF);
        }
        let written = put(id, src);
        if written > 0 {
            // Something to read, so a reader that was waiting may proceed.
            sched::wake_pipe_waiters();
            return Ok(written);
        }
        sched::block_until(WaitFor::Pipe);
    }
}

/// Closes one end and wakes whoever that unblocks.
///
/// The wake is the point: the last writer closing is what turns a reader's block
/// into end-of-file, and if that reader is parked, nothing else will tell it
/// (`specs/pipe.md` P9, P12).
pub fn close(id: u8, read_end: bool) {
    if read_end {
        close_reader(id);
    } else {
        close_writer(id);
    }
    sched::wake_pipe_waiters();
}

/// A pipe with both counts at zero is free, and says so for the self test.
pub fn is_free(id: u8) -> bool {
    !pipe(id).used()
}

// --- Self test --------------------------------------------------------------

/// Runs the ring-3 pipe test and requires it to pass.
///
/// Requirements: `specs/pipe.md` P18, §5.
pub fn self_test() {
    console::println("[ofs-kernel] pipe self test");
    sched::reset_outcomes();
    sched::reset_block_stats();

    if sched::create(crate::user::PIPE_IMAGE, false).is_none() {
        crate::panic::panic_now("cannot create the pipe test process");
    }

    sched::run();

    let (blocks, wakes) = sched::block_stats();
    console::print("[ofs-kernel] pipe: ");
    console::print_dec(blocks);
    console::print(" block(s), ");
    console::print_dec(wakes);
    console::println(" wake(s)");

    let mut exited = 0;
    for outcome in sched::outcomes() {
        console::print("[ofs-kernel] pipe: pid ");
        console::print_dec(outcome.pid);
        console::print(" exited with status ");
        console::print_dec(outcome.value);
        if outcome.faulted {
            console::print(" (faulted)");
        }
        console::println("");
        if outcome.faulted {
            crate::panic::panic_now("the pipe test was killed by a fault");
        }
        if outcome.value != 0 {
            crate::panic::panic_now("the pipe test reported a failed check");
        }
        exited += 1;
    }
    if exited != 5 {
        crate::panic::panic_now("the pipe test did not report five outcomes");
    }

    // Every end is closed and every pipe is free: a pipe that outlived its last
    // handle is a pipe nobody can ever reach again.
    if !(0..MAX_PIPES as u8).all(is_free) {
        crate::panic::panic_now("a pipe was left with an end still open");
    }

    console::println("[ofs-kernel] pipe self test passed");
}
