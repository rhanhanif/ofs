//! virtio-blk: one queue, one request at a time, polled to completion.
//!
//! virtio 1.0 splits a device into four memory-mapped areas — common
//! configuration, notifications, interrupt status, device-specific configuration —
//! and puts the driver's state in three arrays it allocates itself: a descriptor
//! table, an available ring and a used ring. The driver fills a chain of
//! descriptors, publishes its index in the available ring, writes the queue number
//! to the notification area, and reads the used ring to learn that the device is
//! done. That is the whole protocol this slice uses (`specs/block.md` §4).
//!
//! Requirements: `specs/block.md` B1–B7, T1–T10.

use crate::cpu::percpu::KERNEL_LOCK;
use crate::drivers::pci;
use crate::mem::{frame, paging};
use crate::time;

/// Descriptors in the queue: a power of two the device accepts, and enough for one
/// three-descriptor request with room to spare.
const QUEUE_SIZE: u16 = 8;

/// Bytes in the data buffer. One 4 KiB frame, so a request can be up to eight
/// sectors; `specs/block.md` B3 puts the conversion at the caller.
const DATA_BYTES: usize = 4096;

/// How long a transfer may take before it is an error (`specs/block.md` B6).
const TIMEOUT_MICROS: u64 = 1_000_000;

// --- The configuration area's register offsets (virtio 1.0 §4.1.4) ---------

const COMMON_DEVICE_FEATURE_SELECT: usize = 0x00;
const COMMON_DEVICE_FEATURE: usize = 0x04;
const COMMON_DRIVER_FEATURE_SELECT: usize = 0x08;
const COMMON_DRIVER_FEATURE: usize = 0x0C;
const COMMON_DEVICE_STATUS: usize = 0x14;
const COMMON_QUEUE_SELECT: usize = 0x16;
const COMMON_QUEUE_SIZE: usize = 0x18;
const COMMON_QUEUE_ENABLE: usize = 0x1C;
const COMMON_QUEUE_NOTIFY_OFF: usize = 0x1E;
const COMMON_QUEUE_DESC: usize = 0x20;
const COMMON_QUEUE_DRIVER: usize = 0x28;
const COMMON_QUEUE_DEVICE: usize = 0x30;

const STATUS_ACKNOWLEDGE: u8 = 1;
const STATUS_DRIVER: u8 = 2;
const STATUS_DRIVER_OK: u8 = 4;
const STATUS_FEATURES_OK: u8 = 8;
const STATUS_FAILED: u8 = 0x80;

/// Feature 32, `VIRTIO_F_VERSION_1`: the only one this driver negotiates.
const FEATURE_VERSION_1_HIGH: u32 = 1 << 0;

// --- Request types (virtio 1.0 §5.2.6) -------------------------------------

const REQ_IN: u32 = 0;
const REQ_OUT: u32 = 1;
const REQ_FLUSH: u32 = 4;

// --- The three arrays the driver owns --------------------------------------

#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct Descriptor {
    address: u64,
    length: u32,
    flags: u16,
    next: u16,
}

const DESC_NEXT: u16 = 1;
const DESC_WRITE: u16 = 2;

#[repr(C, align(2))]
struct Available {
    flags: u16,
    index: u16,
    ring: [u16; QUEUE_SIZE as usize],
}

#[repr(C, align(4))]
struct Used {
    flags: u16,
    index: u16,
    ring: [UsedElement; QUEUE_SIZE as usize],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct UsedElement {
    id: u32,
    length: u32,
}

#[repr(C)]
struct RequestHeader {
    kind: u32,
    reserved: u32,
    sector: u64,
}

/// One block device, with the frames its queue and buffers live in.
pub struct Device {
    common: *mut u8,
    notify: *mut u8,
    notify_multiplier: u32,
    isr: *mut u8,
    config: *mut u8,

    capacity: u64,
    lba_size: u32,

    desc: *mut Descriptor,
    avail: *mut Available,
    used: *mut Used,
    header: *mut RequestHeader,
    status: *mut u8,
    data: *mut u8,

