//! Walking a filesystem's trees: every node, every checksum, every count.
//!
//! A mount has verified one block and is about to claim it is a filesystem. The walk
//! is what makes that claim mean something: four trees descended from four roots, each
//! node checked before its bytes are used, and a count of what was found
//! (`specs/ofsfs.md` F10, F10a-F10c, §7.2).
//!
//! The walk is iterative and not recursive on purpose. A node is 64 KiB and the
//! kernel's stack is 16 KiB, so a recursive walk would need a block of stack per level
//! -- and the level is exactly the number a damaged disk controls.
//!
//! The checks live in two places and nowhere else: [`load`] checks a node's header, and
//! [`Items`] checks its items. The walk uses both, and so does every read in
//! [`super::read`], because a lookup that verified less than a walk would be a second,
//! weaker definition of what this filesystem believes (`specs/ofsfs.md` F17).

use alloc::vec::Vec;

use crate::console;
use crate::storage::blake3;
use crate::storage::{BlockDevice, BLOCK_BYTES};

/// Bytes before the first item of a node (`specs/ofsfs.md` §7).
const HEADER: usize = 32;

/// Bytes in a key, and in a leaf item's `value_len` and pad.
pub(crate) const KEY: usize = 24;
const LEAF_FIXED: usize = 32;
const INTERNAL_ITEM: usize = 32;

/// The types a key can name, in the order the counts are printed (`specs/ofsfs.md` §7).
const NAMES: [&str; 6] = ["inode", "dirent", "extent", "xattr", "free run", "subvolume"];

pub(crate) const TYPE_INODE: u32 = 0;
pub(crate) const TYPE_DIRENT: u32 = 1;
pub(crate) const TYPE_EXTENT: u32 = 2;
const TYPE_XATTR: u32 = 3;
const TYPE_FREE_RUN: u32 = 4;
const TYPE_SUBVOLUME: u32 = 5;

/// Which types this kernel reads out of a tree (`specs/ofsfs.md` §7's second table).
///
/// The root tree may hold type 3 in the format, and this kernel refuses it by name
/// before the mask is consulted (F10b), so the bit is absent here: a mask that listed a
/// type the code refuses three lines earlier would describe a version of this kernel
/// that does not exist.
pub const ROOT_TYPES: u16 = (1 << TYPE_INODE) | (1 << TYPE_DIRENT) | (1 << TYPE_EXTENT);
pub const SUBVOLUME_TYPES: u16 = 1 << TYPE_SUBVOLUME;
pub const FREE_TYPES: u16 = 1 << TYPE_FREE_RUN;

/// What a tree turned out to hold.
#[derive(Default, Clone, Copy)]
pub struct Counts {
    pub nodes: u64,
    pub items: u64,
    types: [u64; 6],
}

impl Counts {
    pub fn merge(&mut self, other: Counts) {
        self.nodes += other.nodes;
        self.items += other.items;
        for (mine, theirs) in self.types.iter_mut().zip(other.types.iter()) {
            *mine += *theirs;
        }
    }
}

/// One node still to visit, and the key range it is allowed to hold.
///
/// `lo` is inclusive and `hi` exclusive: a child inherits `[its key, the next key)`,
/// and the root inherits everything.
struct Frame {
    block: u64,
    lo: [u8; KEY],
    hi: [u8; KEY],
    /// The level the parent says this node is at, or `None` for the root, which is the
    /// one node whose level nothing above it can predict.
    level: Option<u8>,
}

/// Why a node was refused. Each variant carries the numbers its line needs, so the
/// message is decided where the check failed and not rebuilt from a block that has
/// already been declared untrustworthy.
pub(crate) enum Fault {
    Unreadable,
    Beyond { block_count: u64 },
    Checksum { stored: [u8; 16], computed: [u8; 16] },
    Kind { found: u8 },
    KindLevel { kind: u8, level: u8 },
    Level { found: u8, expected: u8 },
    Fit { item: u16 },
    Order { item: u16 },
    Pad { item: u16 },
    Range,
    Generation { found: u64, ceiling: u64 },
    Visited,
    TypeXattr,
    TypeNotHeld { found: u32 },
    TypeUnknown { found: u32 },
    /// `least` is the fixed size when `exact`, and the floor when not: the sentence the
    /// line uses is built from that difference and not from a second enum.
    Value { kind: u32, found: u32, least: u32, exact: bool },
    EmptyInternal,
}

