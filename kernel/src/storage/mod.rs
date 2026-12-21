//! Storage: block devices, the partition table, and the filesystem on top of them.
//!
//! The layer below the filesystem. A device is sectors; a partition is a device
//! that adds an offset; a table says where the partitions are. Nothing here knows
//! what a file is.
//!
//! Requirements: `specs/block.md`, `specs/ofsfs.md`.

pub mod gpt;

use crate::drivers::virtio_blk;

/// A device that reads and writes sectors.
///
/// Everything above this trait — a partition, a filesystem, `fsck` — is written
/// against these five methods, which is what makes a second device (AHCI, NVMe) a
/// new implementation and not a new layer (`specs/block.md` B1).
pub trait BlockDevice {
    fn label(&self) -> &'static str;
    fn capacity(&self) -> u64;
    fn lba_size(&self) -> u32;
    fn read(&mut self, sector: u64, count: u16, buffer: &mut [u8]) -> Result<(), ()>;
    fn write(&mut self, sector: u64, count: u16, buffer: &[u8]) -> Result<(), ()>;
    fn flush(&mut self) -> Result<(), ()>;
}

impl BlockDevice for virtio_blk::Device {
    fn label(&self) -> &'static str {
        "vda"
    }

    fn capacity(&self) -> u64 {
        virtio_blk::Device::capacity(self)
    }

    fn lba_size(&self) -> u32 {
        virtio_blk::Device::lba_size(self)
    }

    fn read(&mut self, sector: u64, count: u16, buffer: &mut [u8]) -> Result<(), ()> {
        virtio_blk::Device::read(self, sector, count, buffer)
    }

    fn write(&mut self, sector: u64, count: u16, buffer: &[u8]) -> Result<(), ()> {
        virtio_blk::Device::write(self, sector, count, buffer)
    }

    fn flush(&mut self) -> Result<(), ()> {
        virtio_blk::Device::flush(self)
    }
}

/// One partition, addressed from its first sector.
///
/// A partition is not a device of its own: it is an offset and a length applied to
/// a device. That is why the filesystem on it sees sector 0 as the start of the
/// filesystem and never has to know which partition it lives in
/// (`specs/block.md` B4).
#[derive(Clone, Copy)]
pub struct Partition {
    pub index: u32,
    pub first_lba: u64,
    pub last_lba: u64,
    pub type_guid: [u8; 16],
}

impl Partition {
    /// Sectors in the partition, inclusive of both ends as GPT states them.
    pub fn sectors(&self) -> u64 {
        if self.last_lba < self.first_lba {
            0
        } else {
            self.last_lba - self.first_lba + 1
        }
    }

    pub fn bytes(&self, lba_size: u32) -> u64 {
        self.sectors() * lba_size as u64
    }

    /// Reads a sector of the partition, translating to the device's numbering.
    pub fn read(
        &self,
        device: &mut dyn BlockDevice,
        sector: u64,
        count: u16,
        buffer: &mut [u8],
    ) -> Result<(), ()> {
        if sector + count as u64 > self.sectors() {
            crate::console::print("[ofs-kernel] partition ");
            crate::console::print_dec(self.index as u64);
            crate::console::println(": a read past its last sector");
            return Err(());
        }
        device.read(self.first_lba + sector, count, buffer)
    }

}

