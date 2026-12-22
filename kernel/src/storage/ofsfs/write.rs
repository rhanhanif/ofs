//! Writing a node: the bytes a tree is made of, sealed before they reach the medium.
//!
//! A node is a header, items in key order, and a checksum over all of it
//! (`specs/ofsfs.md` §7, F5). This builds one in a 64 KiB buffer, refuses to write past
//! the end, and seals it with the hash the walk checks when it reads it back.
//!
//! The encoder is checked against the host's writer and not against itself: the vector
//! `boot_test` builds has one checksum, and `scripts/mkdisk.py` computes the same number
//! from its own code — the only independent evidence available while the kernel is also
//! the only thing that can read what it writes.

use crate::console;
use crate::storage::blake3;
use crate::storage::ofsfs::walk;
use crate::storage::BLOCK_BYTES;

const HEADER: usize = 32;
/// A leaf item's fixed part: the key, `value_len`, and the pad (`specs/ofsfs.md` §7).
const LEAF_FIXED: usize = 32;

/// One item of a leaf: a key and the value it names.
pub struct Item<'a> {
    pub key: [u8; walk::KEY],
    pub value: &'a [u8],
}

impl<'a> Item<'a> {
    pub fn leaf(key: [u8; walk::KEY], value: &'a [u8]) -> Item<'a> {
        Item { key, value }
    }
}

/// One item of an internal node: the first key of the subtree it leads to, and the block.
pub struct Child {
    pub key: [u8; walk::KEY],
    pub block: u64,
}

/// Why a node could not be built. A refusal, never a panic: the caller is a commit that
/// can still stop before it has written anything.
pub enum Full {
    /// The items do not fit in one block. A node is 64 KiB and splitting is the commit
    /// that needs it; until then an insert that does not fit is refused by name.
    Items { count: usize },
    /// Keys must be strictly increasing, because the walk refuses a node whose keys are
    /// not: the writer must not build one.
    Order { index: usize },
    /// A key's pad must be zero (`specs/ofsfs.md` §7).
    Pad { index: usize },
}

impl Full {
    pub fn say(&self) {
        console::print("[ofs-kernel] ofsfs: write: ");
        match self {
            Full::Items { count } => {
                console::print_dec(*count as u64);
                console::println(" items do not fit in one block");
            }
            Full::Order { index } => {
                console::print("item ");
                console::print_dec(*index as u64);
                console::println(" is not after the item before it");
            }
            Full::Pad { index } => {
                console::print("item ");
                console::print_dec(*index as u64);
                console::println(" has a key with a non-zero pad");
            }
        }
    }
}

fn le32(buffer: &mut [u8], at: usize, value: u32) {
    buffer[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn le64(buffer: &mut [u8], at: usize, value: u64) {
    buffer[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

/// Fills the header and seals the block: `kind` 1 is internal and 2 is leaf, `level` is
/// the node's level, and the checksum covers the whole 64 KiB with its own field zeroed
/// (F5). Everything past the last item stays zero, which is what a mount expects to find.
fn seal(buffer: &mut [u8], kind: u8, level: u8, count: usize, generation: u64) {
    buffer[16] = kind;
    buffer[17] = level;
    buffer[18..20].copy_from_slice(&(count as u16).to_le_bytes());
    buffer[20..24].fill(0);
    le64(buffer, 24, generation);
    buffer[..16].fill(0);
    let checksum = blake3::truncated(buffer);
    buffer[..16].copy_from_slice(&checksum);
}

/// Builds one leaf node in `buffer` and returns its length in bytes.
pub fn leaf(generation: u64, items: &[Item<'_>], buffer: &mut [u8]) -> Result<usize, Full> {
    buffer.fill(0);
    let mut at = HEADER;
    let mut previous: Option<[u8; walk::KEY]> = None;
    for (index, item) in items.iter().enumerate() {
        if walk::le32(&item.key, 12) != 0 {
            return Err(Full::Pad { index });
        }
        if let Some(before) = previous {
            if item.key <= before {
                return Err(Full::Order { index });
            }
        }
        previous = Some(item.key);
        let end = at + LEAF_FIXED + item.value.len();
        if end > BLOCK_BYTES {
            return Err(Full::Items { count: index });
        }
        buffer[at..at + walk::KEY].copy_from_slice(&item.key);
        le32(buffer, at + 24, item.value.len() as u32);
        le32(buffer, at + 28, 0);
        buffer[at + LEAF_FIXED..end].copy_from_slice(item.value);
        at = end;
    }
    seal(buffer, 2, 0, items.len(), generation);
    Ok(at)
}

/// Builds one internal node: each child's first key and its block, at `level` >= 1.
pub fn internal(
    generation: u64,
    level: u8,
    children: &[Child],
    buffer: &mut [u8],
) -> Result<usize, Full> {
    buffer.fill(0);
    let mut at = HEADER;
    let mut previous: Option<[u8; walk::KEY]> = None;
    for (index, child) in children.iter().enumerate() {
        if walk::le32(&child.key, 12) != 0 {
            return Err(Full::Pad { index });
        }
        if let Some(before) = previous {
            if child.key <= before {
                return Err(Full::Order { index });
            }
        }
        previous = Some(child.key);
        if at + 32 > BLOCK_BYTES {
            return Err(Full::Items { count: index });
        }
        buffer[at..at + walk::KEY].copy_from_slice(&child.key);
        le64(buffer, at + 24, child.block);
        at += 32;
    }
    seal(buffer, 1, level, children.len(), generation);
    Ok(at)
}

/// The published vector, and the point of it: a leaf with these two extents has exactly
/// one checksum, `scripts/mkdisk.py` computes it from its own code, and a boot that
/// prints a different one is a boot whose writer and reader disagree about §7 — which
/// no test of either side alone can see.
pub fn boot_test() {
    let mut buffer = ::alloc::vec![0u8; BLOCK_BYTES];
    let mut first = [0u8; 16];
    first[0..8].copy_from_slice(&10u64.to_le_bytes());
    first[8..12].copy_from_slice(&1u32.to_le_bytes());
    first[12..16].fill(0);
    let mut second = [0u8; 16];
    second[8..12].copy_from_slice(&1u32.to_le_bytes());
    second[12..16].copy_from_slice(&4u32.to_le_bytes());
    let items = [
        Item::leaf(walk::key(1, 2, 0), &first),
        Item::leaf(walk::key(1, 2, 1), &second),
    ];
    match leaf(7, &items, &mut buffer) {
        Ok(length) => {
            console::print("[ofs-kernel] ofsfs: write leaf of 2 items is ");
            console::print_dec(length as u64);
            console::print(" bytes, checksum ");
            for byte in buffer[..8].iter() {
                console::print_hex_byte(*byte);
            }
            console::println("");
        }
        Err(full) => full.say(),
    }
}
