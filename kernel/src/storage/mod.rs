//! Storage: block devices, the partition table, and the filesystem on top of them.
//!
//! The layer below the filesystem. A device is sectors; a partition is a device
//! that adds an offset; a table says where the partitions are. Nothing here knows
//! what a file is.
//!
//! Requirements: `specs/block.md`, `specs/ofsfs.md`.

pub mod blake3;
pub mod gpt;
pub mod ofsfs;
pub mod sandbox;
pub mod enforce;
pub mod sandbox_test;
pub mod pkg;

use crate::drivers::virtio_blk;

/// Bytes in a filesystem block: 64 KiB, the only size version 1 reads
/// (`specs/ofsfs.md` F1).
pub const BLOCK_BYTES: usize = 65536;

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

/// The mount the boot measured, kept for [`read_self_test`], which runs after the
/// budget line. A verified superblock is a fact and the partition is six numbers, so
/// what is kept is the two facts and not the device: the reader re-opens the device the
/// way the writer does, and no handle is held across the boundary.
///
/// SAFETY: written once by [`self_test`] on the boot CPU before any other CPU has work,
/// and read once by [`read_self_test`] on the same CPU.
static mut MOUNTED: Option<(Partition, ofsfs::Superblock)> = None;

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

    // The filesystem: mounted, not merely read. Both copies, the checks in F1's order,
    // the newer generation (F2), the features (F3), and no write at all (F4). What
    // comes back is the only thing above this layer that may address a block by
    // number, and it says how many there are (`specs/ofsfs.md` §5.1).
    let mounted = match ofsfs::mount(&mut held) {
        Ok(mounted) => mounted,
        Err(()) => {
            console::println("[ofs-kernel] ofsfs: not mounted");
            return;
        }
    };
    let superblock = mounted.superblock();
    console::print("[ofs-kernel] ofsfs: a superblock from the ");
    console::print(match superblock.copy {
        ofsfs::Copy::Primary => "primary",
        ofsfs::Copy::Secondary => "secondary",
    });
    console::print(", generation ");
    console::print_dec(superblock.generation);
    console::print(", oldest live ");
    console::print_dec(superblock.oldest_live);
    console::print(", roots ");
    console::print_dec(superblock.root);
    console::print(" ");
    console::print_dec(superblock.subvolume_tree);
    console::print(" ");
    console::print_dec(superblock.free_tree);
    console::print(" ");
    console::print_dec(superblock.pending_free_tree);
    console::println("");
    console::print("[ofs-kernel] ofsfs: ");
    console::print_dec(mounted.block_count());
    console::println(" blocks is this device written out exactly");

    // The mount is kept for the read path's own self test, which runs after the budget
    // line: ten questions are a test and not something a boot does, the same reason the
    // scratch write sits out there (`specs/ofsfs.md` §7.4, `specs/block.md` §8).
    //
    // SAFETY: this is the boot CPU, before any other CPU has work, and this is the only
    // write of the pair.
    unsafe {
        MOUNTED = Some((partition, *superblock));
    }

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

/// The one disk filesystem, asked by a handle from the ramfs namespace's `/disk/`
/// prefix (`specs/ramfs.md` F23).
///
/// It lives here, behind a function and not a pointer, for the same reason the mount does:
/// there is one disk and one writer, and a program that could name a second would be a
/// program that could name a block. A call re-reads the inode by number, because a handle
/// that kept an extent root across a commit would be reading somebody else's blocks.
/// Opens a path on the disk filesystem and returns `(inode, size)`, which is what a handle
/// keeps (`specs/ramfs.md` F23). Resolution happens once, here: an open that re-resolved on
/// every read would follow a rename under the caller, and a handle is supposed to name a
/// file and not a name.
pub fn disk_open(path: &[u8]) -> Result<(u64, u64), i64> {
    // SAFETY: `self_test` wrote this on the boot CPU and finished; nothing writes it after.
    let mounted = unsafe { MOUNTED };
    let Some((partition, superblock)) = mounted else {
        return Err(-2); // ENOENT: no disk filesystem is mounted.
    };
    // SAFETY: bring-up is over and the device is used under the kernel lock by one CPU.
    let Some(device) = (unsafe { virtio_blk::device() }) else {
        return Err(-2);
    };
    let Ok(text) = core::str::from_utf8(path) else {
        return Err(-22); // EINVAL: a path that is not text cannot name a file here.
    };
    let mut held = PartitionDevice::new(device, partition);
    let mut reader = ofsfs::read::Reader::new(&mut held, superblock);
    // The disk filesystem's root is `/`, so the prefix's tail is spelled with a leading
    // slash: `/disk/hello.txt` is `/hello.txt` there.
    let mut owned = ::alloc::vec![b'/'];
    owned.extend_from_slice(text.as_bytes());
    let Ok(path) = core::str::from_utf8(&owned) else {
        return Err(-22);
    };
    match reader.resolve(path) {
        Ok(inode) => {
            if !inode.is_regular() {
                return Err(-21); // EISDIR: a directory has no bytes to read.
            }
            Ok((inode.number, inode.size))
        }
        Err(_) => Err(-2), // ENOENT: the read path has already said what it could not find.
    }
}

