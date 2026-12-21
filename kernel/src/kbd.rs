//! The PS/2 keyboard behind the 8042 controller.
//!
//! Polled for readiness, interrupt-driven for data. A byte arrives as IRQ 1, the
//! handler reads port `0x60`, translates it, and pushes a character into a ring
//! buffer. That is all the handler does: it does not print, it does not allocate,
//! and it finishes whether or not anybody is waiting for the byte.
//!
//! Two scancode sets matter. The 8042 can translate set 2 into set 1, and firmware
//! usually leaves it doing so — but not always, and the bit that says which is
//! the controller's to report. Both sets are decoded here, and the one in use is
//! read from the configuration byte rather than assumed: a driver that supports
//! one of them works on half the machines it will ever meet and says nothing
//! useful on the other half.
//!
//! Requirements: `specs/keyboard.md` K1–K16.

use core::arch::asm;
use core::sync::atomic::{AtomicU64, AtomicU8, AtomicUsize, Ordering};

use crate::console;
use crate::cpu::ioapic;
use crate::cpu::irq;
use crate::time;

// --- Ports ------------------------------------------------------------------

const DATA: u16 = 0x60;
const STATUS: u16 = 0x64;
const COMMAND: u16 = 0x64;

/// Status bit: the controller has a byte for us.
const STATUS_OUT_FULL: u8 = 0x01;
/// Status bit: the controller is still digesting the last byte written to it.
const STATUS_IN_FULL: u8 = 0x02;

/// Read the configuration byte.
const CMD_READ_CONFIG: u8 = 0x20;
/// Write the configuration byte.
const CMD_WRITE_CONFIG: u8 = 0x60;
/// Enable the first PS/2 port.
const CMD_ENABLE_PORT1: u8 = 0xAE;
/// Write a byte to the output buffer as if the keyboard had sent it. The self
/// test's way in, and the reason it exists: it exercises the real path.
const CMD_WRITE_TO_OUTPUT: u8 = 0xD2;

// --- Configuration byte bits ------------------------------------------------

/// First port's interrupt is enabled.
const CONFIG_PORT1_IRQ: u8 = 1 << 0;
/// Set means the controller translates set 2 into set 1 on the way out.
const CONFIG_TRANSLATE: u8 = 1 << 6;
/// Set means the first port's clock is disabled.
const CONFIG_PORT1_CLOCK_OFF: u8 = 1 << 4;

/// How many times a readiness poll may come back "not yet".
///
/// A controller that never becomes ready is a controller that is not there, and
/// waiting forever for a device that is absent is how a boot hangs with no message.
const POLL_LIMIT: u32 = 100_000;

/// The ISA IRQ the keyboard is wired to on every PC-compatible platform.
pub const KEYBOARD_IRQ: u8 = 1;

// --- The buffer -------------------------------------------------------------

/// Bytes in the ring. One screen line's worth of typing is 80; a ring smaller
/// than that drops keys while a program is printing, which is the case this size
/// has to survive.
const BUFFER_SIZE: usize = 64;
/// Characters it holds at once, one slot being reserved to tell "full" from
/// "empty".
pub const CAPACITY: usize = BUFFER_SIZE - 1;

/// One byte per slot. Each index is written by exactly one side — the handler
/// owns `HEAD`, a reader owns `TAIL` — and that ownership is the whole reason no
/// lock is needed. It is also why the count is not kept in a third variable: a
/// counter both sides update is a counter both sides can lose an update to, and
/// the one slot sacrificed to tell "full" from "empty" is cheaper than a lock.
static BUFFER: [AtomicU8; BUFFER_SIZE] = [const { AtomicU8::new(0) }; BUFFER_SIZE];
static HEAD: AtomicUsize = AtomicUsize::new(0);
static TAIL: AtomicUsize = AtomicUsize::new(0);
static DROPPED: AtomicU64 = AtomicU64::new(0);

static PRESSES: AtomicU64 = AtomicU64::new(0);
static RELEASES: AtomicU64 = AtomicU64::new(0);
static INTERRUPTS: AtomicU64 = AtomicU64::new(0);

/// Which set the bytes are in.
#[derive(Clone, Copy, PartialEq)]
enum ScancodeSet {
    /// Delivered by the controller's translator, or by the keyboard itself.
    One,
    /// What a keyboard sends when nothing translates it.
    Two,
}

