//! The devices on the PCI bus, found through configuration space.
//!
//! Two ports and one bit: write an address to `0xCF8`, read or write the double
//! word it names at `0xCFC`. That is the whole of the configuration mechanism, and
//! it works on every machine this kernel targets (`specs/block.md` T1, T2).
//!
//! Requirements: `specs/block.md` §4.

use crate::console;

/// The register that selects a bus/slot/function/dword.
const CONFIG_ADDRESS: u16 = 0x0CF8;
/// The register the selected dword appears in.
const CONFIG_DATA: u16 = 0x0CFC;

/// A device found on the bus, with the two things a driver needs: where it is and
/// what its memory-mapped control areas are.
#[derive(Clone, Copy)]
pub struct Device {
    pub bus: u8,
    pub slot: u8,
    pub function: u8,
    pub vendor: u16,
    pub device: u16,
    pub class: u8,
    pub subclass: u8,
    /// Base address registers, in the order the device lists them.
    pub bars: [Bar; 6],
}

/// One base address register, after the 64-bit forms have been joined up.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Bar {
    /// Not assigned, or a memory BAR whose low bit says I/O.
    None,
    Memory { base: u64, size: u64 },
    Io { base: u16, size: u32 },
}

fn config_address(bus: u8, slot: u8, function: u8, offset: u8) -> u32 {
    // Bit 31 says "configuration mechanism one", bits 30..24 are reserved and must
    // be zero, then bus, slot, function and the dword offset. A device that ignores
    // the reserved bits answers a register that is not the one asked for, which is
    // the classic way a PCI probe reads another function's vendor ID.
    0x8000_0000
        | ((bus as u32) << 16)
        | ((slot as u32) << 11)
        | ((function as u32) << 8)
        | ((offset as u32) & 0xFC)
}

/// Reads one dword of a device's configuration space.
pub fn read_config(bus: u8, slot: u8, function: u8, offset: u8) -> u32 {
    // SAFETY: port I/O to the configuration mechanism, whose two ports are fixed by
    // the architecture. Interrupts are off during bring-up, and the address register
    // is written before the data register is read.
    unsafe {
        core::arch::asm!("out dx, eax", in("dx") CONFIG_ADDRESS, in("eax") config_address(bus, slot, function, offset), options(nostack, preserves_flags));
        let value: u32;
        core::arch::asm!("in eax, dx", in("dx") CONFIG_DATA, out("eax") value, options(nostack, preserves_flags));
        value
    }
}

/// Writes one dword of a device's configuration space.
pub fn write_config(bus: u8, slot: u8, function: u8, offset: u8, value: u32) {
    // SAFETY: as in `read_config`.
    unsafe {
        core::arch::asm!("out dx, eax", in("dx") CONFIG_ADDRESS, in("eax") config_address(bus, slot, function, offset), options(nostack, preserves_flags));
        core::arch::asm!("out dx, eax", in("dx") CONFIG_DATA, in("eax") value, options(nostack, preserves_flags));
    }
}

fn read_u8(bus: u8, slot: u8, function: u8, offset: u8) -> u8 {
    let dword = read_config(bus, slot, function, offset & 0xFC);
    ((dword >> ((offset & 3) * 8)) & 0xFF) as u8
}

fn read_u16(bus: u8, slot: u8, function: u8, offset: u8) -> u16 {
    let dword = read_config(bus, slot, function, offset & 0xFC);
    ((dword >> ((offset & 2) * 8)) & 0xFFFF) as u16
}

fn write_u16(bus: u8, slot: u8, function: u8, offset: u8, value: u16) {
    let shift = (offset & 2) * 8;
    let old = read_config(bus, slot, function, offset & 0xFC);
    let new = (old & !(0xFFFFu32 << shift)) | ((value as u32) << shift);
    write_config(bus, slot, function, offset & 0xFC, new);
}

/// The size of a memory BAR: write all ones, read back, and the lowest set bit is
/// the size.
///
/// The read-back is why a probe has to save and restore the register: the all-ones
/// write is how the device is asked what it wants, and it destroys the address the
/// firmware assigned. A probe that forgets to restore leaves a device unmapped and
/// a driver reading address zero.
fn bar_size(bus: u8, slot: u8, function: u8, index: u8) -> u64 {
    let offset = 0x10 + index * 4;
    let original = read_config(bus, slot, function, offset);
    write_config(bus, slot, function, offset, 0xFFFF_FFFF);
    let mask = read_config(bus, slot, function, offset) & !0xF;
    write_config(bus, slot, function, offset, original);
    if mask == 0 {
        return 0;
    }
    (!mask as u64).wrapping_add(1) & 0xFFFF_FFFF
}