pub fn disk_read(inode: u64, offset: u64, into: &mut [u8]) -> Result<u64, i64> {
    // SAFETY: `self_test` wrote this on the boot CPU and finished; nothing writes it after.
    let mounted = unsafe { MOUNTED };
    let Some((partition, superblock)) = mounted else {
        return Err(-2); // ENOENT: no disk filesystem is mounted.
    };
    // SAFETY: bring-up is over and the device is used under the kernel lock by one CPU.
    let Some(device) = (unsafe { virtio_blk::device() }) else {
        return Err(-2);
    };
    let mut held = PartitionDevice::new(device, partition);
    let mut reader = ofsfs::read::Reader::new(&mut held, superblock);
    match reader.read_inode(inode, offset, into.len() as u64) {
        Ok(bytes) => {
            let count = bytes.len().min(into.len());
            into[..count].copy_from_slice(&bytes[..count]);
            Ok(count as u64)
        }
        Err(_) => Err(-5), // EIO: the read path refused, and it has already said why.
    }
}

/// Takes a snapshot of the root subvolume (`specs/syscall-ofs.md` F24).
///
/// The name is a file name in the sense this kernel already has: no slashes, not empty, at
/// most 63 bytes. A name that already exists is refused rather than replaced, because a
/// snapshot is a thing a user asks for by name and two records under one key would be a tree
/// that cannot be searched.
pub fn snap_create(name: &[u8]) -> Result<u64, i64> {
    if name.is_empty() || name.len() > 63 || name.contains(&b'/') {
        return Err(-22); // EINVAL
    }
    // SAFETY: `self_test` wrote this on the boot CPU and finished; nothing writes it after.
    let mounted = unsafe { MOUNTED };
    let Some((partition, superblock)) = mounted else {
        return Err(-2);
    };
    // SAFETY: bring-up is over and the device is used under the kernel lock by one CPU.
    let Some(device) = (unsafe { virtio_blk::device() }) else {
        return Err(-2);
    };
    let mut held = PartitionDevice::new(device, partition);
    // F24: one name, one record. The commit path treats a duplicate as a no-op, which is
    // right for the boot's own test and wrong for a caller who asked for a snapshot and
    // would be told one was made -- so the refusal is here, before the transaction.
    if ofsfs::commit::snapshot_generation_of(&mut held, &superblock, name).is_some() {
        return Err(-17); // EEXIST
    }
    let Ok(mut space) = ofsfs::space::FreeSpace::read(&mut held, &superblock) else {
        return Err(-5); // EIO: the free space does not add up and has said so.
    };
    match ofsfs::commit::snapshot(&mut held, &superblock, &mut space, name) {
        Ok(after) => {
            // The superblock the commit left behind is what the next call must build on, and
            // the mount is the one place this kernel keeps it.
            // SAFETY: one writer, under the kernel lock, on the boot CPU's thread of control.
            unsafe {
                MOUNTED = Some((partition, after));
            }
            // The id is the number the record carries, and the record is read back rather
            // than computed, so the two cannot disagree.
            match ofsfs::commit::snapshot_generation_of(&mut held, &after, name) {
                Some(generation) => Ok(generation),
                None => Err(-5),
            }
        }
        Err(()) => Err(-5),
    }
}

/// Points the root subvolume back at a snapshot (`specs/syscall-ofs.md` F25).
pub fn snap_activate(generation: u64) -> Result<u64, i64> {
    // SAFETY: as above: one writer, under the kernel lock.
    let mounted = unsafe { MOUNTED };
    let Some((partition, superblock)) = mounted else {
        return Err(-2);
    };
    // SAFETY: as above.
    let Some(device) = (unsafe { virtio_blk::device() }) else {
        return Err(-2);
    };
    let mut held = PartitionDevice::new(device, partition);
    let Ok(mut space) = ofsfs::space::FreeSpace::read(&mut held, &superblock) else {
        return Err(-5);
    };
    // The id a snapshot was given is its generation, so the record is found by that number
    // rather than by a name: a snapshot a caller renamed is still the same snapshot.
    let Some(name) = ofsfs::commit::snapshot_name_of(&mut held, &superblock, generation) else {
        return Err(-2);
    };
    match ofsfs::commit::rollback(&mut held, &superblock, &mut space, &name) {
        Ok(after) => {
            // SAFETY: as above.
            unsafe {
                MOUNTED = Some((partition, after));
            }
            Ok(0)
        }
        Err(()) => Err(-5),
    }
}

