//! Asking a mounted filesystem a question: a key, a path, a file's bytes.
//!
//! The walk proves the trees are trees. It does not answer anything, and a filesystem
//! is a thing you ask questions of. This is the other half of the same contract
//! (`specs/ofsfs.md` F17-F23, §7.4), and it verifies every node it touches with the
//! same two functions the walk uses -- [`super::walk::load`] and
//! [`super::walk::items`] -- because a lookup that checked less than a walk would be a
//! second, weaker definition of what this filesystem believes.
//!
//! Iterative for the same reason the walk is: a node is 64 KiB and the kernel's stack
//! is 16 KiB, and a depth a damaged disk controls must not be a depth the stack pays
//! for.

use alloc::vec::Vec;

use super::walk::{self, Payload, KEY};
use super::Superblock;
use crate::console;
use crate::storage::{BlockDevice, BLOCK_BYTES};

/// The directory a path starts from (`specs/ofsfs.md` F18).
pub const ROOT_INODE: u64 = 1;

/// The two trees a reader descends, named as `walk::say_path` prints them. A fault in a
/// file's extent tree must say "data", because "root" would name the wrong tree and the
/// sentence's job is to say which block of which tree failed.
const ROOT_TREE: &str = "root";
const DATA_TREE: &str = "data";

/// An extent's flags (`specs/ofsfs.md` F7): bit 0 compressed, bit 1 shared, bit 2 hole.
/// Only the hole is implemented, and the other two are refused by name rather than
/// read as if they were something.
const FLAG_HOLE: u32 = 4;

/// The file-type bits of an inode's `mode` (`specs/ofsfs.md` F8).
const MODE_TYPE: u32 = 0o170000;
const TYPE_DIRECTORY: u32 = 0o040000;
const TYPE_REGULAR: u32 = 0o100000;

/// A dirent's `ftype` (`specs/ofsfs.md` F9), which says what the entry names.
const FTYPE_REGULAR: u32 = 1;
const FTYPE_DIRECTORY: u32 = 2;

/// 64-bit FNV-1a, the name hash of `specs/ofsfs.md` F9.
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xCBF2_9CE4_8422_2325;
    for byte in bytes {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
    }
    hash
}

/// A 24-byte key (`specs/ofsfs.md` §7): object, type, pad, offset, little-endian.
pub fn key(object: u64, kind: u32, offset: u64) -> [u8; KEY] {
    let mut out = [0u8; KEY];
    out[..8].copy_from_slice(&object.to_le_bytes());
    out[8..12].copy_from_slice(&kind.to_le_bytes());
    out[16..24].copy_from_slice(&offset.to_le_bytes());
    out
}

/// An inode, as much of F8's value as a reader needs.
#[derive(Clone, Copy)]
pub struct Inode {
    pub number: u64,
    pub mode: u32,
    pub size: u64,
    pub data_root: u64,
}

impl Inode {
    /// The file type `mode` names, as a phrase the log can use. A table and not a cast:
    /// "a regular file" and "a directory" are the two this kernel opens, and everything
    /// else has to be recognisable as something it does not.
    pub fn kind(&self) -> &'static str {
        match self.mode & MODE_TYPE {
            TYPE_DIRECTORY => "a directory",
            TYPE_REGULAR => "a regular file",
            _ => "not a file type this kernel knows",
        }
    }

    pub fn is_directory(&self) -> bool {
        self.mode & MODE_TYPE == TYPE_DIRECTORY
    }

    pub fn is_regular(&self) -> bool {
        self.mode & MODE_TYPE == TYPE_REGULAR
    }

    /// How many 64 KiB blocks `size` covers, rounded up: 0 for an empty file.
    fn blocks(&self) -> u64 {
        (self.size + BLOCK_BYTES as u64 - 1) / BLOCK_BYTES as u64
    }
}

/// One entry of a directory (`specs/ofsfs.md` F9).
pub struct Entry {
    pub name: Vec<u8>,
    pub child: u64,
    pub ftype: u32,
}

/// What reading a file produced, and what it cost in the tree: the counts the log
/// line says, so that "1 extent" is a fact and not a description.
pub struct Contents {
    pub bytes: Vec<u8>,
    pub extents: u64,
    pub holes: u64,
}