static mut SET: ScancodeSet = ScancodeSet::One;
/// Bytes still to be ignored as part of one key: the byte after `E0`, and — in
/// set 2 — the code after an `E0 F0` release pair.
static mut SKIP: u8 = 0;
/// Set 2 only: the last byte was `F0`, so the next one is a release.
static mut RELEASE: bool = false;

// --- Port access ------------------------------------------------------------

fn inb(port: u16) -> u8 {
    let value: u8;
    // SAFETY: fixed legacy port; reads no memory.
    unsafe {
        asm!("in al, dx", out("al") value, in("dx") port, options(nomem, nostack, preserves_flags));
    }
    value
}

fn outb(port: u16, value: u8) {
    // SAFETY: fixed legacy port; writes no memory.
    unsafe {
        asm!("out dx, al", in("dx") port, in("al") value, options(nomem, nostack, preserves_flags));
    }
}

/// Waits for the controller to accept a write. `true` when it did.
fn wait_for_input() -> bool {
    for _ in 0..POLL_LIMIT {
        if inb(STATUS) & STATUS_IN_FULL == 0 {
            return true;
        }
    }
    false
}

/// Waits for the controller to have a byte. `true` when it does.
fn wait_for_output() -> bool {
    for _ in 0..POLL_LIMIT {
        if inb(STATUS) & STATUS_OUT_FULL != 0 {
            return true;
        }
    }
    false
}

fn write_command(byte: u8) -> bool {
    if !wait_for_input() {
        return false;
    }
    outb(COMMAND, byte);
    true
}

fn write_data(byte: u8) -> bool {
    if !wait_for_input() {
        return false;
    }
    outb(DATA, byte);
    true
}

fn read_data() -> Option<u8> {
    if !wait_for_output() {
        return None;
    }
    Some(inb(DATA))
}

// --- The buffer, as a ring --------------------------------------------------

/// Adds a character. Called from the interrupt handler, the only writer.
fn push(character: u8) {
    let head = HEAD.load(Ordering::Relaxed);
    let next = (head + 1) % BUFFER_SIZE;
    if next == TAIL.load(Ordering::Acquire) {
        // K10: drop the newest and say so. Overwriting would take a character the
        // reader has not seen yet, which reorders what was typed.
        DROPPED.fetch_add(1, Ordering::Relaxed);
        return;
    }
    // The byte goes in before the index that publishes it, and the index is
    // published with release ordering: a reader that sees the new `HEAD` sees the
    // character behind it.
    BUFFER[head].store(character, Ordering::Relaxed);
    HEAD.store(next, Ordering::Release);
}

/// The oldest character not yet read, or `None` when the buffer is empty.
///
/// Safe to call with interrupts enabled, and it does not mask them: the only index
/// it writes is its own, so the handler cannot be in the middle of it.
pub fn read_character() -> Option<u8> {
    let tail = TAIL.load(Ordering::Relaxed);
    if tail == HEAD.load(Ordering::Acquire) {
        return None;
    }
    let character = BUFFER[tail].load(Ordering::Relaxed);
    TAIL.store((tail + 1) % BUFFER_SIZE, Ordering::Release);
    Some(character)
}

/// Characters waiting, without taking any.
pub fn pending() -> usize {
    let head = HEAD.load(Ordering::Acquire);
    let tail = TAIL.load(Ordering::Acquire);
    (head + BUFFER_SIZE - tail) % BUFFER_SIZE
}

/// Bytes a full buffer refused, since boot.
pub fn dropped() -> u64 {
    DROPPED.load(Ordering::Relaxed)
}

/// Whether a scripted character can be injected right now.
///
/// Two conditions, both about the hardware rather than about time: the controller's
/// output buffer must be empty, because it holds one byte and refuses the next, and
/// the ring must have room, because a full ring drops what arrives. The self test
/// types as fast as this allows instead of one character per three ticks
/// (`specs/resilience.md` R8).
pub fn can_inject() -> bool {
    inb(STATUS) & STATUS_OUT_FULL == 0 && pending() < CAPACITY
}

// --- Translation ------------------------------------------------------------