/// Prints a fault found while walking a tree: `ofsfs: tree root: block 5: ...`.
pub(crate) fn say_tree(tree: &str, block: u64, fault: Fault) {
    console::print("[ofs-kernel] ofsfs: tree ");
    console::print(tree);
    say_block(block, fault, tree);
}

/// Prints a fault found while answering a question: `ofsfs: /sparse.bin: block 15:
/// ...`. The path is the label because the line's job is to say what was being read
/// when the block failed, and "tree root" would not say which file needed it.
pub(crate) fn say_path(path: &str, tree: &str, block: u64, fault: Fault) {
    console::print("[ofs-kernel] ofsfs: ");
    console::print(path);
    say_block(block, fault, tree);
}

/// The block and the sentence, shared by both labels. `tree` names the tree an item
/// was found in, for the one fault whose sentence says it.
fn say_block(block: u64, fault: Fault, tree: &str) {
    console::print(": block ");
    console::print_dec(block);
    console::print(": ");
    match fault {
        Fault::Unreadable => console::print("the block could not be read"),
        Fault::Beyond { block_count } => {
            console::print("beyond the last block, and the filesystem holds ");
            console::print_dec(block_count);
            console::print(" blocks");
        }
        Fault::Checksum { stored, computed } => {
            console::print("its checksum does not match, so it carries no field worth");
            console::print(" reading: ");
            for byte in stored.iter() {
                console::print_hex_byte(*byte);
            }
            console::print(" stored, ");
            for byte in computed.iter() {
                console::print_hex_byte(*byte);
            }
            console::print(" computed");
        }
        Fault::Kind { found } => {
            console::print("kind ");
            console::print_dec(found as u64);
            console::print(", and a node is 1 (internal) or 2 (leaf)");
        }
        Fault::KindLevel { kind, level } => {
            console::print("kind ");
            console::print_dec(kind as u64);
            console::print(" at level ");
            console::print_dec(level as u64);
            console::print(if kind == 2 {
                ", and a leaf is at level 0"
            } else {
                ", and an internal node is at level 1 or more"
            });
        }
        Fault::Level { found, expected } => {
            console::print("level ");
            console::print_dec(found as u64);
            console::print(", and it was reached at level ");
            console::print_dec(expected as u64);
        }
        Fault::Fit { item } => {
            console::print("item ");
            console::print_dec(item as u64);
            console::print(" does not fit in the block");
        }
        Fault::Order { item } => {
            console::print("keys are not in order at item ");
            console::print_dec(item as u64);
        }
        Fault::Pad { item } => {
            console::print("item ");
            console::print_dec(item as u64);
            console::print(" has a key with a non-zero pad");
        }
        Fault::Range => console::print("a key outside the range its parent gave it"),
        Fault::Generation { found, ceiling } => {
            console::print("generation ");
            console::print_dec(found);
            console::print(", and the superblock that names it is ");
            console::print_dec(ceiling);
        }
        Fault::Visited => {
            console::print("already reached in this tree, so it is not a tree");
        }
        Fault::TypeXattr => {
            console::print("type 3, an attribute, which this kernel does not implement");
        }
        Fault::TypeNotHeld { found } => {
            console::print(article(found));
            console::print(" in the ");
            console::print(tree);
            console::print(" tree, which does not hold one");
        }
        Fault::TypeUnknown { found } => {
            console::print("type ");
            console::print_dec(found as u64);
            console::print(", which no version of this format defines");
        }
        Fault::Value { kind, found, least, exact } => {
            console::print(article(kind));
            console::print(" is ");
            console::print_dec(found as u64);
            console::print(" bytes, and the format says ");
            if !exact {
                console::print("at least ");
            }
            console::print_dec(least as u64);
        }
        Fault::EmptyInternal => console::print("an internal node with no items"),
    }
    console::println("");
}

/// The type's name with the article the sentence needs. A table and not a rule: the
/// rule for "a" and "an" is English's, and a line that says "a inode" is a line a
/// reader has to decode.
fn article(kind: u32) -> &'static str {
    match kind {
        TYPE_INODE => "an inode",
        TYPE_DIRENT => "a dirent",
        TYPE_EXTENT => "an extent",
        TYPE_FREE_RUN => "a free run",
        TYPE_SUBVOLUME => "a subvolume",
        _ => "a key",
    }
}