/// The boot's storage self test: find the device, read the table, and read the
/// filesystem's first block through the partition.
///
/// Read-only on purpose. The write proof lives in [`write_self_test`], which runs
/// after the boot budget has been measured (`specs/block.md` §7).
pub fn self_test() {
    use crate::console;

    if virtio_blk::init().is_none() {
        console::println("[ofs-kernel] storage: no virtio-blk device");
        return;
    }

    // SAFETY: bring-up is over, interrupts for this device are off, and this runs on
    // the boot CPU before any other CPU has work.
    let Some(device) = (unsafe { virtio_blk::device() }) else {
        return;
    };

    let lba = device.lba_size();
    let sector_bytes = lba as usize;
    let mut sector = ::alloc::vec![0u8; sector_bytes];

    // The protective MBR, then the table. `gpt::read` is the only place that knows
    // the layout, and it is a pure function of the bytes it is handed.
    let table = match gpt::read(device, &mut sector) {
        Ok(table) => table,
        Err(reason) => {
            console::print("[ofs-kernel] gpt: ");
            console::println(reason);
            return;
        }
    };
    console::print("[ofs-kernel] gpt: ");
    console::print(device.label());
    console::print(" has ");
    console::print_dec(table.entry_count as u64);
    console::print(" entries of ");
    console::print_dec(table.entry_size as u64);
    console::print(" bytes at lba ");
    console::print_dec(table.entry_lba);
    console::print(", header at ");
    console::print_dec(table.header_lba);
    console::print(", ");
    console::print_dec(table.entries.len() as u64);
    console::println(" in use");

    let mut ofsfs = None;
    for entry in &table.entries {
        console::print("[ofs-kernel] gpt: partition ");
        console::print_dec(entry.index as u64);
        console::print(" [");
        console::print_dec(entry.first_lba);
        console::print("..");
        console::print_dec(entry.last_lba);
        console::print("] ");
        console::print_dec(entry.bytes(lba) / (1024 * 1024));
        console::print(" MiB type ");
        gpt::print_guid(&entry.type_guid);
        console::println("");
        if entry.type_guid == gpt::OFSFS_TYPE {
            ofsfs = Some(*entry);
        }
    }

    let Some(partition) = ofsfs else {
        console::println("[ofs-kernel] gpt: no ofsfs partition");
        return;
    };
    console::print("[ofs-kernel] gpt: ofsfs on partition ");
    console::print_dec(partition.index as u64);
    console::print(", ");
    console::print_dec(partition.sectors());
    console::println(" sectors");

    // The filesystem's magic, at offset 16 of its first block: the first sixteen
    // bytes are the checksum, so a reader that looked at byte zero would be looking
    // at a hash. A read that forgot the partition offset would find the MBR's
    // zeroes here instead (`specs/ofsfs.md` F1, `specs/block.md` B4).
    if partition.read(device, 0, 1, &mut sector).is_err() {
        console::println("[ofs-kernel] blk: the ofsfs partition could not be read");
        return;
    }
    console::print("[ofs-kernel] blk: partition block 0 reads ");
    for byte in &sector[16..20] {
        console::print_hex_byte(*byte);
    }
    let mut magic = [b'.'; 4];
    for (slot, byte) in magic.iter_mut().zip(sector[16..20].iter()) {
        if byte.is_ascii_graphic() || *byte == b' ' {
            *slot = *byte;
        }
    }
    console::print(" (");
    // SAFETY: every byte kept above is printable ASCII, which is valid UTF-8.
    console::print(unsafe { core::str::from_utf8_unchecked(&magic) });
    console::println(")");

    // The write proof is left to `write_self_test`, which runs after the boot budget
    // has been measured: a flush is a synchronous call into the host's disk, and on
    // a 5400 rpm drive it costs four hundred milliseconds that have nothing to do
    // with what the kernel does at boot. A product boot reads its disk; the writer
    // is a test, and it is measured on its own (`specs/block.md` §7).
    console::println("[ofs-kernel] storage self test passed");
}

/// The write half: a scratch sector written, flushed and read back.
///
/// Runs after the boot budget, through the `BlockDevice` trait the filesystem will
/// use — calling the driver's own methods would prove the driver and not the layer.
/// The sector is in the gap between the table and the first partition, which nothing
/// else uses, so the image can be regenerated after the run without losing anything.
pub fn write_self_test() {
    use crate::console;

    // SAFETY: as in `self_test`: bring-up is over and the device is used under the
    // kernel lock by one CPU at a time.
    let Some(device) = (unsafe { virtio_blk::device() }) else {
        return;
    };
    let lba_size = device.lba_size();
    let sector_bytes = lba_size as usize;
    let requests = device.requests();
    let device: &mut dyn BlockDevice = device;
    let scratch = 32u64;
    let pattern: [u8; 8] = [0x4F, 0x46, 0x53, 0x21, 0x5A, 0xA5, 0x00, 0xFF];
    let mut buffer = ::alloc::vec![0u8; sector_bytes];
    buffer[..8].copy_from_slice(&pattern);
    if device.write(scratch, 1, &buffer).is_err() || device.flush().is_err() {
        console::println("[ofs-kernel] blk: the scratch write failed");
        return;
    }
    buffer.fill(0);
    if device.read(scratch, 1, &mut buffer).is_err() {
        console::println("[ofs-kernel] blk: the scratch read failed");
        return;
    }
    if buffer[..8] != pattern {
        console::println("[ofs-kernel] blk: the sector read back is not the one written");
        return;
    }
    console::print("[ofs-kernel] blk: sector ");
    console::print_dec(scratch);
    console::print(" written, flushed and read back, ");
    console::print_dec(requests);
    console::println(" request(s)");
    console::println("[ofs-kernel] storage write test passed");
}