    seen_used: u16,
    requests: u64,
    /// The sector and kind of the request in flight, so a timeout names them
    /// instead of printing a sector that means nothing for a flush.
    pending_sector: u64,
    pending_kind: u32,
}

// The device is reached from one CPU under the kernel lock (`specs/block.md` T10).
unsafe impl Send for Device {}

static mut DEVICE: Option<Device> = None;

/// The device this kernel found, if it found one.
///
/// SAFETY: the caller runs under the kernel lock, and the device is written once
/// during bring-up.
pub unsafe fn device() -> Option<&'static mut Device> {
    let slot = &raw mut DEVICE;
    // SAFETY: one writer during bring-up; every later use is under the lock.
    unsafe { (*slot).as_mut() }
}

impl Device {
    pub fn capacity(&self) -> u64 {
        self.capacity
    }

    pub fn lba_size(&self) -> u32 {
        self.lba_size
    }

    pub fn requests(&self) -> u64 {
        self.requests
    }

    /// Reads `count` sectors starting at `sector` into `buffer`.
    ///
    /// The buffer is filled through the device's own frame, so the caller's pointer
    /// may be anywhere: alignment is the driver's problem, not the caller's
    /// (`specs/block.md` B3).
    pub fn read(&mut self, sector: u64, count: u16, buffer: &mut [u8]) -> Result<(), ()> {
        let per = self.sectors_per_request();
        let mut done = 0u32;
        let mut left = count;
        while left > 0 {
            let chunk = left.min(per);
            let at = done as usize * self.lba_size as usize;
            self.transfer(REQ_IN, sector + done as u64, chunk, &mut buffer[at..])?;
            done += chunk as u32;
            left -= chunk;
        }
        Ok(())
    }

    /// Writes `count` sectors from `buffer`.
    pub fn write(&mut self, sector: u64, count: u16, buffer: &[u8]) -> Result<(), ()> {
        // The transfer path copies into the device's own frame and back, so it needs
        // a mutable view of bytes it only reads. The copy is what makes the caller's
        // alignment irrelevant (`specs/block.md` B3).
        let per = self.sectors_per_request();
        let mut staging = ::alloc::vec![0u8; per as usize * self.lba_size as usize];
        let mut done = 0u32;
        let mut left = count;
        while left > 0 {
            let chunk = left.min(per);
            let at = done as usize * self.lba_size as usize;
            let bytes = chunk as usize * self.lba_size as usize;
            staging[..bytes].copy_from_slice(&buffer[at..at + bytes]);
            self.transfer(REQ_OUT, sector + done as u64, chunk, &mut staging)?;
            done += chunk as u32;
            left -= chunk;
        }
        Ok(())
    }

    /// Sectors one request can carry: the data frame is one 4 KiB page, and a
    /// request larger than that is split rather than refused. A table read is
    /// 16 KiB, which is four requests, and the layer above asked for a range and
    /// not for a chunk size (`specs/block.md` B3).
    fn sectors_per_request(&self) -> u16 {
        (DATA_BYTES / self.lba_size as usize) as u16
    }

    /// Asks the device to put everything it has accepted on the medium.
    pub fn flush(&mut self) -> Result<(), ()> {
        // SAFETY: the queue and the frames belong to this device.
        unsafe {
            let header = &mut *self.header;
            header.kind = REQ_FLUSH;
            header.reserved = 0;
            header.sector = 0;
            *self.status = 0xFF;
            let header_phys = paging::virt_to_phys(self.header as u64);
            let status_phys = paging::virt_to_phys(self.status as u64);
            // A flush has no data descriptor: two descriptors, not three. The header
            // still has to say `NEXT`, or the device sees a one-descriptor chain and
            // waits for a status byte it was never given -- a timeout in the write
            // path that has nothing wrong with it.
            self.submit(&[(header_phys, 16, DESC_NEXT), (status_phys, 1, DESC_WRITE)])?;
            self.check_status()
        }
    }