/// A 24-byte key: `object`, `type`, zero pad, `offset`, little-endian, which is the order
/// the bytes are compared in (`specs/ofsfs.md` §7).
pub(crate) fn key(object: u64, kind: u32, offset: u64) -> [u8; KEY] {
    let mut out = [0u8; KEY];
    out[0..8].copy_from_slice(&object.to_le_bytes());
    out[8..12].copy_from_slice(&kind.to_le_bytes());
    out[12..16].fill(0);
    out[16..24].copy_from_slice(&offset.to_le_bytes());
    out
}

pub(crate) fn le32(bytes: &[u8], at: usize) -> u32 {    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

pub(crate) fn le64(bytes: &[u8], at: usize) -> u64 {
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

/// The fixed part of a value, and whether a longer one is allowed (`F10b`).
fn value_shape(kind: u32) -> Option<(u32, bool)> {
    match kind {
        TYPE_INODE => Some((64, false)),
        TYPE_DIRENT => Some((16, true)),
        TYPE_EXTENT => Some((16, false)),
        // Type 3 is refused by the walk's type check and not by this table, because
        // "this kernel does not implement attributes" and "this value has no shape" are
        // two different sentences. A shape here is what makes the difference testable:
        // with the check removed, an attribute-bearing tree would mount.
        TYPE_XATTR => Some((8, true)),
        TYPE_FREE_RUN => Some((4, false)),
        TYPE_SUBVOLUME => Some((36, true)),
        _ => None,
    }
}

/// A node's header, after every check that does not depend on where the caller is
/// going.
pub(crate) struct Node {
    pub kind: u8,
    pub level: u8,
    pub count: u16,
}

impl Node {
    pub fn is_leaf(&self) -> bool {
        self.kind == 2
    }
}

/// Reads one node and checks its header: the checksum first, then the kind, then the
/// kind against the level, then the level against the one the caller expected, then the
/// generation. The order is F5's and F10a's, and it is the order the log depends on: a
/// damaged magic byte must be reported as a damaged block and not as a foreign node.
pub(crate) fn load(
    device: &mut dyn BlockDevice,
    block: u64,
    block_count: u64,
    generation: u64,
    expected_level: Option<u8>,
    buffer: &mut [u8],
) -> Result<Node, Fault> {
    if block >= block_count {
        return Err(Fault::Beyond { block_count });
    }
    let lba = device.lba_size() as u64;
    let sectors = (BLOCK_BYTES as u64 / lba) as u16;
    if device.read(block * (BLOCK_BYTES as u64 / lba), sectors, buffer).is_err() {
        return Err(Fault::Unreadable);
    }

    // F5: the checksum, before any other byte of the node is used.
    let mut stored = [0u8; 16];
    stored.copy_from_slice(&buffer[..16]);
    buffer[..16].fill(0);
    let computed = blake3::truncated(buffer);
    if stored != computed {
        return Err(Fault::Checksum { stored, computed });
    }

    let kind = buffer[16];
    let level = buffer[17];
    let count = u16::from_le_bytes([buffer[18], buffer[19]]);
    let node_generation = le64(buffer, 24);

    // The kind and the level have to agree with each other before either is used to
    // decide what the rest of the block means.
    if kind != 1 && kind != 2 {
        return Err(Fault::Kind { found: kind });
    }
    let is_leaf = kind == 2;
    if (is_leaf && level != 0) || (!is_leaf && level == 0) {
        return Err(Fault::KindLevel { kind, level });
    }
    // ... and with the level it was reached at, which is what says the pointer that led
    // here was the right one.
    if let Some(expected) = expected_level {
        if level != expected {
            return Err(Fault::Level {
                found: level,
                expected,
            });
        }
    }

    // A node cannot be written by a transaction that has not committed: the superblock
    // naming the root is the newest generation on the medium.
    if node_generation > generation {
        return Err(Fault::Generation {
            found: node_generation,
            ceiling: generation,
        });
    }

    Ok(Node { kind, level, count })
}

/// The items of a node whose bytes [`load`] has just checked. The whole block is
/// handed over and [`HEADER`] is skipped inside, so that there is one place that knows
/// where a node's items begin: a caller that also skipped it read every item one slot
/// late, which is a bug that hides behind a count that still adds up.
pub(crate) fn items<'a>(
    buffer: &'a [u8],
    node: &Node,
    lo: [u8; KEY],
    hi: [u8; KEY],
    allowed: u16,
) -> Items<'a> {
    Items::new(buffer, node, lo, hi, allowed)
}

