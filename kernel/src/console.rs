//! Text console on the boot framebuffer, mirrored to the serial port.
//!
//! Every kernel message goes through here, so a panic halfway through bring-up
//! still reaches both a physical screen and the test log. The console owns no
//! allocation: it draws straight into the framebuffer the loader handed over and
//! keeps a cursor in character cells.

use crate::bootinfo::BootInfo;
use crate::font::{self, Glyphs};
use crate::mem::paging;
use crate::serial;

/// Character cell size in pixels. The 5x7 glyph is doubled to fill it.
const CELL_W: usize = font::GLYPH_W * 2;
const CELL_H: usize = font::GLYPH_H * 2 + 2;

const COLOR_BG: u32 = 0x0012_1620;
const COLOR_FG: u32 = 0x00E8_ECF0;
const COLOR_DIM: u32 = 0x009A_A4B0;

/// Boot info framebuffer formats (specs/boot-protocol.md §2).
const FMT_RGBX: u32 = 0;
const FMT_BGRX: u32 = 1;

struct Console {
    fb: *mut u8,
    width: usize,
    height: usize,
    pitch: usize,
    format: u32,
    cols: usize,
    rows: usize,
    cx: usize,
    cy: usize,
    glyphs: Glyphs,
}

impl Console {
    const fn empty() -> Self {
        Console {
            fb: core::ptr::null_mut(),
            width: 0,
            height: 0,
            pitch: 0,
            format: FMT_RGBX,
            cols: 0,
            rows: 0,
            cx: 0,
            cy: 0,
            glyphs: [[0; font::GLYPH_H]; font::GLYPH_COUNT],
        }
    }

    fn color(&self, value: u32) -> u32 {
        // Pixels are written as native-endian u32; on x86 that is little endian,
        // so the low byte lands in the first byte of the pixel.
        let r = (value >> 16) & 0xFF;
        let g = (value >> 8) & 0xFF;
        let b = value & 0xFF;
        if self.format == FMT_BGRX {
            b | (g << 8) | (r << 16)
        } else {
            r | (g << 8) | (b << 16)
        }
    }

    fn put_pixel(&mut self, x: usize, y: usize, color: u32) {
        if x >= self.width || y >= self.height {
            return;
        }
        let offset = y * self.pitch + x * 4;
        // SAFETY: the framebuffer spans height * pitch bytes and the bounds were
        // just checked, so the 4-byte store stays inside it.
        unsafe {
            core::ptr::write_unaligned(self.fb.add(offset) as *mut u32, color);
        }
    }

    fn fill_row(&mut self, y: usize, x0: usize, x1: usize, color: u32) {
        if y >= self.height {
            return;
        }
        let mut x = x0.min(self.width);
        let end = x1.min(self.width);
        while x < end {
            let offset = y * self.pitch + x * 4;
            // SAFETY: as in `put_pixel`, but with an explicit range check.
            unsafe {
                core::ptr::write_unaligned(self.fb.add(offset) as *mut u32, color);
            }
            x += 1;
        }
    }

    /// Counts pixels matching `color` inside a rectangle. Used by the console
    /// self test to prove that text really reached the framebuffer instead of
    /// only the serial port: a headless QEMU run has no other way to tell.
    fn count_color(&mut self, y0: usize, y1: usize, color: u32) -> u64 {
        let mut count = 0u64;
        for y in y0.min(self.height)..y1.min(self.height) {
            for x in 0..self.width {
                let offset = y * self.pitch + x * 4;
                // SAFETY: bounds checked by the loop limits and the pitch.
                let value = unsafe { core::ptr::read_unaligned(self.fb.add(offset) as *const u32) };
                if value == color {
                    count += 1;
                }
            }
        }
        count
    }

    fn clear(&mut self) {
        let bg = self.color(COLOR_BG);
        for y in 0..self.height {
            self.fill_row(y, 0, self.width, bg);
        }
        self.cx = 0;
        self.cy = 0;
    }

    fn scroll(&mut self) {
        let bg = self.color(COLOR_BG);
        let line_bytes = CELL_H * self.pitch;
        // SAFETY: both ranges are inside the framebuffer mapping and do not
        // overlap, which `copy` (memmove) tolerates anyway.
        unsafe {
            core::ptr::copy(
                self.fb.add(line_bytes),
                self.fb,
                line_bytes * (self.rows - 1),
            );
        }
        for y in (self.rows - 1) * CELL_H..self.rows * CELL_H {
            self.fill_row(y, 0, self.width, bg);
        }
        self.cy = self.rows - 1;
    }

    fn draw_glyph(&mut self, ch: u8, color: u32) {
        let rows = *font::lookup(&self.glyphs, ch);
        let x0 = self.cx * CELL_W;
        let y0 = self.cy * CELL_H + 1;
        for (row, mask) in rows.iter().enumerate() {
            let mut col = 0;
            while col < font::GLYPH_W {
                if mask & (1 << (font::GLYPH_W - 1 - col)) != 0 {
                    let px = x0 + col * 2;
                    let py = y0 + row * 2;
                    self.put_pixel(px, py, color);
                    self.put_pixel(px + 1, py, color);
                    self.put_pixel(px, py + 1, color);
                    self.put_pixel(px + 1, py + 1, color);
                }
                col += 1;
            }
        }
    }

    fn newline(&mut self) {
        self.cx = 0;
        self.cy += 1;
        if self.cy >= self.rows {
            self.scroll();
        }
    }