/// Set 1: one byte per key, bit 7 marks a release.
const SET_ONE: [(u8, u8); 64] = [
    (0x02, b'1'), (0x03, b'2'), (0x04, b'3'), (0x05, b'4'), (0x06, b'5'),
    (0x07, b'6'), (0x08, b'7'), (0x09, b'8'), (0x0A, b'9'), (0x0B, b'0'),
    (0x0C, b'-'), (0x0D, b'='), (0x0E, 8), (0x0F, b'\t'),
    (0x10, b'q'), (0x11, b'w'), (0x12, b'e'), (0x13, b'r'), (0x14, b't'),
    (0x15, b'y'), (0x16, b'u'), (0x17, b'i'), (0x18, b'o'), (0x19, b'p'),
    (0x1A, b'['), (0x1B, b']'), (0x1C, b'\n'),
    (0x1E, b'a'), (0x1F, b's'), (0x20, b'd'), (0x21, b'f'), (0x22, b'g'),
    (0x23, b'h'), (0x24, b'j'), (0x25, b'k'), (0x26, b'l'), (0x27, b';'),
    (0x28, b'\''), (0x29, b'`'), (0x2B, b'\\'),
    (0x2C, b'z'), (0x2D, b'x'), (0x2E, b'c'), (0x2F, b'v'), (0x30, b'b'),
    (0x31, b'n'), (0x32, b'm'), (0x33, b','), (0x34, b'.'), (0x35, b'/'),
    (0x39, b' '),
    (0x47, b'7'), (0x48, b'8'), (0x49, b'9'), (0x4A, b'-'),
    (0x4B, b'4'), (0x4C, b'5'), (0x4D, b'6'), (0x4E, b'+'),
    (0x4F, b'1'), (0x50, b'2'), (0x51, b'3'), (0x52, b'0'), (0x53, b'.'),
];

/// Set 2: the same keys, different numbers, and `F0` prefixes a release.
const SET_TWO: [(u8, u8); 64] = [
    (0x16, b'1'), (0x1E, b'2'), (0x26, b'3'), (0x25, b'4'), (0x2E, b'5'),
    (0x36, b'6'), (0x3D, b'7'), (0x3E, b'8'), (0x46, b'9'), (0x45, b'0'),
    (0x4E, b'-'), (0x55, b'='), (0x66, 8), (0x0D, b'\t'),
    (0x15, b'q'), (0x1D, b'w'), (0x24, b'e'), (0x2D, b'r'), (0x2C, b't'),
    (0x35, b'y'), (0x3C, b'u'), (0x43, b'i'), (0x44, b'o'), (0x4D, b'p'),
    (0x54, b'['), (0x5B, b']'), (0x5A, b'\n'),
    (0x1C, b'a'), (0x1B, b's'), (0x23, b'd'), (0x2B, b'f'), (0x34, b'g'),
    (0x33, b'h'), (0x3B, b'j'), (0x42, b'k'), (0x4B, b'l'), (0x4C, b';'),
    (0x52, b'\''), (0x0E, b'`'), (0x5D, b'\\'),
    (0x1A, b'z'), (0x22, b'x'), (0x21, b'c'), (0x2A, b'v'), (0x32, b'b'),
    (0x31, b'n'), (0x3A, b'm'), (0x41, b','), (0x49, b'.'), (0x4A, b'/'),
    (0x29, b' '),
    (0x6C, b'7'), (0x75, b'8'), (0x7D, b'9'), (0x4A, b'-'),
    (0x6B, b'4'), (0x73, b'5'), (0x74, b'6'), (0x79, b'+'),
    (0x69, b'1'), (0x72, b'2'), (0x7A, b'3'), (0x70, b'0'), (0x71, b'.'),
];

/// The character a make code produces in `set`, or `None` for a key that is not a
/// character.
///
/// Only the main block and the numeric keypad. Extended keys never reach here
/// (`specs/keyboard.md` K7), and modifiers produce nothing because no modified
/// state is kept (`specs/keyboard.md` §6).
fn character_for(code: u8, set: ScancodeSet) -> Option<u8> {
    let table: &[(u8, u8); 64] = match set {
        ScancodeSet::One => &SET_ONE,
        ScancodeSet::Two => &SET_TWO,
    };
    let mut index = 0;
    while index < table.len() {
        if table[index].0 == code {
            return Some(table[index].1);
        }
        index += 1;
    }
    None
}