/// The two snapshot calls, through the same entry points the syscalls use
/// (`specs/syscall-ofs.md` F24, F25).
///
/// The boot's own commit test already proves that a snapshot and a rollback work; what this
/// proves is that they work *by name and id* rather than by a path the kernel chose, and that
/// the mount moves forward with them — a second call that used the stale superblock would
/// write a generation the medium has already left.
pub fn snap_namespace_test() {
    use crate::console;

    let Ok(generation) = snap_create(b"sysnap") else {
        console::println("[ofs-kernel] ofsfs: snap_create would not make a snapshot");
        return;
    };
    console::print("[ofs-kernel] ofsfs: snap_create made a snapshot, id ");
    console::print_dec(generation);
    console::println("");
    // The same name twice is a record twice under one key, which is a tree nobody can
    // search, so the second call refuses instead of making a second snapshot.
    match snap_create(b"sysnap") {
        Ok(_) => console::println("[ofs-kernel] ofsfs: snap_create made a second snapshot of one name"),
        Err(error) => {
            console::print("[ofs-kernel] ofsfs: snap_create of the same name is refused with ");
            console::print_dec((-error) as u64);
            console::println("");
        }
    }
    match snap_activate(generation) {
        Ok(0) => {
            console::print("[ofs-kernel] ofsfs: snap_activate rolled back to id ");
            console::print_dec(generation);
            console::println("");
        }
        _ => console::println("[ofs-kernel] ofsfs: snap_activate would not roll back"),
    }
    match snap_activate(generation + 1000) {
        Ok(_) => console::println("[ofs-kernel] ofsfs: snap_activate accepted an id no snapshot has"),
        Err(error) => {
            console::print("[ofs-kernel] ofsfs: snap_activate of an unknown id is refused with ");
            console::print_dec((-error) as u64);
            console::println("");
        }
    }
}

/// The capabilities of the running application, if the running program is an installed one.
///
/// There is no notion of "the running application" in this slice: the programs that run are
/// the boot's own test images, and a package has an app view and no launched process. So the
/// honest answer is `None`, which `enforce::check` turns into a refusal — and the boot proves
/// both halves by asking a package's own capability list separately, in
/// `sandbox_test::boot_test`.
pub fn app_caps() -> Option<::alloc::string::String> {
    let app = crate::sched::current_app();
    if app == 0 {
        return None;
    }
    // The caps file is read through the same read path every other file is, and a failure to
    // read it is `None` and not a crash: an application whose capability list cannot be read is
    // an application with no capabilities.
    // SAFETY: `self_test` wrote this on the boot CPU and finished; nothing writes it after.
    let mounted = unsafe { MOUNTED };
    let Some((partition, superblock)) = mounted else {
        return None;
    };
    // SAFETY: bring-up is over and the device is used under the kernel lock by one CPU.
    let Some(device) = (unsafe { virtio_blk::device() }) else {
        return None;
    };
    let mut held = PartitionDevice::new(device, partition);
    let mut reader = ofsfs::read::Reader::new(&mut held, superblock);
    let path = "/apps/com.example.hello/caps";
    let inode = reader.resolve(path).ok()?;
    let contents = reader.read(path, &inode).ok()?;
    core::str::from_utf8(&contents.bytes).ok().map(|text| text.into())
}

/// The index of the application a path inside `/apps/<id>/…` names, or 0 for a path that is
/// not inside an app view.
///
/// The id is compared against the applications this boot has installed, which is one in this
/// slice, so the table is a constant and the answer is a comparison rather than a lookup.
pub fn app_index(path: &[u8]) -> u8 {
    const INSTALLED: [&str; 1] = ["com.example.hello"];
    let Some(rest) = path.strip_prefix(b"/apps/") else {
        return 0;
    };
    for (index, id) in INSTALLED.iter().enumerate() {
        let id = id.as_bytes();
        if rest.len() > id.len() && rest.starts_with(id) {
            let tail = &rest[id.len()..];
            if tail[0] == b'/' {
                return (index + 1) as u8;
            }
        }
    }
    0
}