    fn transfer(
        &mut self,
        kind: u32,
        sector: u64,
        count: u16,
        buffer: &mut [u8],
    ) -> Result<(), ()> {
        let bytes = count as usize * self.lba_size as usize;
        if bytes == 0 || bytes > DATA_BYTES {
            console_line("blk: a request of ", bytes as u64, " bytes is not one this driver makes");
            return Err(());
        }
        if count == 0 {
            return Ok(());
        }
        if sector + count as u64 > self.capacity {
            console_line("blk: sector ", sector, " is past the end of the device");
            return Err(());
        }
        if buffer.len() < bytes {
            console_line("blk: the caller's buffer holds fewer bytes than the request", buffer.len() as u64, "");
            return Err(());
        }

        // SAFETY: the queue, the header, the status byte and the data frame belong to
        // this device, and nothing else touches them while the lock is held.
        unsafe {
            let header = &mut *self.header;
            header.kind = kind;
            header.reserved = 0;
            header.sector = sector;
            *self.status = 0xFF;

            if kind == REQ_OUT {
                core::ptr::copy_nonoverlapping(buffer.as_ptr(), self.data, bytes);
            }

            let header_phys = paging::virt_to_phys(self.header as u64);
            let data_phys = paging::virt_to_phys(self.data as u64);
            let status_phys = paging::virt_to_phys(self.status as u64);
            let data_flags = if kind == REQ_IN { DESC_WRITE } else { 0 };
            self.submit(&[
                (header_phys, 16, DESC_NEXT),
                (data_phys, bytes as u32, DESC_NEXT | data_flags),
                (status_phys, 1, DESC_WRITE),
            ])?;
            self.check_status()?;

            if kind == REQ_IN {
                core::ptr::copy_nonoverlapping(self.data, buffer.as_mut_ptr(), bytes);
            }
        }
        Ok(())
    }

    /// Publishes a chain of descriptors and waits for the used ring to say it is
    /// done.
    fn submit(&mut self, chain: &[(u64, u32, u16)]) -> Result<(), ()> {
        // SAFETY: the header is this device's frame and write_hdr has just filled it.
        unsafe {
            self.pending_sector = (*self.header).sector;
            self.pending_kind = (*self.header).kind;
        }
        // SAFETY: the descriptor table, the available ring and the used ring are
        // this device's frames, and one request is in flight at a time.
        unsafe {
            let count = chain.len();
            for (index, (address, length, flags)) in chain.iter().enumerate() {
                let next = if index + 1 < count {
                    (index + 1) as u16
                } else {
                    0
                };
                let descriptor = &mut *self.desc.add(index);
                descriptor.address = *address;
                descriptor.length = *length;
                descriptor.flags = *flags;
                descriptor.next = next;
            }

            let avail = &mut *self.avail;
            // The chain starts at descriptor zero every time: the previous request
            // has been reaped, so the device no longer reads those descriptors.
            avail.ring[(avail.index % QUEUE_SIZE) as usize] = 0;
            core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
            avail.index = avail.index.wrapping_add(1);
            core::sync::atomic::fence(core::sync::atomic::Ordering::Release);

            // The notification is a write to the notify area at the offset the
            // common configuration reported, scaled by the multiplier the notify
            // capability carries. Writing the queue number at offset zero instead is
            // the mistake that makes a device sit silently with a full queue.
            let offset = core::ptr::read_volatile(self.common.add(COMMON_QUEUE_NOTIFY_OFF) as *const u16);
            let at = self
                .notify
                .add(offset as usize * self.notify_multiplier as usize);
            core::ptr::write_volatile(at as *mut u16, 0);

            // Completion. The used index is a free-running 16-bit counter, so
            // "done" is "not equal to what it was", never "greater than".
            let started = time::monotonic_micros();
            loop {
                let used = &*self.used;
                let index = core::ptr::read_volatile(&used.index);
                if index != self.seen_used {
                    self.seen_used = index;
                    break;
                }
                if time::monotonic_micros().saturating_sub(started) > TIMEOUT_MICROS {
                    // A flush names no sector, because it has none: the message says
                    // what was asked for, and what it asks for is what a reader needs
                    // to know (`specs/block.md` B6).
                    match self.pending_kind {
                        REQ_FLUSH => crate::console::println(
                            "[ofs-kernel] blk: the device did not answer a flush within a second",
                        ),
                        REQ_IN => console_line(
                            "blk: the device did not answer a read within a second at sector ",
                            self.pending_sector,
                            "",
                        ),
                        _ => console_line(
                            "blk: the device did not answer a write within a second at sector ",
                            self.pending_sector,
                            "",
                        ),
                    }
                    return Err(());
                }
                core::hint::spin_loop();
            }

            // Acknowledge whatever the device raised, even though this slice polls:
            // a device with an unacked interrupt stops raising it (`specs/block.md`
            // T8).
            core::ptr::read_volatile(self.isr);
            self.requests += 1;
            Ok(())
        }
    }