    fn put_byte(&mut self, byte: u8, color: u32) {
        match byte {
            b'\n' => self.newline(),
            b'\r' => self.cx = 0,
            b'\t' => {
                for _ in 0..4 {
                    self.put_byte(b' ', color);
                }
            }
            _ => {
                if self.cx >= self.cols {
                    self.newline();
                }
                self.draw_glyph(byte, color);
                self.cx += 1;
            }
        }
    }

    fn write_str(&mut self, s: &str, color: u32) {
        for &byte in s.as_bytes() {
            self.put_byte(byte, color);
        }
    }
}

static mut CONSOLE: Console = Console::empty();

fn console() -> *mut Console {
    // SAFETY: the console is only touched through this accessor, and every use
    // is single threaded during bring-up.
    &raw mut CONSOLE
}

pub fn is_ready() -> bool {
    // SAFETY: read-only check of a plain field.
    unsafe { (*console()).cols > 0 }
}

/// Sets up the text console from the loader's framebuffer description.
pub fn init(bi: &BootInfo) {
    if bi.fb_ptr == 0 || bi.fb_width == 0 || bi.fb_height == 0 || bi.fb_bpp != 32 {
        serial::println("[ofs-kernel] console: no usable framebuffer, serial only");
        return;
    }

    let con = console();
    // SAFETY: exclusive access during bring-up; the framebuffer is mapped into
    // the direct map by `mem::paging::init`.
    unsafe {
        (*con).fb = paging::phys_to_virt(bi.fb_ptr) as *mut u8;
        (*con).width = bi.fb_width as usize;
        (*con).height = bi.fb_height as usize;
        (*con).pitch = bi.fb_pitch as usize;
        (*con).format = bi.fb_format;
        (*con).cols = (*con).width / CELL_W;
        (*con).rows = (*con).height / CELL_H;
        (*con).glyphs = font::build();
        (*con).clear();
    }

    serial::print("[ofs-kernel] console ");
    serial::print_dec(bi.fb_width as u64);
    serial::print("x");
    serial::print_dec(bi.fb_height as u64);
    serial::print(" text ");
    // SAFETY: fields were just initialised above.
    unsafe {
        serial::print_dec((*con).cols as u64);
        serial::print("x");
        serial::print_dec((*con).rows as u64);
    }
    serial::println(" cells");
}

/// Writes a string to the screen and the serial port.
pub fn print(s: &str) {
    serial::print(s);
    if is_ready() {
        // SAFETY: exclusive access during bring-up.
        unsafe {
            (*console()).write_str(s, COLOR_FG);
        }
    }
}

/// Writes a dimmed (secondary) string to the screen; the serial port still gets
/// the plain bytes so logs stay greppable.
pub fn print_dim(s: &str) {
    serial::print(s);
    if is_ready() {
        // SAFETY: exclusive access during bring-up.
        unsafe {
            (*console()).write_str(s, COLOR_DIM);
        }
    }
}

pub fn println(s: &str) {
    print(s);
    print("\n");
}

/// Writes raw bytes, mirroring them to the serial port.
///
/// Anything that is not printable ASCII becomes `.` rather than reaching the
/// framebuffer. The console has no escape-sequence parser, but a control byte it
/// does understand (`\r`, backspace) would let a program erase what the kernel
/// printed, so a caller that is not the kernel itself does not get to send them.
pub fn print_bytes(bytes: &[u8]) {
    for &byte in bytes {
        if byte.is_ascii_graphic() || byte == b' ' || byte == b'\n' || byte == b'\t' {
            let single = [byte];
            // SAFETY: a printable ASCII byte is a one-byte UTF-8 sequence.
            print(unsafe { core::str::from_utf8_unchecked(&single) });
        } else {
            print(".");
        }
    }
}

pub fn print_hex(value: u64) {
    print("0x");
    let mut buf = [0u8; 16];
    for i in 0..16 {
        let nibble = ((value >> (60 - i * 4)) & 0xF) as u8;
        buf[i] = if nibble < 10 {
            b'0' + nibble
        } else {
            b'a' + (nibble - 10)
        };
    }
    // The buffer is pure ASCII, so this cannot fail.
    print(core::str::from_utf8(&buf).unwrap_or("?"));
}

/// Prints one byte as two lower-case hex digits, with no prefix.
///
/// The GUID and checksum printers need a field width the sixteen-digit form would
/// get wrong: a UUID read back as `0x0000002d` is a different number to a reader
/// than `2d`.
pub fn print_hex_byte(value: u8) {
    let mut buf = [0u8; 2];
    for (index, nibble) in [value >> 4, value & 0xF].iter().enumerate() {
        buf[index] = if *nibble < 10 {
            b'0' + *nibble
        } else {
            b'a' + (nibble - 10)
        };
    }
    print(core::str::from_utf8(&buf).unwrap_or("?"));
}

pub fn print_dec(mut value: u64) {
    if value == 0 {
        print("0");
        return;
    }
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    while value > 0 {
        i -= 1;
        buf[i] = b'0' + (value % 10) as u8;
        value /= 10;
    }
    print(core::str::from_utf8(&buf[i..]).unwrap_or("?"));
}

/// Verifies that the console wrote pixels: the top of the screen holds the
/// banner, so the foreground colour must appear there.
pub fn self_test() -> u64 {
    if !is_ready() {
        return 0;
    }
    // SAFETY: exclusive access during bring-up.
    unsafe {
        let con = console();
        let fg = (*con).color(COLOR_FG);
        let rows = (*con).rows.min((*con).cy + 1);
        let ink = (*con).count_color(0, rows * CELL_H, fg);
        let bg = (*con).color(COLOR_BG);
        if (*con).count_color(0, CELL_H, bg) == 0 {
            return 0;
        }
        ink
    }
}