fn read_bar(bus: u8, slot: u8, function: u8, index: u8) -> Bar {
    let offset = 0x10 + index * 4;
    let value = read_config(bus, slot, function, offset);
    if value & 1 != 0 {
        // I/O space: the address is 16 bits and the size comes from the same
        // all-ones probe.
        let size = bar_size(bus, slot, function, index) as u32;
        return Bar::Io {
            base: (value & !3) as u16,
            size,
        };
    }
    // Bits 2:1 of a memory BAR's first dword are its width: 00 is 32-bit and 10 is
    // 64-bit, with the upper half in the next register. (01 and 11 are reserved.)
    // A 64-bit BAR is not a curiosity: a q35 machine puts one above 4 GiB, so a
    // driver that only understood the 32-bit form reads base zero.
    let kind = (value >> 1) & 3;
    if kind == 0 {
        return Bar::Memory {
            base: (value & !0xF) as u64,
            size: bar_size(bus, slot, function, index),
        };
    }
    if kind == 2 {
        // The low half of a 64-bit BAR. The size probe has to run on the pair, or
        // the answer is the size of the low half alone.
        let high = read_config(bus, slot, function, offset + 4);
        let base = ((high as u64) << 32) | (value & !0xF) as u64;
        let size = bar_size(bus, slot, function, index) * 2;
        return Bar::Memory { base, size };
    }
    Bar::None
}

/// Reads one device, or `None` when nothing answers at that address.
pub fn read_device(bus: u8, slot: u8, function: u8) -> Option<Device> {
    let vendor = read_u16(bus, slot, function, 0);
    if vendor == 0xFFFF {
        return None;
    }
    let device = read_u16(bus, slot, function, 2);
    let class = read_u8(bus, slot, function, 0x0B);
    let subclass = read_u8(bus, slot, function, 0x0A);

    let mut bars = [Bar::None; 6];
    let mut index = 0u8;
    while index < 6 {
        let bar = read_bar(bus, slot, function, index);
        if let Bar::Memory { size, .. } = bar {
            // A 64-bit BAR owns the register above it, so that one is skipped
            // rather than read as a second, unrelated base.
            let low = read_config(bus, slot, function, 0x10 + index * 4);
            if (low >> 1) & 3 == 1 {
                bars[index as usize] = bar;
                index += 2;
                continue;
            }
            let _ = size;
        }
        bars[index as usize] = bar;
        index += 1;
    }

    Some(Device {
        bus,
        slot,
        function,
        vendor,
        device,
        class,
        subclass,
        bars,
    })
}

/// Walks the PCI capability list of one function.
///
/// The list is a chain of bytes at arbitrary offsets in configuration space: the
/// first pointer is in the status register at `0x34`, each capability's second byte
/// is the next offset, and `0` ends the list. Vendor-specific capabilities (ID
/// `0x09`) carry the structure virtio uses to describe its four control areas
/// (`specs/block.md` T2).
pub fn capabilities(device: &Device) -> CapabilityList {
    let status = read_u16(device.bus, device.slot, device.function, 0x06);
    let first = if status & (1 << 4) != 0 {
        read_u8(device.bus, device.slot, device.function, 0x34) & !3
    } else {
        0
    };
    CapabilityList {
        device: *device,
        next: first,
        walked: 0,
    }
}

pub struct CapabilityList {
    device: Device,
    next: u8,
    walked: u8,
}

impl Iterator for CapabilityList {
    /// `(capability id, offset, first four bytes of its body)`.
    type Item = (u8, u8, [u8; 24]);

    fn next(&mut self) -> Option<Self::Item> {
        // A chain is bounded by the 256-byte configuration space; a device that
        // points back into it is broken, and the counter is what stops the walk.
        while self.next != 0 && self.walked < 48 {
            let at = self.next;
            self.walked += 1;
            let id = read_u8(self.device.bus, self.device.slot, self.device.function, at);
            self.next = read_u8(
                self.device.bus,
                self.device.slot,
                self.device.function,
                at + 1,
            ) & !3;
            let mut body = [0u8; 24];
            for (index, byte) in body.iter_mut().enumerate() {
                *byte = read_u8(
                    self.device.bus,
                    self.device.slot,
                    self.device.function,
                    at + index as u8,
                );
            }
            return Some((id, at, body));
        }
        None
    }
}

/// Enables memory-space decoding and bus mastering for a device.
///
/// Both are off after reset. A driver that maps its BAR but never sets the memory
/// bit reads zeroes out of a region the device is not answering, which looks
/// exactly like a device that is not there.
pub fn enable_device(device: &Device) {
    let command = read_u16(device.bus, device.slot, device.function, 0x04);
    write_u16(
        device.bus,
        device.slot,
        device.function,
        0x04,
        command | (1 << 1) | (1 << 2),
    );
}

/// Prints every function on bus 0, and returns the ones that answer.
///
/// One line per device is the whole inventory this slice needs: it makes a machine
/// whose layout differs from QEMU's visible in the log instead of mysterious.
pub fn enumerate<F: FnMut(&Device)>(mut visit: F) {
    for slot in 0..32u8 {
        let Some(first) = read_device(0, slot, 0) else {
            continue;
        };
        visit(&first);
        // A multi-function device has bit 7 of its header type set; a single one
        // may still answer on function 0 only, so functions 1.. are only probed
        // when the device says there are more.
        let header = read_u8(0, slot, 0, 0x0E);
        if header & 0x80 != 0 {
            for function in 1..8u8 {
                if let Some(device) = read_device(0, slot, function) {
                    visit(&device);
                }
            }
        }
    }
}

/// A device's address as `bus:slot.function`, for a log line.
pub fn print_address(device: &Device) {
    console::print_dec(device.bus as u64);
    console::print(":");
    console::print_dec(device.slot as u64);
    console::print(".");
    console::print_dec(device.function as u64);
}