    fn check_status(&self) -> Result<(), ()> {
        // SAFETY: the status byte is this device's frame.
        let status = unsafe { core::ptr::read_volatile(self.status) };
        match status {
            0 => Ok(()),
            1 => {
                console_line("blk: the device reported an I/O error, request ", self.requests, "");
                Err(())
            }
            2 => {
                console_line("blk: the device does not support request ", self.requests, "");
                Err(())
            }
            other => {
                console_line("blk: the device left status ", other as u64, "");
                Err(())
            }
        }
    }
}

fn console_line(first: &str, value: u64, last: &str) {
    crate::console::print("[ofs-kernel] ");
    crate::console::print(first);
    crate::console::print_dec(value);
    crate::console::println(last);
}

// --- Register access -------------------------------------------------------

/// Reads and writes to a `u32` register of the common configuration.
///
/// SAFETY: `base` is the mapped common configuration of a device that answered the
/// capability walk, and `offset` is one of the constants above.
unsafe fn read32(base: *mut u8, offset: usize) -> u32 {
    unsafe { core::ptr::read_volatile(base.add(offset) as *const u32) }
}

unsafe fn write32(base: *mut u8, offset: usize, value: u32) {
    unsafe { core::ptr::write_volatile(base.add(offset) as *mut u32, value) }
}

unsafe fn read16(base: *mut u8, offset: usize) -> u16 {
    unsafe { core::ptr::read_volatile(base.add(offset) as *const u16) }
}

unsafe fn write16(base: *mut u8, offset: usize, value: u16) {
    unsafe { core::ptr::write_volatile(base.add(offset) as *mut u16, value) }
}

unsafe fn write64(base: *mut u8, offset: usize, value: u64) {
    unsafe { core::ptr::write_volatile(base.add(offset) as *mut u64, value) }
}

unsafe fn read64(base: *mut u8, offset: usize) -> u64 {
    unsafe { core::ptr::read_volatile(base.add(offset) as *const u64) }
}

unsafe fn read8(base: *mut u8, offset: usize) -> u8 {
    unsafe { core::ptr::read_volatile(base.add(offset)) }
}

unsafe fn write8(base: *mut u8, offset: usize, value: u8) {
    unsafe { core::ptr::write_volatile(base.add(offset), value) }
}

// --- Bring-up -------------------------------------------------------------

/// Finds the first virtio-blk device and prepares it for requests.
///
/// Returns the log line's worth of what was found, or `None` when there is no
/// device, which is a normal machine: a kernel that refuses to boot without a disk
/// is a kernel that cannot boot a live image.
pub fn init() -> Option<()> {
    KERNEL_LOCK.enter();
    let prepared = init_locked();
    KERNEL_LOCK.leave();
    prepared
}