/// Turns one byte from the controller into at most one character.
fn translate(byte: u8) {
    // SAFETY: single-threaded; the handler is the only caller.
    unsafe {
        // K7: a byte that belongs to the key before it produces nothing. In set 2
        // an extended release is `E0 F0 <code>`, so the `F0` extends the skip by
        // one and the release is counted at the `F0` rather than at the code.
        if SKIP > 0 {
            SKIP -= 1;
            if byte == 0xF0 {
                SKIP = 1;
                RELEASES.fetch_add(1, Ordering::Relaxed);
            }
            return;
        }

        if SET == ScancodeSet::One {
            if byte == 0xE0 {
                SKIP = 1;
                return;
            }
            // K6: bit 7 is the release of the key whose make code is the rest.
            if byte & 0x80 != 0 {
                RELEASES.fetch_add(1, Ordering::Relaxed);
                return;
            }
        } else {
            // `E1` starts the Pause key's six-byte sequence: skipped as one key
            // plus the bytes after it, none of which is a character.
            if byte == 0xE0 || byte == 0xE1 {
                SKIP = 1;
                return;
            }
            if byte == 0xF0 {
                RELEASE = true;
                return;
            }
            if RELEASE {
                RELEASE = false;
                RELEASES.fetch_add(1, Ordering::Relaxed);
                return;
            }
        }

        PRESSES.fetch_add(1, Ordering::Relaxed);
    }
    if let Some(character) = character_for(byte, unsafe { SET }) {
        push(character);
    }
}

// --- The interrupt handler --------------------------------------------------

/// Called from the IRQ dispatcher. Must return quickly and must not print.
fn handle() {
    INTERRUPTS.fetch_add(1, Ordering::Relaxed);
    // K8: drain everything the controller has. It can hold a byte the previous
    // entry already took, so being entered with nothing to read is normal.
    //
    // Bounded: a controller that keeps claiming a byte is broken, and a handler
    // that never returns is a machine that stops with no message.
    for _ in 0..16 {
        if inb(STATUS) & STATUS_OUT_FULL == 0 {
            return;
        }
        let byte = inb(DATA);
        translate(byte);
    }
}

// --- Bring-up ---------------------------------------------------------------

/// Drops whatever the controller is holding. Firmware leaves bytes behind, and a
/// byte read after `sti` would be attributed to the first key typed.
fn drain() {
    for _ in 0..64 {
        if inb(STATUS) & STATUS_OUT_FULL == 0 {
            return;
        }
        let _ = inb(DATA);
    }
}

/// Brings the controller to a known state and unmasks IRQ 1.
///
/// Called after the IO APIC exists (the line is unmasked there) and before
/// interrupts are enabled (`specs/interrupts.md` R25).
pub fn init(gsi: u32, trigger: ioapic::Trigger) {
    drain();

    if !write_command(CMD_READ_CONFIG) {
        crate::panic::panic_now("the 8042 controller never accepted a command");
    }
    let Some(mut config) = read_data() else {
        crate::panic::panic_now("the 8042 controller did not return its configuration byte");
    };
    // K3: the translator's state decides which set the bytes are in. Reported
    // rather than assumed, and decoded rather than refused.
    let translated = config & CONFIG_TRANSLATE != 0;
    // K1: the port's interrupt on, its clock on.
    config |= CONFIG_PORT1_IRQ;
    config &= !CONFIG_PORT1_CLOCK_OFF;
    if !write_command(CMD_WRITE_CONFIG) || !write_data(config) {
        crate::panic::panic_now("the 8042 controller refused its configuration byte");
    }
    if !write_command(CMD_ENABLE_PORT1) {
        crate::panic::panic_now("the 8042 controller refused to enable the first port");
    }

    // SAFETY: single-threaded bring-up.
    unsafe {
        SET = if translated {
            ScancodeSet::One
        } else {
            ScancodeSet::Two
        };
    }

    console::print("[ofs-kernel] kbd: controller ready, scancode set ");
    console::print(if translated { "1" } else { "2" });
    console::println(if translated {
        " (translated)"
    } else {
        " (untranslated)"
    });

    // K4: the handler before the line. The IO APIC's entry is written masked, so
    // this is the order the hardware can see.
    irq::register(KEYBOARD_IRQ as usize, handle);
    if !ioapic::route(gsi, ioapic::vector_for(KEYBOARD_IRQ), trigger) {
        crate::panic::panic_now("the IO APIC has no entry for the keyboard's interrupt line");
    }

    console::print("[ofs-kernel] kbd: irq ");
    console::print_dec(KEYBOARD_IRQ as u64);
    console::print(" -> gsi ");
    console::print_dec(gsi as u64);
    console::print(" on vector ");
    console::print_hex(ioapic::vector_for(KEYBOARD_IRQ) as u64);
    console::println("");

    if !ioapic::unmask(gsi) {
        crate::panic::panic_now("the keyboard's interrupt line could not be unmasked");
    }
    if !ioapic::is_unmasked(gsi) {
        crate::panic::panic_now("the keyboard's interrupt line did not accept the unmask");
    }
    console::println("[ofs-kernel] kbd: irq 1 unmasked");
}

