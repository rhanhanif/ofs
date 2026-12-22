//! Mounting an OFSFS filesystem: the superblock, its two copies, and which one wins.
//!
//! A mount is the first thing in this kernel that is allowed to *believe* a block, and
//! the conditions are narrow on purpose: five checks in a fixed order, two copies, and
//! a rule about which of them to use (`specs/ofsfs.md` F1–F3, §5.1). Nothing above
//! this file reads a block without one of these having said it may.
//!
//! Requirements: `specs/ofsfs.md` F1, F2, F3, F4, F10, §5.1, §7.2.

pub mod commit;
pub mod read;
pub mod space;
pub mod vfs;
pub mod walk;
pub mod write;

use crate::console;
use crate::storage::blake3;
use crate::storage::gpt::print_guid;
use crate::storage::{BlockDevice, BLOCK_BYTES};

/// The superblock's magic, eight bytes (`specs/ofsfs.md` §5).
pub const MAGIC: [u8; 8] = *b"OFSFS\r\n\x00";

/// Version 1 is the only one this kernel reads (`specs/ofsfs.md` F1).
pub const VERSION: u32 = 1;

/// The only block size version 1 has (`specs/ofsfs.md` F1).
pub const BLOCK_SIZE: u32 = 65536;

/// Bits this kernel implements (`specs/ofsfs.md` F3). Version 1 implements none of
/// them: compression, dedup and writable snapshots are format features whose numbers
/// are reserved, and a kernel that does not compress must refuse a filesystem that
/// says it does rather than read its trees as if it did.
pub const KNOWN_FEATURES: u64 = 0;

/// Which of the two copies a block is.
#[derive(Copy, Clone, PartialEq, Eq)]
pub enum Copy {
    Primary,
    Secondary,
}

impl Copy {
    /// The sector the copy starts at, in the partition's numbering (`specs/ofsfs.md`
    /// §4: block 0 and block 1).
    fn sector(self) -> u64 {
        match self {
            Copy::Primary => 0,
            Copy::Secondary => BLOCK_BYTES as u64 / 512,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Copy::Primary => "primary",
            Copy::Secondary => "secondary",
        }
    }
}

/// Why a copy could not be used. Each variant carries the numbers its line needs, so
/// the reason and the evidence are decided where the check fails and not rebuilt later
/// from a block that has already been declared untrustworthy.
enum Refusal {
    Unreadable,
    Checksum { stored: [u8; 16], computed: [u8; 16] },
    Magic { stored: [u8; 8] },
    Version { found: u32 },
    BlockSize { found: u32 },
    BlockCount { claims: u64, holds: u64 },
    Features { bit: u32 },
}

impl Refusal {
    fn say(&self, copy: Copy) {
        console::print("[ofs-kernel] ofsfs: ");
        console::print(copy.name());
        console::print(" superblock");
        match self {
            Refusal::Unreadable => {
                console::println(": the block could not be read");
            }
            Refusal::Checksum { stored, computed } => {
                console::print(": its checksum does not match, so it carries no field");
                console::print(" worth reading: ");
                for byte in stored.iter() {
                    console::print_hex_byte(*byte);
                }
                console::print(" stored, ");
                for byte in computed.iter() {
                    console::print_hex_byte(*byte);
                }
                console::println(" computed");
            }
            Refusal::Magic { stored } => {
                console::print(": its magic is ");
                for byte in stored.iter() {
                    console::print_hex_byte(*byte);
                }
                console::println(", not a superblock");
            }
            Refusal::Version { found } => {
                console::print(": version ");
                console::print_dec(*found as u64);
                console::println(", and this kernel reads version 1");
            }
            Refusal::BlockSize { found } => {
                console::print(": blocks of ");
                console::print_dec(*found as u64);
                console::println(" bytes, and this kernel reads 65536");
            }
            Refusal::BlockCount { claims, holds } => {
                console::print(": it claims ");
                console::print_dec(*claims);
                console::print(" blocks, and the device holds ");
                console::print_dec(*holds);
                console::println("");
            }
            Refusal::Features { bit } => {
                console::print(": it uses feature bit ");
                console::print_dec(*bit as u64);
                console::println(", which this kernel does not implement");
            }
        }
    }
}

/// The superblock's fields, as far as version 1 has them (`specs/ofsfs.md` §5).
///
/// The tree roots are read and kept, but no tree walk exists yet, so nothing acts on
/// them: a mount that named a root it never descended would be a mount that claimed
/// more than it had checked.
///
/// A plain value, and `Copy`, because a verified superblock is a fact that a reader
/// holds rather than a handle it owns: nothing can invalidate one after `read_copy`
/// has returned it, and a mount hands its chosen copy on without a second
/// construction of every field, twice.
#[derive(Copy, Clone)]
pub struct Superblock {
    pub copy: Copy,
    pub generation: u64,
    pub block_count: u64,
    pub root: u64,
    pub subvolume_tree: u64,
    pub free_tree: u64,
    pub pending_free_tree: u64,
    pub oldest_live: u64,
    pub uuid: [u8; 16],
}