fn init_locked() -> Option<()> {
    let mut found: Option<pci::Device> = None;
    pci::enumerate(|device| {
        if found.is_some() {
            return;
        }
        // Two forms, both required (`specs/block.md` T1): the class and subclass a
        // modern device reports, and the transitional device ID. A driver that knew
        // only one of them would miss the other's machine.
        let by_class = device.class == 0x01 && device.subclass == 0x00;
        let by_id = device.device == 0x1042 || device.device == 0x1001;
        let is_virtio = device.vendor == 0x1AF4 && (by_class || by_id);
        if is_virtio {
            found = Some(*device);
        }
    });
    let device = found?;
    pci::enable_device(&device);

    crate::console::print("[ofs-kernel] blk: virtio-blk at ");
    pci::print_address(&device);
    crate::console::print(", vendor ");
    crate::console::print_hex(device.vendor as u64);
    crate::console::print(" device ");
    crate::console::print_hex(device.device as u64);
    crate::console::print(" class ");
    crate::console::print_hex_byte(device.class);
    crate::console::print_hex_byte(device.subclass);
    crate::console::println("");

    if device.device == 0x1001 {
        // The legacy interface has no capabilities and no queue negotiation, and
        // this driver implements virtio 1.0 only (`specs/block.md` §4).
        crate::console::println("[ofs-kernel] blk: legacy virtio is not this driver's interface");
        return None;
    }

    // The four areas, by `cfg_type` (`specs/block.md` T2).
    let mut common = 0u64;
    let mut notify = 0u64;
    let mut isr = 0u64;
    let mut config = 0u64;
    let mut notify_multiplier = 0u32;
    for (id, _at, body) in pci::capabilities(&device) {
        if id != 0x09 {
            continue;
        }
        // `virtio_pci_cap` after the two-byte PCI header: len, then `cfg_type`,
        // then the BAR, then the ID, then two bytes of padding, then the offset.
        // Getting this off by one reads `cap_len` as the type, which matches no
        // branch below and leaves every area zero.
        let cfg_type = body[3];
        let bar_index = body[4] as usize;
        let offset = u32::from_le_bytes([body[8], body[9], body[10], body[11]]) as u64;
        let length = u32::from_le_bytes([body[12], body[13], body[14], body[15]]) as u64;
        if bar_index >= 6 || length == 0 {
            continue;
        }
        let base = match device.bars[bar_index] {
            pci::Bar::Memory { base, .. } => base,
            // A virtio control area in an I/O BAR is the legacy layout, which this
            // driver does not implement (`specs/block.md` §4).
            _ => continue,
        };
        // The direct map covers RAM, and a 64-bit BAR on q35 sits at 512 GiB, which
        // is not RAM and not mapped. Touching it unmapped is a page fault in a
        // driver that has not printed anything yet, so the window is mapped first
        // and the failure names the device.
        paging::map_mmio(base, length);
        match cfg_type {
            1 => common = base + offset,
            2 => {
                notify = base + offset;
                notify_multiplier = u32::from_le_bytes([body[16], body[17], body[18], body[19]]);
            }
            3 => isr = base + offset,
            4 => config = base + offset,
            _ => {}
        }
    }
    if common == 0 || notify == 0 || isr == 0 || config == 0 {
        crate::console::println("[ofs-kernel] blk: the device is missing a control area, not using it");
        return None;
    }

    // The queue's frames. Physical addresses go to the device; the direct map is
    // how this CPU reads the same bytes.
    let desc_phys = frame::alloc_zeroed()?;
    let avail_phys = frame::alloc_zeroed()?;
    let used_phys = frame::alloc_zeroed()?;
    let header_phys = frame::alloc_zeroed()?;
    let data_phys = frame::alloc_zeroed()?;

    let mut device_state = Device {
        common: paging::phys_to_virt(common) as *mut u8,
        notify: paging::phys_to_virt(notify) as *mut u8,
        notify_multiplier,
        isr: paging::phys_to_virt(isr) as *mut u8,
        config: paging::phys_to_virt(config) as *mut u8,
        capacity: 0,
        lba_size: 512,
        desc: paging::phys_to_virt(desc_phys) as *mut Descriptor,
        avail: paging::phys_to_virt(avail_phys) as *mut Available,
        used: paging::phys_to_virt(used_phys) as *mut Used,
        header: paging::phys_to_virt(header_phys) as *mut RequestHeader,
        status: (paging::phys_to_virt(header_phys) as *mut u8).wrapping_add(16),
        data: paging::phys_to_virt(data_phys) as *mut u8,
        seen_used: 0,
        requests: 0,
        pending_sector: 0,
        pending_kind: REQ_IN,
    };

    // SAFETY: every pointer above is a mapped frame and the register offsets are the
    // contract's.
    let ready = handshake(&mut device_state, desc_phys, avail_phys, used_phys);
    if !ready {
        return None;
    }

    // SAFETY: one writer during bring-up.
    unsafe {
        let slot = &raw mut DEVICE;
        *slot = Some(device_state);
    }
    Some(())
}