/// Why a question could not be answered. Each variant carries the numbers its line
/// needs, so the sentence is decided where the check failed.
pub enum Refusal {
    /// A node on the way failed a check that has already printed its own line. A
    /// refusal that printed a second, guessed sentence about the same damage would make
    /// the log say two different things about one block.
    Reported,
    InodeMissing {
        number: u64,
    },
    NoEntry {
        name: Vec<u8>,
        dir: u64,
    },
    NotDirectory {
        inode: u64,
        kind: &'static str,
    },
    NotRegular {
        inode: u64,
        kind: &'static str,
    },
    NotSupported {
        component: &'static str,
    },
    /// A bumped key whose entry is named something whose hash is not the chain's: the
    /// key is a claim about the name, and this one is false (F9).
    NameHash {
        offset: u64,
        hash: u64,
    },
    /// A dirent whose `ftype` says one thing and whose inode says another.
    FileType {
        name: Vec<u8>,
        ftype: u32,
        inode: u64,
        kind: &'static str,
    },
    /// A dirent whose `name_len` runs past its own value.
    NameLength {
        name_len: u32,
        value_len: usize,
    },
    /// A file whose extents do not tile it: "there was no entry here" and "this block
    /// is zeroes" are different facts and only one of them is written down (F19).
    Gap {
        block: u64,
    },
    HolePhys {
        index: u64,
        phys: u64,
    },
    Flag {
        index: u64,
        flags: u32,
    },
    EmptyExtent {
        index: u64,
    },
    ExtentBeyond {
        index: u64,
        phys: u64,
        block_count: u64,
    },
    /// An extent that covers more blocks than the file has left. F19 says the extents
    /// tile the file; one that runs past its end overruns it, and the number of blocks
    /// it claims is a number a damaged disk chooses -- which is also why the check is
    /// not cosmetic: without it the read would try to allocate that many bytes.
    Overrun {
        index: u64,
        count: u32,
        remaining: u64,
    },
    /// An inode whose `size` is more than this read path will hold. `size` is a number
    /// the disk chooses, and a reader that sized its buffer from it before proving the
    /// file could be that big would ask for the claim first (F23).
    TooBig {
        inode: u64,
        size: u64,
        limit: u64,
    },
    Unreadable {
        index: u64,
        phys: u64,
    },
}

impl Refusal {
    /// The line, prefixed by the path that was being asked. Every sentence names the
    /// number it needs, so a reader can tell which entry of which file is the problem
    /// without finding the block by hand.
    pub fn say(&self, path: &str) {
        // Before the prefix: a refusal whose line has already been printed must print
        // nothing at all, and a prefix without a sentence is a broken line.
        if let Refusal::Reported = self {
            return;
        }
        console::print("[ofs-kernel] ofsfs: ");
        console::print(path);
        console::print(": ");
        match self {
            Refusal::Reported => {}
            Refusal::InodeMissing { number } => {
                console::print("inode ");
                console::print_dec(*number);
                console::print(" is not in the root tree");
            }
            Refusal::NoEntry { name, dir } => {
                console::print("no entry named ");
                quote(name);
                console::print(" in inode ");
                console::print_dec(*dir);
            }
            Refusal::NotDirectory { inode, kind } => {
                console::print("inode ");
                console::print_dec(*inode);
                console::print(" is ");
                console::print(kind);
                console::print(", and a path needs a directory here");
            }
            Refusal::NotRegular { inode, kind } => {
                console::print("inode ");
                console::print_dec(*inode);
                console::print(" is ");
                console::print(kind);
                console::print(", and only a regular file has bytes to read");
            }
            Refusal::NotSupported { component } => {
                quote(component.as_bytes());
                console::print(" is not resolved in this version, and a guess would");
                console::print(" be a wrong file");
            }
            Refusal::NameHash { offset, hash } => {
                console::print("the entry at offset ");
                console::print_dec(*offset);
                console::print(" is named something whose hash is ");
                console::print_dec(*hash);
                console::print(", so the key and the name disagree");
            }
            Refusal::FileType {
                name,
                ftype,
                inode,
                kind,
            } => {
                console::print("the entry ");
                quote(name);
                console::print(" says file type ");
                console::print_dec(*ftype as u64);
                console::print(", and inode ");
                console::print_dec(*inode);
                console::print(" is ");
                console::print(kind);
            }
            Refusal::NameLength {
                name_len,
                value_len,
            } => {
                console::print("a dirent of ");
                console::print_dec(*value_len as u64);
                console::print(" bytes says its name is ");
                console::print_dec(*name_len as u64);
                console::print(" of them");
            }
            Refusal::Gap { block } => {
                console::print("no extent covers block ");
                console::print_dec(*block);
                console::print(", and a file may not be sparse by omission");
            }
            Refusal::HolePhys { index, phys } => {
                console::print("extent ");
                console::print_dec(*index);
                console::print(" is a hole with physical block ");
                console::print_dec(*phys);
                console::print(", and a hole has no block to read (F7)");
            }
            Refusal::Flag { index, flags } => {
                console::print("extent ");
                console::print_dec(*index);
                console::print(" has flag ");
                console::print_dec(*flags as u64);
                console::print(", which this kernel does not implement");
            }
            Refusal::EmptyExtent { index } => {
                console::print("extent ");
                console::print_dec(*index);
                console::print(" covers no blocks, so it is not an extent");
            }
            Refusal::ExtentBeyond {
                index,
                phys,
                block_count,
            } => {
                console::print("extent ");
                console::print_dec(*index);
                console::print(" names block ");
                console::print_dec(*phys);
                console::print(", and the filesystem holds ");
                console::print_dec(*block_count);
                console::print(" blocks");
            }
            Refusal::Overrun {
                index,
                count,
                remaining,
            } => {
                console::print("extent ");
                console::print_dec(*index);
                console::print(" covers ");
                console::print_dec(*count as u64);
                console::print(" blocks, and the file has ");
                console::print_dec(*remaining);
            }
            Refusal::TooBig { inode, size, limit } => {
                console::print("inode ");
                console::print_dec(*inode);
                console::print(" says ");
                console::print_dec(*size);
                console::print(" bytes, and this read path holds ");
                console::print_dec(*limit);
            }
            Refusal::Unreadable { index, phys } => {
                console::print("extent ");
                console::print_dec(*index);
                console::print(" could not read its block ");
                console::print_dec(*phys);
            }
        }
        console::println("");
    }
}