/// Installs the package the kernel carries: one file, one generation
/// (`specs/pkg-ofs.md` §8.3).
///
/// The steps are §8's as far as this slice goes — read the header, take the payload, walk it,
/// write the file through the commit path — so the bytes are on the medium before the
/// generation that names them and a refusal at any point leaves the filesystem as it was.
/// The content-addressed store, the sandbox and the launcher entry are not here; the spec
/// names them rather than leaving a reader to guess.
pub fn install_self_test() {
    use crate::console;

    // SAFETY: `self_test` wrote this on the boot CPU and finished; nothing writes it after.
    let mounted = unsafe { MOUNTED };
    let Some((partition, superblock)) = mounted else {
        return;
    };
    // SAFETY: bring-up is over and the device is used under the kernel lock by one CPU.
    let Some(device) = (unsafe { virtio_blk::device() }) else {
        return;
    };
    let mut held = PartitionDevice::new(device, partition);

    // The free space is read once, before the store directory is made, and the same list is
    // carried through the install: two reads would let the first one's allocations be
    // invisible to the second.
    let Ok(mut space) = ofsfs::space::FreeSpace::read(&mut held, &superblock) else {
        return;
    };

    let carried = match pkg::carried() {
        Ok(carried) => carried,
        Err(refusal) => {
            refusal.say("vector");
            return;
        }
    };
    // Both files, in one transaction: a package installs as a set or not at all
    // (`specs/generations.md` §4.1 step 4). A file whose content is already on the medium is
    // not written again — the object's name is its hash, so the check is one lookup
    // (`specs/generations.md` §4.1.1).
    let mut files: ::alloc::vec::Vec<(::alloc::vec::Vec<u8>, ::alloc::vec::Vec<u8>)> =
        ::alloc::vec::Vec::new();
    let mut reused = 0u64;
    // The store is a directory (`specs/generations.md` §2), made once and reused: a second
    // boot finds it instead of failing on a name that is already there.
    let mut reader = ofsfs::read::Reader::new(&mut held, superblock);
    let (superblock, store) = match reader.resolve("/system") {
        Ok(inode) => (superblock, inode.number),
        Err(_) => {
            let Ok((after, inode)) =
                ofsfs::commit::create_dir(&mut held, &superblock, &mut space, 1, b"system")
            else {
                console::println("[ofs-kernel] pkg: the store directory did not commit");
                return;
            };
            // SAFETY: one writer, under the kernel lock, on the boot CPU's thread of control.
            unsafe {
                MOUNTED = Some((partition, after));
            }
            (after, inode)
        }
    };
    // `/system/store` is the directory `specs/generations.md` §2 names. The two-level fan-out
    // under it is for a filesystem with thousands of objects; with two, the level that matters
    // is the one that makes the path the documented one.
    let (superblock, objects) = match ofsfs::read::Reader::new(&mut held, superblock)
        .resolve("/system/store")
    {
        Ok(inode) => (superblock, inode.number),
        Err(_) => {
            let Ok((after, inode)) =
                ofsfs::commit::create_dir(&mut held, &superblock, &mut space, store, b"store")
            else {
                console::println("[ofs-kernel] pkg: /system/store did not commit");
                return;
            };
            // SAFETY: as above: one writer, under the kernel lock.
            unsafe {
                MOUNTED = Some((partition, after));
            }
            (after, inode)
        }
    };
    let mut reader = ofsfs::read::Reader::new(&mut held, superblock);
    console::print("[ofs-kernel] pkg: the store is inode ");
    console::print_dec(store);
    console::println("");
    for name in ["hello.txt", "readme.txt"] {
        match pkg::payload_file(carried.payload(), name) {
            Ok(file) => {
                let object = pkg::object_name(file.data);
                let text = core::str::from_utf8(&object).unwrap_or("");
                let path = ::alloc::format!("/system/store/{}", text);
                if reader.resolve(&path).is_ok() {
                    reused += 1;
                    continue;
                }
                files.push((object, file.data.to_vec()));
            }
            Err(fault) => {
                fault.say(name);
                return;
            }
        }
    }
    // The profile is written in the same transaction as the objects it names, so the
    // generation that has the profile has the files it lists (`specs/generations.md` §3.1).
    // A reinstall that writes no object gets no profile either: a generation that names
    // nothing new is a generation a rollback would have to undo for no reason.
    if !files.is_empty() {
        let next = superblock.generation + 1;
        let profile = pkg::profile_cbor(
            next,
            superblock.generation,
            "install",
            "com.example.hello",
            "1.0.0",
            &crate::storage::blake3::hash(carried.payload()),
        );
        files.push((pkg::profile_name(next), profile));
    }
    let borrowed: ::alloc::vec::Vec<(&[u8], &[u8])> = files
        .iter()
        .map(|(name, data)| (name.as_slice(), data.as_slice()))
        .collect();
    // Nothing new to write is the whole point of a content-addressed name: the install says so
    // and commits nothing, because a generation that names no new object is a generation a
    // rollback would have to undo for no reason.
    if borrowed.is_empty() {
        console::print("[ofs-kernel] pkg: nothing to write, ");
        console::print_dec(reused);
        console::println(" object(s) were already there");
        return;
    }
    let Ok(mut space) = ofsfs::space::FreeSpace::read(&mut held, &superblock) else {
        return;
    };
    match ofsfs::commit::create_in(&mut held, &superblock, &mut space, objects, &borrowed) {
        Ok(after) => {
            // SAFETY: one writer, under the kernel lock, on the boot CPU's thread of control.
            unsafe {
                MOUNTED = Some((partition, after));
            }
            console::print("[ofs-kernel] pkg: installed ");
            console::print_dec(files.len() as u64);
            console::print(" files in one generation");
            console::print(", at generation ");
            console::print_dec(after.generation);
            console::print(", ");
            console::print_dec(reused);
            console::println(" object(s) were already there");
            // Read it back through the path a program takes, so "installed" is a claim about
            // bytes on the medium and not about a return value.
            let mut reader = ofsfs::read::Reader::new(&mut held, after);
            let hello = pkg::object_name(b"Hello from a package.");
            let hello_text = core::str::from_utf8(&hello).unwrap_or("");
            let hello_path = ::alloc::format!("/system/store/{}", hello_text);
            match reader.resolve(&hello_path) {
                Ok(inode) => match reader.read(&hello_path, &inode) {
                    Ok(contents) => {
                        console::print("[ofs-kernel] pkg: ");
                        console::print(&hello_path);
                        console::print(" reads \"");
                        for byte in contents.bytes.iter() {
                            console::print(core::str::from_utf8(core::slice::from_ref(byte)).unwrap_or("?"));
                        }
                        console::println("\" after the install");
                    }
                    Err(refusal) => refusal.say(&hello_path),
                },
                Err(refusal) => refusal.say(&hello_path),
            }
            // The profile is the generation's manifest, so the boot reads it the same way a
            // package manager would: by name, through the read path, and prints its size.
            let mut packages_copy: ::alloc::vec::Vec<u8> = ::alloc::vec::Vec::new();
            let profile = pkg::profile_name(after.generation);
            let profile_text = core::str::from_utf8(&profile).unwrap_or("");
            let profile_path = ::alloc::format!("/system/store/{}", profile_text);
            match reader.resolve(&profile_path) {
                Ok(inode) => {
                    console::print("[ofs-kernel] pkg: ");
                    console::print(&profile_path);
                    console::print(" is ");
                    console::print_dec(inode.size);
                    console::println(" bytes of manifest");
                    // The bytes, by hash: the host's `mkpkg.py` builds the same map for the
                    // same inputs, and two implementations of one format are compared by what
                    // they produce and not by what they believe.
                    if let Ok(contents) = reader.read(&profile_path, &inode) {
                        let digest = crate::storage::blake3::hash(&contents.bytes);
                        console::print("[ofs-kernel] pkg: its bytes hash to ");
                        for byte in digest[..8].iter() {
                            console::print_hex_byte(*byte);
                        }
                        console::println("");
                    }
                    // Read it back the way a rollback would: the profile's `packages` array,
                    // found by key and copied verbatim rather than decoded and re-encoded.
                    if let Ok(contents) = reader.read(&profile_path, &inode) {
                        match pkg::profile_packages(&contents.bytes) {
                            Some(packages) => {
                                console::print("[ofs-kernel] pkg: its packages array is ");
                                console::print_dec(packages.len() as u64);
                                console::println(" bytes");
                                packages_copy.extend_from_slice(packages);
                            }
                            None => console::println("[ofs-kernel] pkg: its packages array is missing"),
                        }
                    }
                }
                Err(refusal) => refusal.say(&profile_path),
            }

            // §4.4 at the package level: the new generation's package set is the previous
            // one's, copied. Nothing is deleted and nothing is re-encoded -- the array's own
            // bytes go into a profile whose `reason` says what happened.
            if !packages_copy.is_empty() {
                let next = after.generation + 1;
                let rolled = pkg::profile_cbor_with(next, after.generation, "rollback", &packages_copy);
                let name = pkg::profile_name(next);
                match ofsfs::space::FreeSpace::read(&mut held, &after) {
                    Ok(mut space) => {
                        let one: [(&[u8], &[u8]); 1] = [(name.as_slice(), rolled.as_slice())];
                        match ofsfs::commit::create_in(&mut held, &after, &mut space, objects, &one) {
                            Ok(done) => {
                                console::print("[ofs-kernel] pkg: rolled back to generation ");
                                console::print_dec(done.generation);
                                console::print(", carrying ");
                                console::print_dec(packages_copy.len() as u64);
                                console::println(" bytes of package set");
                            }
                            Err(()) => console::println("[ofs-kernel] pkg: the rollback did not commit"),
                        }
                    }
                    Err(_) => console::println("[ofs-kernel] pkg: the rollback had no free space"),
                }
            }

            // The app view (`docs/05-PACKAGES.md` §2): a directory per application holding
            // its capabilities and a pointer to its objects. A symlink would be
            // `/apps/<id>/root`; this filesystem has no symlinks yet, so the pointer is a
            // file naming the directory, and `specs/pkg-ofs.md` §8.4 says so.
            if let Some(done) = app_view(&mut held, after) {
                // SAFETY: one writer, under the kernel lock, on the boot CPU's thread of
                // control. Without this the next self test builds on the generation before
                // the app view and commits that number again, replacing it.
                unsafe {
                    MOUNTED = Some((partition, done));
                }
            }
            // The whole chain, with nobody handing a capability list over: the process is
            // marked as the application, `app_caps` reads that application's `caps` from the
            // disk, and the open that was refused before the mark succeeds. Then the mark is
            // cleared and it is refused again -- the property that makes the check worth having.
            crate::sched::set_current_app(1);
            let mut handles = [crate::fs::OpenFile::EMPTY; 8];
            match crate::fs::open(&mut handles, b"/disk/system/store/obj-efb4b67d6da198caee12da63663df078", crate::fs::O_RDONLY, 0) {
                Ok(handle) => {
                    console::println("[ofs-kernel] sandbox: an application opens its own object with its own caps");
                    let _ = crate::fs::close(&mut handles, handle);
                }
                Err(error) => {
                    console::print("[ofs-kernel] sandbox: an application was refused its own file with ");
                    console::print_dec((-error) as u64);
                    console::println("");
                }
            }
            crate::sched::set_current_app(0);
            match crate::fs::open(&mut handles, b"/disk/system/store/obj-efb4b67d6da198caee12da63663df078", crate::fs::O_RDONLY, 0) {
                Ok(handle) => {
                    console::println("[ofs-kernel] sandbox: an ordinary program opened an object");
                    let _ = crate::fs::close(&mut handles, handle);
                }
                Err(error) => {
                    console::print("[ofs-kernel] sandbox: the same file is refused once the app mark is cleared, with ");
                    console::print_dec((-error) as u64);
                    console::println("");
                }
            }
            // The `Ok(after)` arm ends here; the probes above are its last statements.
        }
        Err(()) => console::println("[ofs-kernel] pkg: the install did not commit"),
    }
}