/// Encodes a superblock into `block`, sealed with its own checksum (`specs/ofsfs.md` §5).
///
/// The rest of the block is zero, which is what F1's "the rest of the block MUST be zero"
/// asks of a writer and what a mount therefore finds. Every field is written from the
/// struct and not from the block that was read, so a copy this kernel writes carries only
/// values it decided.
pub fn encode(superblock: &Superblock, block: &mut [u8]) -> Result<(), ()> {
    if block.len() != BLOCK_BYTES {
        return Err(());
    }
    block.fill(0);
    block[16..24].copy_from_slice(&MAGIC);
    block[24..28].copy_from_slice(&VERSION.to_le_bytes());
    block[28..32].copy_from_slice(&BLOCK_SIZE.to_le_bytes());
    block[32..40].copy_from_slice(&superblock.block_count.to_le_bytes());
    block[40..48].copy_from_slice(&superblock.generation.to_le_bytes());
    block[48..56].copy_from_slice(&superblock.root.to_le_bytes());
    block[56..64].copy_from_slice(&superblock.subvolume_tree.to_le_bytes());
    block[64..72].copy_from_slice(&superblock.free_tree.to_le_bytes());
    block[72..80].copy_from_slice(&superblock.pending_free_tree.to_le_bytes());
    block[80..96].copy_from_slice(&superblock.uuid);
    block[96..104].copy_from_slice(&KNOWN_FEATURES.to_le_bytes());
    block[104..112].copy_from_slice(&superblock.oldest_live.to_le_bytes());
    let checksum = blake3::truncated(block);
    block[..16].copy_from_slice(&checksum);
    Ok(())
}