/// Prints bytes as a quoted name: printable ASCII as itself, everything else escaped,
/// because a name is bytes and a line with a raw newline in it is two lines.
fn quote(bytes: &[u8]) {
    console::print("\"");
    for byte in bytes {
        match byte {
            b'"' => console::print("\\\""),
            b'\\' => console::print("\\\\"),
            b'\n' => console::print("\\n"),
            b'\r' => console::print("\\r"),
            b'\t' => console::print("\\t"),
            0x20..=0x7E => {
                let one = [*byte];
                // SAFETY: the range above is ASCII, which is valid UTF-8.
                console::print(unsafe { core::str::from_utf8_unchecked(&one) });
            }
            _ => {
                console::print("\\x");
                console::print_hex_byte(*byte);
            }
        }
    }
    console::print("\"");
}

/// A mounted filesystem, asked questions.
///
/// It borrows the device rather than owning it: the block layer has one request in
/// flight at a time, and a reader that held a copy of the device handle could be used
/// from two places at once. One `&mut` is the whole concurrency argument.
pub struct Reader<'a> {
    device: &'a mut dyn BlockDevice,
    superblock: Superblock,
    /// One node, reused: a 64 KiB allocation per node would be a page fault per level.
    buffer: Vec<u8>,
    /// The children of the node being descended, collected before one of them is
    /// chosen, because the range of a child is decided by the next child's key.
    kids: Vec<(u64, [u8; KEY])>,
}