/// Writes `/apps/<id>/caps` and `/apps/<id>/root`, making the two directories if needed.
///
/// The app view is `docs/05-PACKAGES.md` §2's `/apps/<id>/root`; a symlink is what that wants
/// and this filesystem has none, so the pointer is a file naming the store directory. The
/// capabilities are `specs/sandbox.md` §3's default set — an application with an empty `caps`
/// block gets its own directories and a window, and nothing else.
fn app_view(device: &mut PartitionDevice<'_>, mut superblock: ofsfs::Superblock)
    -> Option<ofsfs::Superblock> {
    use crate::console;
    let id = "com.example.hello";

    let Ok(mut space) = ofsfs::space::FreeSpace::read(device, &superblock) else {
        return None;
    };

    let apps = match ofsfs::read::Reader::new(device, superblock).resolve("/apps") {
        Ok(inode) => inode.number,
        Err(_) => match ofsfs::commit::create_dir(device, &superblock, &mut space, 1, b"apps") {
            Ok((after, inode)) => {
                superblock = after;
                inode
            }
            Err(()) => {
                console::println("[ofs-kernel] pkg: /apps did not commit");
                return None;
            }
        },
    };

    let app_path = ::alloc::format!("/apps/{}", id);
    let app = match ofsfs::read::Reader::new(device, superblock).resolve(&app_path) {
        Ok(inode) => inode.number,
        Err(_) => match ofsfs::commit::create_dir(device, &superblock, &mut space, apps, id.as_bytes())
        {
            Ok((after, inode)) => {
                superblock = after;
                inode
            }
            Err(()) => {
                console::println("[ofs-kernel] pkg: the app directory did not commit");
                return None;
            }
        },
    };

    let caps = ::alloc::format!(
        "cap.fs.read:/apps/{0}/**\ncap.fs.read:/state/{0}/**\ncap.fs.write:/state/{0}/**\n\
         cap.fs.read:/system/**\ncap.ipc.session\ncap.display.window\n",
        id
    );
    let root = ::alloc::format!("/system/store/obj-efb4b67d6da198caee12da63663df078\n");
    let files: [(&[u8], &[u8]); 2] = [
        (b"caps", caps.as_bytes()),
        (b"root", root.as_bytes()),
    ];
    let committed = match ofsfs::commit::create_in(device, &superblock, &mut space, app, &files) {
        Ok(done) => {
            console::print("[ofs-kernel] pkg: the app view for ");
            console::print(id);
            console::print(" is in inode ");
            console::print_dec(app);
            console::print(", ");
            console::print_dec(caps.len() as u64);
            console::println(" bytes of capabilities");
            // Read the caps back through the read path: a capability list nobody can find is
            // a capability list that will not be enforced.
            let caps_path = ::alloc::format!("/apps/{}/caps", id);
            let mut reader = ofsfs::read::Reader::new(device, done);
            match reader.resolve(&caps_path) {
                Ok(inode) => {
                    console::print("[ofs-kernel] pkg: ");
                    console::print(&caps_path);
                    console::print(" reads ");
                    console::print_dec(inode.size);
                    console::println(" bytes");
                }
                Err(refusal) => refusal.say(&caps_path),
            }
            Some(done)
        }
        Err(()) => {
            console::println("[ofs-kernel] pkg: the app view did not commit");
            None
        }
    };
    let Some(mut superblock) = committed else {
        return None;
    };

    // `/state/<id>` is the application's writable half (`docs/05-PACKAGES.md` §2), and the caps
    // file already promises it: a capability that names a directory nobody made is a promise the
    // filesystem cannot keep.
    let state = match ofsfs::read::Reader::new(device, superblock).resolve("/state") {
        Ok(inode) => inode.number,
        Err(_) => match ofsfs::commit::create_dir(device, &superblock, &mut space, 1, b"state") {
            Ok((after, inode)) => {
                superblock = after;
                inode
            }
            Err(()) => {
                console::println("[ofs-kernel] pkg: /state did not commit");
                return Some(superblock);
            }
        },
    };
    let state_path = ::alloc::format!("/state/{}", id);
    let state_inode = match ofsfs::read::Reader::new(device, superblock).resolve(&state_path) {
        Ok(inode) => inode.number,
        Err(_) => match ofsfs::commit::create_dir(device, &superblock, &mut space, state, id.as_bytes())
        {
            Ok((after, inode)) => {
                superblock = after;
                inode
            }
            Err(()) => {
                console::println("[ofs-kernel] pkg: the state directory did not commit");
                return Some(superblock);
            }
        },
    };
    console::print("[ofs-kernel] pkg: the state directory for ");
    console::print(id);
    console::print(" is inode ");
    console::print_dec(state_inode);
    console::println("");
    Some(superblock)
}

/// The disk filesystem through the namespace a program uses (`specs/ramfs.md` F23).
///
/// This calls the same `fs::open` and `fs::read` the syscalls call, with a handle table of
/// its own, so what it proves is the path a program takes and not a shortcut beside it.
pub fn disk_namespace_test() {
    use crate::console;
    use crate::fs;

    let mut handles = [fs::OpenFile::EMPTY; 8];
    // The caller is an installed application for this test, and it says so by handing over its
    // own capability list: enforcement is the same function either way, and what changes is
    // who knows whose list it is (`specs/sandbox.md` §4).
    let caps = "cap.fs.read:/hello.txt\n";
    // Both answers, because a check that only ever says yes is not a check: the same open
    // without a capability list is refused, and that is the boot's other half of this test.
    match fs::open_as(&mut handles, b"/disk/hello.txt", fs::O_RDONLY, 0, None) {
        Ok(_) => console::println("[ofs-kernel] sandbox: a caller with no capability opened /disk/hello.txt"),
        Err(error) => {
            console::print("[ofs-kernel] sandbox: a caller with no capability is refused with ");
            console::print_dec((-error) as u64);
            console::println("");
        }
    }
    let handle = match fs::open_as(&mut handles, b"/disk/hello.txt", fs::O_RDONLY, 0, Some(caps)) {        Ok(handle) => handle,
        Err(error) => {
            console::print("[ofs-kernel] ofsfs: /disk/hello.txt does not open: ");
            console::print_dec((-error) as u64);
            console::println("");
            return;
        }
    };
    let mut buffer = [0u8; 7];
    let Ok(count) = fs::read(&mut handles, handle, &mut buffer) else {
        console::println("[ofs-kernel] ofsfs: /disk/hello.txt does not read");
        return;
    };
    console::print("[ofs-kernel] ofsfs: /disk/hello.txt opened as handle ");
    console::print_dec(handle);
    console::print(" and read ");
    console::print_dec(count);
    console::print(" bytes: \"");
    for byte in buffer[..count as usize].iter() {
        console::print(core::str::from_utf8(core::slice::from_ref(byte)).unwrap_or("?"));
    }
    console::print("\"");
    // The offset is the handle's, so the second read continues where the first stopped --
    // the same property the VFS probe proves one layer down, here through the namespace.
    let mut second = [0u8; 5];
    match fs::read(&mut handles, handle, &mut second) {
        Ok(5) => {
            console::print(", then \"");
            for byte in second.iter() {
                console::print(core::str::from_utf8(core::slice::from_ref(byte)).unwrap_or("?"));
            }
            console::println("\" from the same handle");
        }
        _ => console::println(", and the second read did not continue"),
    }
    let _ = fs::close(&mut handles, handle);
}

/// The read path, measured on its own: a path, a listing, a hole and a refusal asked
/// for on purpose, each answered through the same partition device the mount used.
///
/// Outside the budget, and for the reason the write test is: ten questions are what a
/// test asks, not what a boot does. A boot reads its root filesystem — the mount and the
/// walk are inside the budget — and the probes are the proof that what was mounted can
/// be read (`specs/ofsfs.md` F17-F23, §7.4).
pub fn read_self_test() {
    use crate::console;

    // SAFETY: `self_test` wrote this on the boot CPU and finished; nothing else writes
    // it. `Superblock` and `Partition` are `Copy`, so this is a read of two facts.
    let mounted = unsafe { MOUNTED };
    let Some((partition, superblock)) = mounted else {
        return;
    };
    // SAFETY: as in `write_self_test`: bring-up is over and the device is used under the
    // kernel lock by one CPU at a time.
    let Some(device) = (unsafe { virtio_blk::device() }) else {
        return;
    };

    let mut held = PartitionDevice::new(device, partition);
    let before = crate::time::boot_micros();
    ofsfs::read::boot_test(&mut held, &superblock);
    let asked = crate::time::boot_micros().saturating_sub(before);
    console::print("[ofs-kernel] ofsfs: the read path asked its questions in ");
    console::print_dec(asked);
    console::println(" us");
}

/// The allocator, measured on its own: the two trees of runs read and checked, then five
/// allocations and one refusal in an order where every line depends on the one before it.
///
/// Outside the budget for the same reason the read path's questions are: a boot mounts a
/// filesystem and reads it, and a boot does not ask an allocator what it would hand out
/// (`specs/ofsfs.md` §8.1).
pub fn alloc_self_test() {
    use crate::console;

    // SAFETY: as in `read_self_test`: the mount was kept by `self_test` on the boot CPU.
    let mounted = unsafe { MOUNTED };
    let Some((partition, superblock)) = mounted else {
        return;
    };
    // SAFETY: as in `read_self_test`: bring-up is over and the device is used under the
    // kernel lock by one CPU at a time.
    let Some(device) = (unsafe { virtio_blk::device() }) else {
        return;
    };

    let mut held = PartitionDevice::new(device, partition);
    let before = crate::time::boot_micros();
    ofsfs::space::boot_test(&mut held, &superblock);
    let asked = crate::time::boot_micros().saturating_sub(before);
    console::print("[ofs-kernel] ofsfs: the allocator asked its questions in ");
    console::print_dec(asked);
    console::println(" us");
}

/// The commit path, measured on its own: one snapshot, committed, and then a second mount
/// that has to find it. It writes, so it runs after the budget with the other probes.
pub fn commit_self_test() {
    use crate::console;

    // SAFETY: as in `read_self_test`: the mount was kept by `self_test` on the boot CPU.
    let mounted = unsafe { MOUNTED };
    let Some((partition, superblock)) = mounted else {
        return;
    };
    // SAFETY: bring-up is over and the device is used under the kernel lock by one CPU.
    let Some(device) = (unsafe { virtio_blk::device() }) else {
        return;
    };

    let mut held = PartitionDevice::new(device, partition);
    let before = crate::time::boot_micros();
    let Ok(mut space) = ofsfs::space::FreeSpace::read(&mut held, &superblock) else {
        return;
    };
    // The order is the point: the snapshot is taken *before* the file, so the rollback at
    // the end has something to undo. A snapshot of the state after the write would make
    // every later assertion true for the wrong reason.
    let Ok(after_snapshot) = ofsfs::commit::snapshot(&mut held, &superblock, &mut space, b"snap1")
    else {
        console::println("[ofs-kernel] ofsfs: the snapshot did not commit");
        return;
    };
    let after_file = match ofsfs::commit::create_file(
        &mut held,
        &after_snapshot,
        &mut space,
        b"written.txt",
        b"Written by the kernel, not by the image.\n",
    ) {
        Ok(after) => {
            console::println("[ofs-kernel] ofsfs: the file committed");
            after
        }
        Err(()) => {
            // A second boot finds the file the first one wrote, and that is not a failure
            // of this boot: the write is refused by name and the boot goes on to ask the
            // next question. Returning here would make the second boot's log end at the
            // first thing it could not do.
            console::println("[ofs-kernel] ofsfs: the file did not commit");
            after_snapshot
        }
    };
    let Ok(after_rollback) = ofsfs::commit::rollback(&mut held, &after_file, &mut space, b"snap1")
    else {
        console::println("[ofs-kernel] ofsfs: the rollback did not commit");
        return;
    };
    // The committed superblock goes back where the mount keeps it. Without this the next
    // self test builds on the generation the boot mounted, writes that number again, and
    // silently replaces everything the three commits above just wrote -- the same bug the
    // commit path had one level down, and it showed up the same way: as a generation number
    // that went backwards in the log.
    // SAFETY: one writer, under the kernel lock, on the boot CPU's thread of control.
    unsafe {
        MOUNTED = Some((partition, after_rollback));
    }
    let asked = crate::time::boot_micros().saturating_sub(before);
    console::print("[ofs-kernel] ofsfs: three commits took ");
    console::print_dec(asked);
    console::println(" us, and the third undid the second");
    console::println("[ofs-kernel] ofsfs: mounting again, to see what the medium says");
    let Ok(again) = ofsfs::mount(&mut held) else {
        console::println("[ofs-kernel] ofsfs: the second mount failed");
        return;
    };

    // Read the file back through the same path the image's files go through. A commit
    // that wrote blocks a reader cannot find would pass every count above and still be
    // useless, so the last line of this test is the file's own bytes.
    // The file interface, last: an open file, and the offset it keeps between calls.
    ofsfs::vfs::boot_test(&mut held, again.superblock());
    let mut reader = ofsfs::read::Reader::new(&mut held, *again.superblock());
    match reader.resolve("/written.txt") {
        Ok(inode) => match reader.read("/written.txt", &inode) {
            Ok(contents) => {
                console::print("[ofs-kernel] ofsfs: /written.txt reads ");
                console::print_dec(contents.bytes.len() as u64);
                console::print(" bytes: \"");
                for byte in contents.bytes.iter() {
                    if byte.is_ascii_graphic() || *byte == b' ' || *byte == b'\n' {
                        console::print(core::str::from_utf8(core::slice::from_ref(byte)).unwrap_or("?"));
                    }
                }
                console::println("\"");
            }
            Err(refusal) => refusal.say("/written.txt"),
        },
        Err(refusal) => refusal.say("/written.txt"),
    }
}

/// The write half: a scratch sector written, flushed and read back.
///
/// Runs after the boot budget, through the `BlockDevice` trait the filesystem will
/// use — calling the driver's own methods would prove the driver and not the layer.
/// The sector is in the gap between the table and the first partition, which nothing
/// else uses, so the image can be regenerated after the run without losing anything.
pub fn write_self_test() {
    use crate::console;

    // The encoder, first: a node the host's writer also builds, so the two
    // implementations of §7 are compared where nothing else can compare them.
    crate::storage::ofsfs::write::boot_test();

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
