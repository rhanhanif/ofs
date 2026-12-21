//! Storage: block devices, the partition table, and the filesystem on top of them.
//!
//! The layer below the filesystem. A device is sectors; a partition is a device
//! that adds an offset; a table says where the partitions are. Nothing here knows
//! what a file is.
//!
//! Requirements: `specs/block.md`, `specs/ofsfs.md`.

pub mod blake3;
pub mod gpt;

use crate::drivers::virtio_blk;

/// Bytes in a filesystem block: 64 KiB, the only size version 1 reads
/// (`specs/ofsfs.md` F1).
pub const BLOCK_BYTES: usize = 65536;

/// The superblock's magic, eight bytes (`specs/ofsfs.md` §5).
pub const OFSFS_MAGIC: [u8; 8] = *b"OFSFS\r\n\x00";

/// A device that reads and writes sectors.
///
/// Everything above this trait — a partition, a filesystem, `fsck` — is written
/// against these five methods, which is what makes a second device (AHCI, NVMe) a
/// new implementation and not a new layer (`specs/block.md` B1).
pub trait BlockDevice {
    /// What to call this device in an error line. A device is `vda`; a partition
    /// held as a device is `vda0`, because an error that named the disk and not the
    /// partition would send a reader to the wrong place on a disk with four of them.
    fn label(&self) -> &str;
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

}

/// A partition held as a device: the offset arithmetic and the range check, and
/// nothing else.
///
/// This is what a filesystem is handed. It reads sector 0 of `vda0` and knows
/// nothing about the table, the offset, or the disk underneath — which is what makes
/// a second filesystem, or the same filesystem on a whole disk with no table, the
/// same code (`specs/block.md` B4).
pub struct PartitionDevice<'a> {
    device: &'a mut dyn BlockDevice,
    partition: Partition,
    /// `vda0`: the underlying device's name and this partition's index. Held as
    /// bytes because `label` returns a slice borrowed from `self`.
    label: [u8; 12],
    label_len: usize,
}

impl<'a> PartitionDevice<'a> {
    pub fn new(device: &'a mut dyn BlockDevice, partition: Partition) -> Self {
        let mut label = [0u8; 12];
        let base = b"vda";
        label[..base.len()].copy_from_slice(base);
        let mut label_len = base.len();

        let mut digits = [0u8; 3];
        let mut count = 0;
        let mut value = partition.index;
        loop {
            digits[count] = b'0' + (value % 10) as u8;
            count += 1;
            value /= 10;
            if value == 0 {
                break;
            }
        }
        for digit in digits[..count].iter().rev() {
            label[label_len] = *digit;
            label_len += 1;
        }

        Self {
            device,
            partition,
            label,
            label_len,
        }
    }

    /// True when `count` sectors starting at `sector` are all inside the partition.
    ///
    /// `checked_add` because a caller's arithmetic can overflow, and a wrap would
    /// turn a refusal into a read of the disk's first sector.
    fn inside(&self, sector: u64, count: u16) -> bool {
        match sector.checked_add(count as u64) {
            Some(end) => end <= self.partition.sectors(),
            None => false,
        }
    }

    /// Says no, and says where. The numbers are the partition's own: a reader who
    /// sees `past the partition's 16384 sectors` does not have to subtract an offset.
    fn refuse(&self, what: &str, sector: u64, count: u16) {
        crate::console::print("[ofs-kernel] ");
        crate::console::print(self.label());
        crate::console::print(": a ");
        crate::console::print(what);
        crate::console::print(" of ");
        crate::console::print_dec(count as u64);
        crate::console::print(" sector(s) at ");
        crate::console::print_dec(sector);
        crate::console::print(" is past the partition's ");
        crate::console::print_dec(self.partition.sectors());
        crate::console::println(" sectors");
    }
}