/// What an item holds: a value in a leaf, a child pointer in an internal node.
pub(crate) enum Payload<'a> {
    Leaf(&'a [u8]),
    Child(u64),
}

/// The items of one node, checked as they are handed out: the bound, the key's pad, the
/// key's order, the key's range, and -- for a leaf -- the type and the value's length.
///
/// A caller that reads only some of a node's items still checks the ones it passes,
/// because the checks are in the iterator and not in the caller: a lookup that skipped
/// them would be a weaker reader than the walk, which is the bug this whole module is
/// shaped to prevent.
pub(crate) struct Items<'a> {
    body: &'a [u8],
    at: usize,
    index: u16,
    count: u16,
    is_leaf: bool,
    previous: Option<[u8; KEY]>,
    lo: [u8; KEY],
    hi: [u8; KEY],
    allowed: u16,
}

impl<'a> Items<'a> {
    pub fn new(
        body: &'a [u8],
        node: &Node,
        lo: [u8; KEY],
        hi: [u8; KEY],
        allowed: u16,
    ) -> Items<'a> {
        Items {
            body,
            at: HEADER,
            index: 0,
            count: node.count,
            is_leaf: node.is_leaf(),
            previous: None,
            lo,
            hi,
            allowed,
        }
    }
}

impl<'a> Iterator for Items<'a> {
    type Item = Result<(u16, [u8; KEY], Payload<'a>), Fault>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.index >= self.count {
            return None;
        }
        let item = self.index;
        self.index += 1;
        let fixed = if self.is_leaf { LEAF_FIXED } else { INTERNAL_ITEM };
        if self.at + fixed > BLOCK_BYTES {
            return Some(Err(Fault::Fit { item }));
        }
        let mut item_key = [0u8; KEY];
        item_key.copy_from_slice(&self.body[self.at..self.at + KEY]);
        if le32(&item_key, 12) != 0 {
            return Some(Err(Fault::Pad { item }));
        }
        if let Some(before) = self.previous {
            if item_key <= before {
                return Some(Err(Fault::Order { item }));
            }
        }
        if item_key[..] < self.lo[..] || item_key[..] >= self.hi[..] {
            return Some(Err(Fault::Range));
        }
        self.previous = Some(item_key);

        if !self.is_leaf {
            let child = le64(self.body, self.at + 24);
            self.at += INTERNAL_ITEM;
            return Some(Ok((item, item_key, Payload::Child(child))));
        }

        let length = le32(self.body, self.at + 24);
        if self.at + LEAF_FIXED + length as usize > BLOCK_BYTES {
            return Some(Err(Fault::Fit { item }));
        }
        let kind_of_item = le32(&item_key, 8);
        // Type 3 first, because it is a type this format defines and this kernel does
        // not implement: a walk that walked past it would claim to have counted every
        // item while stepping over one (`F10b`).
        if kind_of_item == TYPE_XATTR {
            return Some(Err(Fault::TypeXattr));
        }
        let Some((least, longer_ok)) = value_shape(kind_of_item) else {
            return Some(Err(Fault::TypeUnknown {
                found: kind_of_item,
            }));
        };
        if self.allowed & (1 << kind_of_item) == 0 {
            return Some(Err(Fault::TypeNotHeld {
                found: kind_of_item,
            }));
        }
        if length < least || (!longer_ok && length != least) {
            return Some(Err(Fault::Value {
                kind: kind_of_item,
                found: length,
                least,
                exact: !longer_ok,
            }));
        }
        let value = &self.body[self.at + LEAF_FIXED..self.at + LEAF_FIXED + length as usize];
        self.at += LEAF_FIXED + length as usize;
        Some(Ok((item, item_key, Payload::Leaf(value))))
    }
}

fn plural(count: u64, one: &'static str, many: &'static str) {
    console::print_dec(count);
    console::print(if count == 1 { one } else { many });
}