impl<'a> Reader<'a> {
    pub fn new(device: &'a mut dyn BlockDevice, superblock: Superblock) -> Reader<'a> {
        Reader {
            device,
            superblock,
            buffer: alloc::vec![0u8; BLOCK_BYTES],
            kids: Vec::new(),
        }
    }

    /// Reads and checks the filesystem's root tree, which every question starts from.
    fn root(&self) -> u64 {
        self.superblock.root
    }

    /// F17's descent: one node per level, every node checked before a byte of it is
    /// believed, and the child for a key is the last one whose key is not greater than
    /// it. A lookup never visits the same block twice, because the level strictly
    /// decreases and a node whose level did not would be refused by `load`.
    fn lookup(
        &mut self,
        path: &str,
        tree: &'static str,
        root: u64,
        allowed: u16,
        wanted: [u8; KEY],
    ) -> Result<Option<Vec<u8>>, ()> {
        let mut block = root;
        let mut expected: Option<u8> = None;
        let mut lo = [0u8; KEY];
        let mut hi = [0xFFu8; KEY];

        loop {
            let node = match walk::load(
                self.device,
                block,
                self.superblock.block_count,
                self.superblock.generation,
                expected,
                &mut self.buffer,
            ) {
                Ok(node) => node,
                Err(fault) => {
                    walk::say_path(path, tree, block, fault);
                    return Err(());
                }
            };

            self.kids.clear();
            let mut found: Option<Vec<u8>> = None;
            // Every item is walked, not just up to the match: the checks live in the
            // iterator, and a lookup that stopped early would leave the rest of the
            // node unchecked -- a weaker reader than the walk, which is the bug this
            // module exists to prevent.
            for item in walk::items(&self.buffer, &node, lo, hi, allowed) {
                match item {
                    Ok((_, item_key, Payload::Leaf(value))) => {
                        if item_key == wanted {
                            found = Some(value.to_vec());
                        }
                    }
                    Ok((_, item_key, Payload::Child(child))) => {
                        self.kids.push((child, item_key));
                    }
                    Err(fault) => {
                        walk::say_path(path, tree, block, fault);
                        return Err(());
                    }
                }
            }

            if node.is_leaf() {
                return Ok(found);
            }

            let mut chosen = None;
            for (position, (_, item_key)) in self.kids.iter().enumerate() {
                if *item_key <= wanted {
                    chosen = Some(position);
                }
            }
            let Some(position) = chosen else {
                // The key sorts before this node's first one, so no child can hold it.
                return Ok(None);
            };
            let (child, child_lo) = self.kids[position];
            let child_hi = match self.kids.get(position + 1) {
                Some((_, next)) => *next,
                None => hi,
            };
            block = child;
            lo = child_lo;
            hi = child_hi;
            expected = Some(node.level - 1);
        }
    }

    /// Every leaf item in `[lo, hi)`, in key order (`F20`'s order, which is the tree's).
    ///
    /// The range a node is allowed to hold and the range the caller asked about are two
    /// different things, and keeping them apart is the whole of this function: the first
    /// is the tree's structure, checked by `items` against what the parent routed here;
    /// the second is the question, applied as a filter and as a reason not to descend a
    /// child at all. A reader that used the question as the structural range would refuse
    /// the root of every tree, whose first key is below the first key asked for.
    fn scan(
        &mut self,
        path: &str,
        tree: &'static str,
        root: u64,
        allowed: u16,
        lo: [u8; KEY],
        hi: [u8; KEY],
        out: &mut Vec<([u8; KEY], Vec<u8>)>,
    ) -> Result<(), ()> {
        let mut stack: Vec<(u64, [u8; KEY], [u8; KEY], Option<u8>)> = Vec::new();
        stack.push((root, [0u8; KEY], [0xFFu8; KEY], None));
        let mut children: Vec<(u64, [u8; KEY])> = Vec::new();

        while let Some((block, block_lo, block_hi, expected)) = stack.pop() {
            let node = match walk::load(
                self.device,
                block,
                self.superblock.block_count,
                self.superblock.generation,
                expected,
                &mut self.buffer,
            ) {
                Ok(node) => node,
                Err(fault) => {
                    walk::say_path(path, tree, block, fault);
                    return Err(());
                }
            };

            children.clear();
            for item in walk::items(&self.buffer, &node, block_lo, block_hi, allowed) {
                match item {
                    Ok((_, item_key, Payload::Leaf(value))) => {
                        if item_key >= lo && item_key < hi {
                            out.push((item_key, value.to_vec()));
                        }
                    }
                    Ok((_, item_key, Payload::Child(child))) => {
                        children.push((child, item_key));
                    }
                    Err(fault) => {
                        walk::say_path(path, tree, block, fault);
                        return Err(());
                    }
                }
            }

            // Reversed, because the stack pops last-in first and the range has to come
            // out in key order: the order of a listing is the tree's and not a sort.
            for position in (0..children.len()).rev() {
                let (child, child_lo) = children[position];
                let child_hi = match children.get(position + 1) {
                    Some((_, next)) => *next,
                    None => block_hi,
                };
                // A child whose whole range is above or below the question holds no
                // answer, and descending it would read a node the caller did not ask
                // about. Its own range is still the parent's routing, not the question.
                if child_lo >= hi || child_hi <= lo {
                    continue;
                }
                stack.push((child, child_lo, child_hi, Some(node.level - 1)));
            }
        }

        Ok(())
    }

    /// One inode by number (`specs/ofsfs.md` F8). `path` is the question being
    /// answered, which is the label a node fault is printed with.
    pub fn inode(&mut self, path: &str, number: u64) -> Result<Inode, Refusal> {
        let wanted = key(number, walk::TYPE_INODE, 0);
        let Some(value) = self
            .lookup(path, ROOT_TREE, self.root(), walk::ROOT_TYPES, wanted)
            .map_err(|()| Refusal::Reported)?
        else {
            return Err(Refusal::InodeMissing { number });
        };
        Ok(Inode {
            number,
            mode: walk::le32(&value, 0),
            size: walk::le64(&value, 16),
            data_root: walk::le64(&value, 48),
        })
    }

    /// F18: a path, one component at a time, with the name hash as the key and the name
    /// bytes as the tie-break that F9's collision rule requires.
    pub fn resolve(&mut self, path: &str) -> Result<Inode, Refusal> {
        let mut inode = self.inode(path, ROOT_INODE)?;
        for component in path.split('/') {
            if component.is_empty() {
                continue;
            }
            // Two constants and not the component itself: the line says which of the
            // two names was refused, and both are `'static`.
            if component == "." || component == ".." {
                return Err(Refusal::NotSupported {
                    component: if component == "." { "." } else { ".." },
                });
            }
            if !inode.is_directory() {
                return Err(Refusal::NotDirectory {
                    inode: inode.number,
                    kind: inode.kind(),
                });
            }

            let name = component.as_bytes();
            let hash = fnv1a64(name);
            let mut bump = 0u64;
            loop {
                let offset = hash.wrapping_add(bump);
                let wanted = key(inode.number, walk::TYPE_DIRENT, offset);
                let value = self
                    .lookup(path, ROOT_TREE, self.root(), walk::ROOT_TYPES, wanted)
                    .map_err(|()| Refusal::Reported)?;
                let Some(value) = value else {
                    return Err(Refusal::NoEntry {
                        name: name.to_vec(),
                        dir: inode.number,
                    });
                };
                let entry = parse_dirent(&value)?;
                // F9: a bumped key belongs to the collision chain of `hash`, so the
                // name at it has to hash to `hash` and not to something else that
                // happens to want this offset.
                if fnv1a64(&entry.name) != hash {
                    return Err(Refusal::NameHash {
                        offset,
                        hash: fnv1a64(&entry.name),
                    });
                }
                if entry.name == name {
                    let child = self.inode(path, entry.child)?;
                    // F9: `ftype` is a second opinion about what the inode is. One of
                    // the two is wrong, and a reader that believed the entry would
                    // treat a directory as a file.
                    let expected = match child.mode & MODE_TYPE {
                        TYPE_DIRECTORY => Some(FTYPE_DIRECTORY),
                        TYPE_REGULAR => Some(FTYPE_REGULAR),
                        _ => None,
                    };
                    if let Some(expected) = expected {
                        if entry.ftype != expected {
                            return Err(Refusal::FileType {
                                name: name.to_vec(),
                                ftype: entry.ftype,
                                inode: child.number,
                                kind: child.kind(),
                            });
                        }
                    }
                    inode = child;
                    break;
                }
                bump += 1;
            }
        }
        Ok(inode)
    }

    /// F20: a directory's entries, in key order, with F9's rule that an entry's offset
    /// is not less than its name's hash.
    pub fn entries(&mut self, path: &str, dir: &Inode) -> Result<Vec<Entry>, Refusal> {
        if !dir.is_directory() {
            return Err(Refusal::NotDirectory {
                inode: dir.number,
                kind: dir.kind(),
            });
        }
        let lo = key(dir.number, walk::TYPE_DIRENT, 0);
        let hi = key(dir.number, walk::TYPE_DIRENT + 1, 0);
        let mut found = Vec::new();
        self.scan(path, ROOT_TREE, self.root(), walk::ROOT_TYPES, lo, hi, &mut found)
            .map_err(|()| Refusal::Reported)?;

        let mut entries = Vec::new();
        for (item_key, value) in found {
            let entry = parse_dirent(&value)?;
            let offset = walk::le64(&item_key, 16);
            let hash = fnv1a64(&entry.name);
            // An entry keyed below its own name's hash is at an offset the name did
            // not choose: either the key or the name is wrong, and a listing that
            // printed it would be printing an entry no lookup could find.
            if hash > offset {
                return Err(Refusal::NameHash { offset, hash });
            }
            entries.push(entry);
        }
        Ok(entries)
    }

    /// F19: a file's bytes, from the extents that tile it, with a hole reading as
    /// zeroes and a gap refused.
    /// Reads one window of a file: `length` bytes starting at `offset`.
    ///
    /// This is the shape a VFS needs, and the reason `specs/ofsfs.md` §10 keeps the
    /// whole-file read as a limitation: a window's buffer is `length` bytes and not
    /// `size`, so a file larger than the arena can be read in pieces. It narrows what is
    /// copied and not what is checked — every extent still has to tile the file and every
    /// node is still verified, because a check that ran only for the blocks a caller
    /// wanted is a check a caller can skip.
    pub fn read_window(
        &mut self,
        path: &str,
        inode: &Inode,
        offset: u64,
        length: u64,
    ) -> Result<Vec<u8>, Refusal> {
        if !inode.is_regular() {
            return Err(Refusal::NotRegular {
                inode: inode.number,
                kind: inode.kind(),
            });
        }
        // A window at or past the end is empty and not an error: that is a read at end of
        // file. A length that runs past the end is shortened, the same rule backwards.
        if offset >= inode.size || length == 0 {
            return Ok(Vec::new());
        }
        let wanted = length.min(inode.size - offset);
        let capacity = self.superblock.block_count.saturating_mul(BLOCK_BYTES as u64);
        let limit = capacity.min(crate::mem::heap::MAX_HEAP);
        if wanted > limit {
            return Err(Refusal::TooBig {
                inode: inode.number,
                size: wanted,
                limit,
            });
        }
        let blocks = inode.blocks();
        if blocks > 0 && inode.data_root == 0 {
            return Err(Refusal::Gap { block: 0 });
        }
        let lo = key(inode.number, walk::TYPE_EXTENT, 0);
        let hi = key(inode.number, walk::TYPE_EXTENT + 1, 0);
        let mut raw = Vec::new();
        self.scan(path, DATA_TREE, inode.data_root, 1 << walk::TYPE_EXTENT, lo, hi, &mut raw)
            .map_err(|()| Refusal::Reported)?;
        self.window_of(inode, &raw, offset, wanted, blocks)
    }

    /// Reads a window of a file named by inode number alone, which is what a handle holds.
    ///
    /// The inode is re-read rather than carried: a number survives a commit and an extent
    /// root does not (`specs/ofsfs.md` §10). A number no tree holds is refused by name, so a
    /// stale handle fails instead of reading whatever now lives in that slot.
    pub fn read_inode(&mut self, number: u64, offset: u64, length: u64) -> Result<Vec<u8>, Refusal> {
        let inode = self.inode_by_number(number)?;
        let path = "/disk";
        self.read_window(path, &inode, offset, length)
    }

    /// Looks an inode number up in the root tree. The tree is keyed by object first, so the
    /// lookup is one descent to the key `(number, 0, 0)`.
    fn inode_by_number(&mut self, number: u64) -> Result<Inode, Refusal> {
        self.inode("/disk", number)
    }

    /// The window itself, over extents the caller has already scanned: every extent is
    /// still validated, and only the bytes are filtered.
    fn window_of(
        &mut self,
        inode: &Inode,
        raw: &[([u8; walk::KEY], Vec<u8>)],
        offset: u64,
        wanted: u64,
        blocks: u64,
    ) -> Result<Vec<u8>, Refusal> {
        let mut out = Vec::with_capacity(wanted as usize);
        let first = offset / BLOCK_BYTES as u64;
        let last = (offset + wanted - 1) / BLOCK_BYTES as u64;
        let sectors = (BLOCK_BYTES / self.device.lba_size() as usize) as u16;
        let mut scratch = alloc::vec![0u8; BLOCK_BYTES];
        let mut next = 0u64;
        for (item_key, value) in raw.iter() {
            let logical = walk::le64(item_key, 16);
            if logical != next {
                return Err(Refusal::Gap { block: next });
            }
            let phys = walk::le64(value, 0);
            let count = walk::le32(value, 8);
            let flags = walk::le32(value, 12);
            if count == 0 {
                return Err(Refusal::EmptyExtent { index: logical });
            }
            if flags & !FLAG_HOLE != 0 {
                return Err(Refusal::Flag {
                    index: logical,
                    flags,
                });
            }
            if count as u64 > blocks - next {
                return Err(Refusal::Overrun {
                    index: logical,
                    count,
                    remaining: blocks - next,
                });
            }
            if flags & FLAG_HOLE != 0 && phys != 0 {
                return Err(Refusal::HolePhys {
                    index: logical,
                    phys,
                });
            }
            if flags & FLAG_HOLE == 0 && phys + count as u64 > self.superblock.block_count {
                return Err(Refusal::ExtentBeyond {
                    index: logical,
                    phys,
                    block_count: self.superblock.block_count,
                });
            }
            // Only the blocks this window touches are read; the rest of the extent is
            // checked above and then skipped, which is the whole saving.
            let from = logical.max(first);
            let to = (logical + count as u64 - 1).min(last);
            for block in from..=to {
                let within = block - logical;
                let base = block * BLOCK_BYTES as u64;
                let start = offset.max(base);
                let end = (offset + wanted).min(base + BLOCK_BYTES as u64);
                let skip = (start - base) as usize;
                let take = (end - start) as usize;
                if take == 0 {
                    continue;
                }
                if flags & FLAG_HOLE != 0 {
                    out.resize(out.len() + take, 0);
                    continue;
                }
                let sector = (phys + within) * sectors as u64;
                if self.device.read(sector, sectors, &mut scratch).is_err() {
                    return Err(Refusal::Unreadable {
                        index: logical,
                        phys: phys + within,
                    });
                }
                out.extend_from_slice(&scratch[skip..skip + take]);
            }
            next += count as u64;
            if next > last {
                break;
            }
        }
        if next < blocks {
            return Err(Refusal::Gap { block: next });
        }
        let _ = inode;
        Ok(out)
    }

    pub fn read(&mut self, path: &str, inode: &Inode) -> Result<Contents, Refusal> {
        if !inode.is_regular() {            return Err(Refusal::NotRegular {
                inode: inode.number,
                kind: inode.kind(),
            });
        }
        // F23: a size is a claim, and the two things that can make it false are the
        // filesystem's capacity and this reader's arena -- a file is read whole, so it
        // has to fit in one buffer. Checked before `blocks` and before the buffer, so
        // that neither a huge size nor a huge block count is ever arithmetic.
        let capacity = self.superblock.block_count.saturating_mul(BLOCK_BYTES as u64);
        let limit = capacity.min(crate::mem::heap::MAX_HEAP);
        if inode.size > limit {
            return Err(Refusal::TooBig {
                inode: inode.number,
                size: inode.size,
                limit,
            });
        }
        let blocks = inode.blocks();
        if blocks == 0 {
            return Ok(Contents {
                bytes: Vec::new(),
                extents: 0,
                holes: 0,
            });
        }
        if inode.data_root == 0 {
            return Err(Refusal::Gap { block: 0 });
        }

        let lo = key(inode.number, walk::TYPE_EXTENT, 0);
        let hi = key(inode.number, walk::TYPE_EXTENT + 1, 0);
        let mut raw = Vec::new();
        self.scan(path, DATA_TREE, inode.data_root, 1 << walk::TYPE_EXTENT, lo, hi, &mut raw)
            .map_err(|()| Refusal::Reported)?;

        let mut bytes = Vec::with_capacity(inode.size as usize);
        let mut extents = 0u64;
        let mut holes = 0u64;
        let mut next = 0u64;

        for (item_key, value) in raw {
            let logical = walk::le64(&item_key, 16);
            if logical != next {
                return Err(Refusal::Gap { block: next });
            }
            let phys = walk::le64(&value, 0);
            let count = walk::le32(&value, 8);
            let flags = walk::le32(&value, 12);
            if count == 0 {
                return Err(Refusal::EmptyExtent { index: logical });
            }
            if flags & !FLAG_HOLE != 0 {
                return Err(Refusal::Flag {
                    index: logical,
                    flags,
                });
            }

            // The extent may not claim more blocks than the file has left. `count` is a
            // number the disk chooses, so an unbounded one is an allocation of that many
            // blocks: a bad sector would be a request for terabytes.
            if count as u64 > blocks - next {
                return Err(Refusal::Overrun {
                    index: logical,
                    count,
                    remaining: blocks - next,
                });
            }

            extents += 1;
            let bytes_wanted = count as u64 * BLOCK_BYTES as u64;
            if flags & FLAG_HOLE != 0 {
                if phys != 0 {
                    return Err(Refusal::HolePhys {
                        index: logical,
                        phys,
                    });
                }
                holes += 1;
                bytes.resize(bytes.len() + bytes_wanted as usize, 0);
            } else {
                if phys + count as u64 > self.superblock.block_count {
                    return Err(Refusal::ExtentBeyond {
                        index: logical,
                        phys,
                        block_count: self.superblock.block_count,
                    });
                }
                let start = bytes.len();
                bytes.resize(start + bytes_wanted as usize, 0);
                let sectors = (BLOCK_BYTES / self.device.lba_size() as usize) as u16;
                for block in 0..count as u64 {
                    let at = start + block as usize * BLOCK_BYTES;
                    let sector = (phys + block) * sectors as u64;
                    if self
                        .device
                        .read(sector, sectors, &mut bytes[at..at + BLOCK_BYTES])
                        .is_err()
                    {
                        return Err(Refusal::Unreadable {
                            index: logical,
                            phys: phys + block,
                        });
                    }
                }
            }

            next += count as u64;
            if next >= blocks {
                break;
            }
        }

        if next < blocks {
            return Err(Refusal::Gap { block: next });
        }
        bytes.truncate(inode.size as usize);
        Ok(Contents {
            bytes,
            extents,
            holes,
        })
    }
}

/// A dirent's value (`specs/ofsfs.md` F9): `child`, `ftype`, `name_len`, `name`.
fn parse_dirent(value: &[u8]) -> Result<Entry, Refusal> {
    let child = walk::le64(value, 0);
    let ftype = walk::le32(value, 8);
    let name_len = walk::le32(value, 12);
    if 16 + name_len as usize > value.len() {
        return Err(Refusal::NameLength {
            name_len,
            value_len: value.len(),
        });
    }
    Ok(Entry {
        name: value[16..16 + name_len as usize].to_vec(),
        child,
        ftype,
    })
}

/// One probe of the boot: the questions §7.4 says a mount answers out loud.
///
/// A mount that walked four trees and refused to read a single file would be a mount
/// that checked the metadata of a filesystem it cannot use, so the boot asks for a
/// file, a listing, a hole and a name that is not there, and prints each answer.
pub fn boot_test(device: &mut dyn BlockDevice, superblock: &Superblock) {
    let mut reader = Reader::new(device, *superblock);

    // Four questions with an answer and four whose answer is a refusal, asked on
    // purpose: a boot that never asks for a refusal is a boot that never proves the
    // check exists, which is the same rule the block layer's past-the-end read follows.
    // `file` answers two of the four (metadata and bytes), so the log has six answered
    // lines in all.
    /// Two windows, one of them across a hole: what a `read(2)` with a length does.
    ///
    /// The point is the buffer: `read` needs the whole file in one `Vec` and refuses what
    /// does not fit (F23), while a window asks the medium for the blocks it touches and
    /// nothing else. The offsets are chosen so that one window crosses a block boundary
    /// inside the file and the other starts inside the hole.
    fn window(reader: &mut Reader<'_>) -> Result<(), ()> {
        let Ok(inode) = reader.resolve("/hello.txt") else {
            return Err(());
        };
        let Ok(bytes) = reader.read_window("/hello.txt", &inode, 6, 5) else {
            return Err(());
        };
        if bytes != b"from " {
            return Err(());
        }
        let Ok(sparse) = reader.resolve("/sparse.bin") else {
            return Err(());
        };
        let Ok(hole) = reader.read_window("/sparse.bin", &sparse, 65536, 3) else {
            return Err(());
        };
        if hole != [0u8; 3] {
            return Err(());
        }
        let Ok(past) = reader.read_window("/hello.txt", &inode, 100, 4) else {
            return Err(());
        };
        if !past.is_empty() {
            return Err(());
        }
        console::print("[ofs-kernel] ofsfs: /hello.txt bytes 6..11 are \"");
        for byte in bytes.iter() {
            console::print(core::str::from_utf8(core::slice::from_ref(byte)).unwrap_or("?"));
        }
        console::print("\", /sparse.bin bytes 65536..65539 are ");
        for byte in hole.iter() {
            console::print_hex_byte(*byte);
        }
        console::print(", and a window at 100 of an 18-byte file is ");
        console::print_dec(past.len() as u64);
        console::println(" bytes");
        Ok(())
    }

    let answered = file(&mut reader, "/hello.txt").is_ok()
        && listing(&mut reader, "/").is_ok()
        && listing(&mut reader, "/docs").is_ok()
        && sparse(&mut reader).is_ok()
        && window(&mut reader).is_ok()
        && refused(&mut reader, "/nope.txt").is_ok()
        && refused(&mut reader, "/hello.txt/x").is_ok()
        && refused(&mut reader, "/..").is_ok()
        && not_regular(&mut reader, "/docs").is_ok();
    if !answered {
        console::println("[ofs-kernel] ofsfs: the read path stopped, so nothing above it is asked");
    }
}

/// A path that must be refused: the sentence is the evidence, and a path that resolved
/// prints a line naming the inode it should not have found.
fn refused(reader: &mut Reader, path: &str) -> Result<(), ()> {
    match reader.resolve(path) {
        Err(refusal) => {
            refusal.say(path);
            Ok(())
        }
        Ok(inode) => {
            console::print("[ofs-kernel] ofsfs: ");
            console::print(path);
            console::print(": resolved to inode ");
            console::print_dec(inode.number);
            console::print(", and it should not have");
            console::println("");
            Err(())
        }
    }
}

/// A directory asked for its bytes: `size` is not zero by accident, and a reader that
/// handed them over would be reading whatever the inode's numbers happened to say.
fn not_regular(reader: &mut Reader, path: &str) -> Result<(), ()> {
    let inode = match reader.resolve(path) {
        Ok(inode) => inode,
        Err(refusal) => {
            refusal.say(path);
            return Err(());
        }
    };
    match reader.read(path, &inode) {
        Err(refusal) => {
            refusal.say(path);
            Ok(())
        }
        Ok(contents) => {
            console::print("[ofs-kernel] ofsfs: ");
            console::print(path);
            console::print(": read ");
            console::print_dec(contents.bytes.len() as u64);
            console::print(" bytes out of a directory");
            console::println("");
            Err(())
        }
    }
}

/// A regular file's line and its bytes, escaped: the two facts a reader cares about,
/// and the second only printed because the first was checked.
fn file(reader: &mut Reader, path: &str) -> Result<(), ()> {
    let inode = match reader.resolve(path) {
        Ok(inode) => inode,
        Err(refusal) => {
            refusal.say(path);
            return Err(());
        }
    };
    let contents = match reader.read(path, &inode) {
        Ok(contents) => contents,
        Err(refusal) => {
            refusal.say(path);
            return Err(());
        }
    };

    console::print("[ofs-kernel] ofsfs: ");
    console::print(path);
    console::print(": inode ");
    console::print_dec(inode.number);
    console::print(", ");
    console::print(inode.kind());
    console::print(", ");
    console::print_dec(inode.size);
    console::print(" bytes, ");
    plural(contents.extents, " extent", " extents");
    if contents.holes != 0 {
        console::print(" and ");
        plural(contents.holes, " hole", " holes");
    }
    console::println("");

    console::print("[ofs-kernel] ofsfs: ");
    console::print(path);
    console::print(" reads ");
    quote(&contents.bytes);
    console::println("");
    Ok(())
}

/// A directory's line: the count and the names in the tree's order, which is the
/// hash's and not the alphabet's (`specs/ofsfs.md` F20).
fn listing(reader: &mut Reader, path: &str) -> Result<(), ()> {
    let inode = match reader.resolve(path) {
        Ok(inode) => inode,
        Err(refusal) => {
            refusal.say(path);
            return Err(());
        }
    };
    let entries = match reader.entries(path, &inode) {
        Ok(entries) => entries,
        Err(refusal) => {
            refusal.say(path);
            return Err(());
        }
    };

    console::print("[ofs-kernel] ofsfs: ");
    console::print(path);
    console::print(": inode ");
    console::print_dec(inode.number);
    console::print(", a directory of ");
    console::print_dec(entries.len() as u64);
    console::print(" name");
    console::print(if entries.len() == 1 { "" } else { "s" });
    if !entries.is_empty() {
        console::print(", in key order: ");
        for (position, entry) in entries.iter().enumerate() {
            if position != 0 {
                console::print(", ");
            }
            quote(&entry.name);
        }
    }
    console::println("");
    Ok(())
}

/// The sparse file: a line for what it is, and a line for what its hole does.
fn sparse(reader: &mut Reader) -> Result<(), ()> {
    let path = "/sparse.bin";
    let inode = match reader.resolve(path) {
        Ok(inode) => inode,
        Err(refusal) => {
            refusal.say(path);
            return Err(());
        }
    };
    let contents = match reader.read(path, &inode) {
        Ok(contents) => contents,
        Err(refusal) => {
            refusal.say(path);
            return Err(());
        }
    };

    console::print("[ofs-kernel] ofsfs: ");
    console::print(path);
    console::print(": inode ");
    console::print_dec(inode.number);
    console::print(", ");
    console::print(inode.kind());
    console::print(", ");
    console::print_dec(inode.size);
    console::print(" bytes, ");
    plural(contents.extents, " extent", " extents");
    console::print(" and ");
    plural(contents.holes, " hole", " holes");
    console::println("");

    // The three bytes at each end of the hole, and the hole's own three: the first
    // and third are read from a block, the middle one from nothing, and a reader that
    // mixed them up would print the same bytes either way -- which is why the line
    // prints which bytes are which.
    let front = contents.bytes[0..3].to_vec();
    let back = contents.bytes[contents.bytes.len() - 3..].to_vec();
    console::print("[ofs-kernel] ofsfs: ");
    console::print(path);
    console::print(": bytes 0..3 are ");
    for byte in front.iter() {
        console::print_hex_byte(*byte);
    }
    console::print(", bytes ");
    console::print_dec(inode.size - 3);
    console::print("..");
    console::print_dec(inode.size);
    console::print(" are ");
    for byte in back.iter() {
        console::print_hex_byte(*byte);
    }
    console::print(", and those 3 are the hole");
    console::println("");
    Ok(())
}

fn plural(count: u64, one: &'static str, many: &'static str) {
    console::print_dec(count);
    console::print(if count == 1 { one } else { many });
}