/// The status handshake, feature negotiation and queue setup.
fn handshake(device: &mut Device, desc: u64, avail: u64, used: u64) -> bool {
    // SAFETY: the pointers are this device's control areas.
    unsafe {
        // Reset: a device out of the firmware's hands has whatever status the
        // firmware left, and zero means "begin again".
        write8(device.common, COMMON_DEVICE_STATUS, 0);
        write8(device.common, COMMON_DEVICE_STATUS, STATUS_ACKNOWLEDGE);
        write8(device.common, COMMON_DEVICE_STATUS, STATUS_ACKNOWLEDGE | STATUS_DRIVER);

        // What the device offers, for the log: a driver that silently ignores a
        // feature the device needed is a driver that misbehaves on the next device.
        write32(device.common, COMMON_DEVICE_FEATURE_SELECT, 0);
        let low = read32(device.common, COMMON_DEVICE_FEATURE);
        write32(device.common, COMMON_DEVICE_FEATURE_SELECT, 1);
        let high = read32(device.common, COMMON_DEVICE_FEATURE);
        if high & FEATURE_VERSION_1_HIGH == 0 {
            crate::console::println("[ofs-kernel] blk: the device is not virtio 1.0, not using it");
            return false;
        }
        crate::console::print("[ofs-kernel] blk: features ");
        crate::console::print_hex(high as u64);
        crate::console::print(":");
        crate::console::print_hex(low as u64);
        crate::console::println("");

        // Empty except `VIRTIO_F_VERSION_1` (`specs/block.md` T3).
        write32(device.common, COMMON_DRIVER_FEATURE_SELECT, 0);
        write32(device.common, COMMON_DRIVER_FEATURE, 0);
        write32(device.common, COMMON_DRIVER_FEATURE_SELECT, 1);
        write32(device.common, COMMON_DRIVER_FEATURE, FEATURE_VERSION_1_HIGH);

        write8(
            device.common,
            COMMON_DEVICE_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
        );
        let status = read8(device.common, COMMON_DEVICE_STATUS);
        if status & STATUS_FEATURES_OK == 0 || status & STATUS_FAILED != 0 {
            crate::console::println("[ofs-kernel] blk: the device refused the feature set");
            return false;
        }

        // One queue, sized to what both sides accept.
        write16(device.common, COMMON_QUEUE_SELECT, 0);
        let offered = read16(device.common, COMMON_QUEUE_SIZE);
        if offered == 0 {
            crate::console::println("[ofs-kernel] blk: the device offers no queue");
            return false;
        }
        let size = if offered < QUEUE_SIZE { offered } else { QUEUE_SIZE };
        write16(device.common, COMMON_QUEUE_SIZE, size);
        write64(device.common, COMMON_QUEUE_DESC, desc);
        write64(device.common, COMMON_QUEUE_DRIVER, avail);
        write64(device.common, COMMON_QUEUE_DEVICE, used);
        write16(device.common, COMMON_QUEUE_ENABLE, 1);

        write8(
            device.common,
            COMMON_DEVICE_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
        );

        // Capacity and sector size, from the device-specific configuration.
        let capacity = read64(device.config, 0);
        device.capacity = capacity;
        device.lba_size = 512;

        crate::console::print("[ofs-kernel] blk: queue ");
        crate::console::print_dec(size as u64);
        crate::console::print(" descriptors, ");
        crate::console::print_dec(capacity);
        crate::console::print(" sectors of ");
        crate::console::print_dec(device.lba_size as u64);
        crate::console::print(" bytes (");
        crate::console::print_dec(capacity * device.lba_size as u64 / (1024 * 1024));
        crate::console::println(" MiB)");
    }
    true
}