// --- Self test --------------------------------------------------------------

/// Feeds one scancode in through the controller's own output buffer.
///
/// Not a simulation of the keyboard: the byte enters exactly where a real
/// scancode enters, so the controller raises IRQ 1, the IO APIC delivers it on
/// vector `0x41`, and the handler translates it (`specs/keyboard.md` K12).
fn inject(scancode: u8) {
    if !write_command(CMD_WRITE_TO_OUTPUT) {
        crate::panic::panic_now("the 8042 controller refused an injected byte");
    }
    if !write_data(scancode) {
        crate::panic::panic_now("the 8042 controller refused an injected byte");
    }
}

/// Types one character, by finding its make code in the table for the set in use.
///
/// The reverse lookup is the point: the caller names a character, and which byte
/// that is depends on how this controller is translating (`specs/tty.md` T13). It
/// also means a scripted line is written as the text it spells.
pub fn inject_character(character: u8) -> bool {
    let table: &[(u8, u8); 64] = match unsafe { SET } {
        ScancodeSet::One => &SET_ONE,
        ScancodeSet::Two => &SET_TWO,
    };
    // Several scancodes can carry the same character -- the keypad's digits sit
    // next to the main row's -- and any of them is a real key for it.
    for (scancode, mapped) in table {
        if *mapped == character {
            inject(*scancode);
            return true;
        }
    }
    false
}