fn le32(bytes: &[u8], at: usize) -> u32 {    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn le64(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes([
        bytes[at],
        bytes[at + 1],
        bytes[at + 2],
        bytes[at + 3],
        bytes[at + 4],
        bytes[at + 5],
        bytes[at + 6],
        bytes[at + 7],
    ])
}

/// Reads one copy and runs F1's checks in F1's order.
///
/// The order is not a detail. A magic check before the checksum is a check on bytes no
/// one has vouched for; a `block_count` comparison before the version is a comparison
/// against a field whose meaning the version decides. Each check runs only if the one
/// before it passed, so a copy reports one reason — the first that applies — and not a
/// list of symptoms of the same damage.
fn read_copy(device: &mut dyn BlockDevice, copy: Copy) -> Result<Superblock, Refusal> {
    let mut block = alloc::vec![0u8; BLOCK_BYTES];
    let count = (BLOCK_BYTES / device.lba_size() as usize) as u16;
    if device.read(copy.sector(), count, &mut block).is_err() {
        return Err(Refusal::Unreadable);
    }

    // F1: the checksum, over the block with its own field zeroed (`specs/ofsfs.md`
    // §6.1). Nothing below this point may run on a block that failed here.
    let mut stored = [0u8; 16];
    stored.copy_from_slice(&block[..16]);
    let mut zeroed = block.clone();
    zeroed[..16].fill(0);
    let computed = blake3::truncated(&zeroed);
    if stored != computed {
        return Err(Refusal::Checksum { stored, computed });
    }

    // F1: the magic. Now the bytes mean something, because they are the bytes that
    // were hashed.
    let mut magic = [0u8; 8];
    magic.copy_from_slice(&block[16..24]);
    if magic != MAGIC {
        return Err(Refusal::Magic { stored: magic });
    }

    // F1: the version, before any field whose meaning a later version could change.
    let version = le32(&block, 24);
    if version != VERSION {
        return Err(Refusal::Version { found: version });
    }

    // F1: the block size, which this kernel also has to have compiled in.
    let block_size = le32(&block, 28);
    if block_size != BLOCK_SIZE {
        return Err(Refusal::BlockSize { found: block_size });
    }

    // F1: the filesystem must be exactly the device it was found on. Fewer blocks than
    // the device holds is a truncated filesystem, and a mount that believed its count
    // would address blocks that are not there — while a larger claim is a filesystem
    // whose tail is on some other medium.
    let block_count = le64(&block, 32);
    let holds = device.capacity() * device.lba_size() as u64 / BLOCK_BYTES as u64;
    if block_count != holds {
        return Err(Refusal::BlockCount {
            claims: block_count,
            holds,
        });
    }

    // F3: a feature this kernel does not implement means the trees below are ones it
    // would misread, and their checksums would verify all the way down. The lowest bit
    // that is unknown is the one named.
    //
    // The value itself is not carried out of here: a mount that returns has a feature
    // word of zero by construction (`KNOWN_FEATURES` is zero and every other bit is
    // refused), so a field holding it would be a field that is always zero — a number
    // nothing could differ from, and therefore nothing a test could check. It is in
    // the block, and the block is what a reader that needs it can parse.
    let features = le64(&block, 96);
    let unknown = features & !KNOWN_FEATURES;
    if unknown != 0 {
        return Err(Refusal::Features {
            bit: unknown.trailing_zeros(),
        });
    }

    let mut uuid = [0u8; 16];
    uuid.copy_from_slice(&block[80..96]);
    Ok(Superblock {
        copy,
        generation: le64(&block, 40),
        block_count,
        root: le64(&block, 48),
        subvolume_tree: le64(&block, 56),
        free_tree: le64(&block, 64),
        pending_free_tree: le64(&block, 72),
        oldest_live: le64(&block, 104),
        uuid,
    })
}

/// A mounted filesystem: the superblock that was believed, and how many blocks it
/// covers. The device is not held, because no read path exists above a mount yet; the
/// first caller that needs one will find that it has to be passed in, and
/// `specs/ofsfs.md` §5.1 says what a mount may be asked for.
pub struct Mounted {
    superblock: Superblock,
}

impl Mounted {
    pub fn superblock(&self) -> &Superblock {
        &self.superblock
    }

    pub fn block_count(&self) -> u64 {
        self.superblock.block_count
    }
}

/// Mounts the filesystem on `device`, or says why it will not.
///
/// Both copies are read, always (F2): a mount that stopped at the first good copy would
/// be using a generation it had no way to know was the newest. Reads only — no write,
/// no stamp, no update (F4).
pub fn mount(device: &mut dyn BlockDevice) -> Result<Mounted, ()> {
    let primary = read_copy(device, Copy::Primary);
    let secondary = read_copy(device, Copy::Secondary);

    for (copy, result) in [(Copy::Primary, &primary), (Copy::Secondary, &secondary)] {
        match result {
            Ok(superblock) => {
                console::print("[ofs-kernel] ofsfs: ");
                console::print(copy.name());
                console::print(" superblock verifies, generation ");
                console::print_dec(superblock.generation);
                console::println("");
            }
            Err(refusal) => refusal.say(copy),
        }
    }

    // F2: the higher generation that verifies. Equal generations are not a tie to
    // break — both copies were written by the same commit, so either names the same
    // filesystem, and the primary is the conventional one to say.
    let (used, other, used_is_primary) = match (&primary, &secondary) {
        (Ok(a), Ok(b)) if b.generation > a.generation => (&secondary, &primary, false),
        (Ok(_), Ok(_)) => (&primary, &secondary, true),
        (Ok(_), Err(_)) => (&primary, &secondary, true),
        (Err(_), Ok(_)) => (&secondary, &primary, false),
        (Err(_), Err(_)) => {
            console::println(
                "[ofs-kernel] ofsfs: neither copy verifies, so there is nothing to mount",
            );
            return Err(());
        }
    };

    // `used` is the arm that verified, by construction of the match above.
    let superblock = match used {
        Ok(superblock) => superblock,
        Err(_) => return Err(()),
    };

    console::print("[ofs-kernel] ofsfs: using the ");
    console::print(superblock.copy.name());
    console::print(", generation ");
    console::print_dec(superblock.generation);
    console::print(" (the ");
    console::print(if used_is_primary { "secondary" } else { "primary" });
    match other {
        Ok(other) => {
            console::print(" says ");
            console::print_dec(other.generation);
        }
        Err(_) => console::print(" does not verify"),
    }
    console::println(")");

    // F10: all four trees, descended from the four roots the superblock names, with
    // every node verified before its bytes are used. This is what makes the word
    // "mounted" below a statement about the metadata and not about one readable block.
    let mut totals = walk::Counts::default();
    for (label, root, allowed) in [
        ("root", superblock.root, walk::ROOT_TYPES),
        ("subvolumes", superblock.subvolume_tree, walk::SUBVOLUME_TYPES),
        ("free space", superblock.free_tree, walk::FREE_TYPES),
        ("pending free", superblock.pending_free_tree, walk::FREE_TYPES),
    ] {
        match walk::tree(
            device,
            label,
            root,
            superblock.generation,
            superblock.block_count,
            allowed,
        ) {
            Ok(counts) => totals.merge(counts),
            Err(()) => {
                console::println(
                    "[ofs-kernel] ofsfs: the trees did not walk, so there is nothing to mount",
                );
                return Err(());
            }
        }
    }
    walk::summary(totals);

    console::print("[ofs-kernel] ofsfs: mounted read-only, 64 KiB blocks, ");
    console::print_dec(superblock.block_count);
    console::print(" blocks, uuid ");
    print_guid(&superblock.uuid);
    console::println("");

    Ok(Mounted {
        superblock: *superblock,
    })
}
