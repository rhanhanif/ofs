//! Early serial console (COM1). Used by every bring-up path, including panic.

use core::arch::asm;

const COM1: u16 = 0x3F8;

pub fn outb(port: u16, value: u8) {
    // SAFETY: fixed legacy port; no memory is touched.
    unsafe {
        asm!("out dx, al", in("dx") port, in("al") value, options(nomem, nostack, preserves_flags));
    }
}

pub fn init() {
    outb(COM1 + 1, 0x00); // no interrupts
    outb(COM1 + 3, 0x80); // DLAB on
    outb(COM1 + 0, 0x03); // 38400 baud
    outb(COM1 + 1, 0x00);
    outb(COM1 + 3, 0x03); // 8N1
    outb(COM1 + 2, 0xC7); // FIFO on, cleared
    outb(COM1 + 4, 0x03); // DTR + RTS
}

pub fn print(s: &str) {
    for &byte in s.as_bytes() {
        outb(COM1, byte);
    }
}

pub fn print_dec(mut value: u64) {
    if value == 0 {
        outb(COM1, b'0');
        return;
    }
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    while value > 0 {
        i -= 1;
        buf[i] = b'0' + (value % 10) as u8;
        value /= 10;
    }
    for &b in buf[i..].iter() {
        outb(COM1, b);
    }
}

/// Serial line output. Kept separate from `console` because the panic path and
/// the loader handshake still need a raw sink.
pub fn println(s: &str) {
    print(s);
    print("\r\n");
}