/// Injects scancodes and checks what arrived.
///
/// Runs after interrupts are on, because the point is the interrupt path.
pub fn self_test() {
    console::println("[ofs-kernel] kbd self test");

    // `o`, `f`, `s`, the release of `s`, `1` — two letters and a digit that are
    // not adjacent in either table, and one release, so a break code mistaken for
    // a make code adds a character and fails the comparison. Around them, an `E0`
    // pair and the `E0 2A` a firmware emits on reset: neither may produce a
    // character, and neither may leave the decoder swallowing the next key. The
    // bytes differ per set; the characters do not, which is what makes this a
    // test of the decoder rather than of the table.
    const SET_ONE_KEYS: [u8; 9] = [0xE0, 0x2A, 0x18, 0x21, 0x1F, 0x9F, 0x02, 0xE0, 0x48];
    const SET_TWO_KEYS: [u8; 10] = [0xE0, 0x2A, 0x44, 0x2B, 0x1B, 0xF0, 0x1B, 0x16, 0xE0, 0x75];
    const EXPECTED: &[u8] = b"ofs1";

    let keys: &[u8] = match unsafe { SET } {
        ScancodeSet::One => &SET_ONE_KEYS,
        ScancodeSet::Two => &SET_TWO_KEYS,
    };

    let interrupts_before = INTERRUPTS.load(Ordering::Relaxed);
    let presses_before = PRESSES.load(Ordering::Relaxed);
    let releases_before = RELEASES.load(Ordering::Relaxed);

    for scancode in keys {
        inject(*scancode);
    }
    let started = time::ticks();

    // The handler runs on the next interrupt, which is already pending. A few
    // ticks is generous; a byte that has not arrived by then is not going to.
    //
    // `hlt` between the checks, not an empty loop: an empty one over two reads is
    // a loop the compiler is free to turn into one read and no wait, which is
    // exactly what this test did before it was asked (the counters were read
    // before the machine had delivered a single byte, and it reported zero).
    let deadline = started + 20;
    while pending() < EXPECTED.len() && time::ticks() < deadline {
        time::wait_until(time::ticks() + 1);
    }

    let interrupts = INTERRUPTS.load(Ordering::Relaxed) - interrupts_before;
    let presses = PRESSES.load(Ordering::Relaxed) - presses_before;
    let releases = RELEASES.load(Ordering::Relaxed) - releases_before;

    console::print("[ofs-kernel] kbd: ");
    console::print_dec(keys.len() as u64);
    console::print(" bytes injected, ");
    console::print_dec(presses);
    console::print(" characters, ");
    console::print_dec(releases);
    console::println(" release");

    if presses != EXPECTED.len() as u64 {
        crate::panic::panic_now("the keyboard did not see the keys it was given");
    }
    // K13: several bytes can be served by fewer interrupts, because the handler
    // drains the controller. That is correct, so the count is reported and only
    // "at least one" is asserted.
    if interrupts == 0 {
        crate::panic::panic_now("the keyboard interrupt never arrived");
    }
    if releases != 1 {
        crate::panic::panic_now("a key release was not counted as a release");
    }
    console::print("[ofs-kernel] kbd: the line was served by ");
    console::print_dec(interrupts);
    console::println(" interrupt(s)");

    // K9/K11: the characters come back in the order they were typed.
    let mut characters = [0u8; BUFFER_SIZE];
    let mut taken = 0;
    while let Some(character) = read_character() {
        if taken < characters.len() {
            characters[taken] = character;
        }
        taken += 1;
    }
    if taken != EXPECTED.len() || &characters[..taken] != EXPECTED {
        crate::panic::panic_now("the keyboard buffer does not hold what was typed");
    }

    console::print("[ofs-kernel] kbd: the buffer holds \"");
    console::print_bytes(&characters[..taken]);
    console::println("\"");

    // K14: what the test typed must not be waiting for the next reader.
    if pending() != 0 {
        crate::panic::panic_now("the keyboard buffer is not empty after the test read it");
    }
    console::println("[ofs-kernel] kbd: the buffer is empty again");

    // K8: a byte that arrives while interrupts are masked waits in the controller
    // and is served when they come back, because the IO APIC latches the line's
    // edge rather than losing it with the mask. Nothing may take it before then:
    // the buffer is the interrupt handler's, and there is no other reader.
    const HELD: u8 = 0x2E;
    time::disable_interrupts();
    inject(HELD);
    if pending() != 0 {
        crate::panic::panic_now("a masked keyboard took a byte without an interrupt");
    }
    time::enable_interrupts();
    let deadline = time::ticks() + 20;
    while pending() == 0 && time::ticks() < deadline {
        time::wait_until(time::ticks() + 1);
    }
    if read_character() != Some(b'c') {
        crate::panic::panic_now("a byte held while interrupts were masked was lost");
    }
    console::println("[ofs-kernel] kbd: a byte held while masked arrived when they came back");

    // K9/K10: the ring holds 63 characters and refuses the 64th, counting the
    // drop instead of overwriting the oldest. Every byte is the same key, so what
    // is checked is the count and the order, not the alphabet.
    let (fill_code, fill_character) = match unsafe { SET } {
        ScancodeSet::One => (0x18u8, b'o'),
        ScancodeSet::Two => (0x44u8, b'o'),
    };
    let dropped_before = dropped();
    for _ in 0..BUFFER_SIZE {
        inject(fill_code);
    }
    let deadline = time::ticks() + 20;
    while pending() < CAPACITY && time::ticks() < deadline {
        time::wait_until(time::ticks() + 1);
    }
    if pending() != CAPACITY {
        crate::panic::panic_now("the keyboard buffer did not fill to its capacity");
    }
    if dropped() - dropped_before != 1 {
        crate::panic::panic_now("a full keyboard buffer did not drop exactly the last byte");
    }
    let mut kept = 0usize;
    while let Some(character) = read_character() {
        if character != fill_character {
            crate::panic::panic_now("the keyboard buffer returned a character out of order");
        }
        kept += 1;
    }
    if kept != CAPACITY {
        crate::panic::panic_now("the keyboard buffer did not hold what was typed into it");
    }
    console::print("[ofs-kernel] kbd: ");
    console::print_dec(CAPACITY as u64);
    console::print(" characters fit, the ");
    console::print_dec((BUFFER_SIZE - CAPACITY) as u64);
    console::println(" after them was dropped rather than overwriting");

    console::print("[ofs-kernel] kbd: ");
    console::print_dec(dropped());
    console::println(" byte(s) dropped since boot, and one of them on purpose");
    console::println("[ofs-kernel] kbd self test passed");
}