impl BlockDevice for PartitionDevice<'_> {
    fn label(&self) -> &str {
        core::str::from_utf8(&self.label[..self.label_len]).unwrap_or("vda?")
    }

    fn capacity(&self) -> u64 {
        self.partition.sectors()
    }

    fn lba_size(&self) -> u32 {
        self.device.lba_size()
    }

    fn read(&mut self, sector: u64, count: u16, buffer: &mut [u8]) -> Result<(), ()> {
        if !self.inside(sector, count) {
            self.refuse("read", sector, count);
            return Err(());
        }
        self.device.read(self.partition.first_lba + sector, count, buffer)
    }

    fn write(&mut self, sector: u64, count: u16, buffer: &[u8]) -> Result<(), ()> {
        if !self.inside(sector, count) {
            self.refuse("write", sector, count);
            return Err(());
        }
        self.device.write(self.partition.first_lba + sector, count, buffer)
    }

    fn flush(&mut self) -> Result<(), ()> {
        self.device.flush()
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

    // From here on the disk is reached the way a filesystem reaches it: through a
    // partition held as a device, which applies the offset and checks the range.
    let mut held = PartitionDevice::new(device, partition);

    // The filesystem's magic, at offset 16 of its first block: the first sixteen
    // bytes are the checksum, so a reader that looked at byte zero would be looking
    // at a hash. A read that forgot the partition offset would find the MBR's
    // zeroes here instead (`specs/ofsfs.md` F1, `specs/block.md` B4).
    if held.read(0, 1, &mut sector).is_err() {
        console::println("[ofs-kernel] blk: the ofsfs partition could not be read");
        return;
    }
    console::print("[ofs-kernel] blk: ");
    console::print(held.label());
    console::print(" block 0 reads ");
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

    // The partition's own last sector, by the partition's numbering: the read that
    // proves the extent is where the table said and not one sector short. The last
    // sector of the image's partition is inside the file, so this succeeds; the
    // next read is the one that must not.
    let last = held.capacity() - 1;
    if held.read(last, 1, &mut sector).is_err() {
        console::println("[ofs-kernel] blk: the partition's last sector could not be read");
        return;
    }
    console::print("[ofs-kernel] blk: ");
    console::print(held.label());
    console::print(" sector ");
    console::print_dec(last);
    console::println(" is its last, and reads");

    // The filesystem's own block: 64 KiB, checksummed with BLAKE3 over the block with
    // the checksum field zeroed (`specs/ofsfs.md` §6.1, F5). The image was written by
    // the host's independent implementation, so agreement here is agreement between
    // two implementations and not a block agreeing with itself.
    let mut block = ::alloc::vec![0u8; BLOCK_BYTES];
    if held.read(0, (BLOCK_BYTES / held.lba_size() as usize) as u16, &mut block).is_err() {
        console::println("[ofs-kernel] ofsfs: the superblock block could not be read");
        return;
    }
    let mut stored = [0u8; 16];
    stored.copy_from_slice(&block[..16]);
    let mut zeroed = block.clone();
    zeroed[..16].fill(0);
    let computed = blake3::truncated(&zeroed);
    console::print("[ofs-kernel] ofsfs: superblock checksum ");
    console::print(if computed == stored { "ok" } else { "MISMATCH" });
    console::print(", generation ");
    console::print_dec(u64::from_le_bytes([
        block[40], block[41], block[42], block[43], block[44], block[45], block[46], block[47],
    ]));
    console::println("");
    if computed != stored {
        console::print("[ofs-kernel] ofsfs: the block carries ");
        for byte in stored.iter() {
            console::print_hex_byte(*byte);
        }
        console::print(" and hashes to ");
        for byte in computed.iter() {
            console::print_hex_byte(*byte);
        }
        console::println("");
        return;
    }

    // F1's order: the checksum first, then the magic. A block that hashes correctly
    // and is not a superblock is what the order exists for — the hash proves the bytes
    // were not damaged, and the magic proves they are this filesystem's.
    if &block[16..24] != OFSFS_MAGIC {
        console::print("[ofs-kernel] ofsfs: the block is not a superblock, its magic is ");
        for byte in &block[16..24] {
            console::print_hex_byte(*byte);
        }
        console::println("");
        return;
    }
    // The bytes, not the claim: a line that said "magic OFSFS" after a check that was
    // skipped would be a false statement in a log a reader is meant to trust, and the
    // break that skipped the check proved it -- the line printed anyway.
    console::print("[ofs-kernel] ofsfs: magic ");
    for byte in &block[16..24] {
        console::print_hex_byte(*byte);
    }
    console::println(" (OFSFS), and the checksum covers it");

    // The refusal, asked for on purpose: a read that starts where the partition ends
    // must be refused by the layer and not left to the disk, which would happily
    // return the next partition's first sector (`specs/block.md` B4). A boot that
    // never asks is a boot that never proves the check exists.
    if held.read(held.capacity(), 1, &mut sector).is_ok() {
        console::println("[ofs-kernel] blk: a read past the partition's end was allowed");
        return;
    }
    console::println("[ofs-kernel] blk: the read past the partition's end was refused");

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