/// Walks one tree and says what it holds, or why it will not (`specs/ofsfs.md` §7.2).
///
/// `allowed` is the type mask of the tree: a leaf item whose type the tree does not
/// hold is refused, because a filesystem whose free-space tree contains an inode is a
/// filesystem this kernel would read wrongly while every checksum verified.
pub fn tree(
    device: &mut dyn BlockDevice,
    label: &str,
    root: u64,
    generation: u64,
    block_count: u64,
    allowed: u16,
) -> Result<Counts, ()> {
    if root == 0 {
        console::print("[ofs-kernel] ofsfs: tree ");
        console::print(label);
        console::println(": empty");
        return Ok(Counts::default());
    }

    let mut buffer = alloc::vec![0u8; BLOCK_BYTES];

    // One bit per block, and a block reached twice in one tree is refused: a child that
    // points back at an ancestor is a cycle, and a walk without this does not terminate
    // (`F10a`). The bitmap is per tree, because two trees sharing a block is what a
    // snapshot is.
    let mut visited = alloc::vec![0u8; (block_count as usize + 7) / 8];
    let mut counts = Counts::default();
    let mut stack: Vec<Frame> = Vec::new();
    stack.push(Frame {
        block: root,
        lo: [0u8; KEY],
        hi: [0xFFu8; KEY],
        level: None,
    });

    let mut child_ids: Vec<u64> = Vec::new();
    let mut child_keys: Vec<[u8; KEY]> = Vec::new();

    while let Some(frame) = stack.pop() {
        let block = frame.block;
        if block >= block_count {
            say_tree(label, block, Fault::Beyond { block_count });
            return Err(());
        }
        let index = block as usize;
        let bit = 1u8 << (index % 8);
        if visited[index / 8] & bit != 0 {
            say_tree(label, block, Fault::Visited);
            return Err(());
        }
        visited[index / 8] |= bit;

        let node = match load(
            device,
            block,
            block_count,
            generation,
            frame.level,
            &mut buffer,
        ) {
            Ok(node) => node,
            Err(fault) => {
                say_tree(label, block, fault);
                return Err(());
            }
        };

        counts.nodes += 1;
        child_ids.clear();
        child_keys.clear();

        for item in items(&buffer, &node, frame.lo, frame.hi, allowed) {
            match item {
                Ok((_, item_key, Payload::Leaf(value))) => {
                    counts.items += 1;
                    let kind = le32(&item_key, 8);
                    counts.types[kind as usize] += 1;
                    let _ = value;
                }
                Ok((_, item_key, Payload::Child(child))) => {
                    child_keys.push(item_key);
                    child_ids.push(child);
                }
                Err(fault) => {
                    say_tree(label, block, fault);
                    return Err(());
                }
            }
        }

        if !node.is_leaf() {
            if child_ids.is_empty() {
                say_tree(label, block, Fault::EmptyInternal);
                return Err(());
            }
            // The last child inherits the parent's upper bound and every other child
            // stops at the next key: that is what makes the tree searchable, and what a
            // damaged child pointer breaks.
            for position in (0..child_ids.len()).rev() {
                let hi = match child_keys.get(position + 1) {
                    Some(next) => *next,
                    None => frame.hi,
                };
                stack.push(Frame {
                    block: child_ids[position],
                    lo: child_keys[position],
                    hi,
                    level: Some(node.level - 1),
                });
            }
        }
    }

    console::print("[ofs-kernel] ofsfs: tree ");
    console::print(label);
    console::print(": ");
    plural(counts.nodes, " node, ", " nodes, ");
    plural(counts.items, " item", " items");
    console::print(" (");
    let mut first = true;
    for (kind, count) in counts.types.iter().enumerate() {
        if *count == 0 {
            continue;
        }
        if !first {
            console::print(", ");
        }
        first = false;
        console::print_dec(*count);
        console::print(" ");
        console::print(NAMES[kind]);
    }
    console::println(")");
    Ok(counts)
}

/// Prints the walk's summary line (`specs/ofsfs.md` §7.2): the boot's evidence that all
/// four trees were walked and not merely named.
pub fn summary(totals: Counts) {
    console::print("[ofs-kernel] ofsfs: 4 trees, ");
    plural(totals.nodes, " node, ", " nodes, ");
    plural(totals.items, " item", " items");
    console::println(", every node's checksum verified");
}
