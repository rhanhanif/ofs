//! Committing a transaction: new blocks bottom-up, then a root, then the superblocks.
//!
//! F15's order is the whole argument. A commit writes every new block before anything
//! names it, then the new superblock copy, flushes, writes the second copy, flushes. A
//! crash before the first copy leaves the old generation mounted; between the two leaves
//! one copy at the new generation whose tree was already on the medium. What a commit
//! must never do is expose a root whose children are not there yet.

use crate::console;
use crate::storage::ofsfs::read::fnv1a64;
use crate::storage::ofsfs::space::FreeSpace;
use crate::storage::ofsfs::walk::{self, Payload};
use crate::storage::ofsfs::{write, Superblock};
use crate::storage::{BlockDevice, BLOCK_BYTES};

/// A subvolume record's fixed part: `root`, `generation`, `flags`, `name_len` and the
/// parent's UUID (`specs/ofsfs.md` F11).
const SUBVOLUME_FIXED: usize = 40;

/// One block's worth of new content, waiting for the commit to name it.
struct NewBlock {
    block: u64,
    bytes: ::alloc::vec::Vec<u8>,
}

/// A transaction in progress: the blocks it has allocated, and the tree roots it will
/// leave behind.
///
/// Nothing reaches the medium until [`Tx::finish`], which is what makes a refused
/// transaction free: a commit that ran out of space stops with the disk exactly as it
/// was, because the blocks it planned were never written.
pub struct Tx {
    generation: u64,
    blocks: ::alloc::vec::Vec<NewBlock>,
    subvolume_tree: u64,
    free_tree: u64,
}

impl Tx {
    pub fn new(superblock: &Superblock) -> Tx {
        Tx {
            generation: superblock.generation + 1,
            blocks: ::alloc::vec::Vec::new(),
            subvolume_tree: superblock.subvolume_tree,
            free_tree: superblock.free_tree,
        }
    }

    /// Takes a block from the free space and returns its number, so the caller can build
    /// the node that will live there.
    fn take(&mut self, space: &mut FreeSpace) -> Option<u64> {
        space.take(1).map(|run| run.start)
    }

    /// Records a block's new content: written at [`Tx::finish`], in the order added.
    fn set_subvolume_tree(&mut self, block: u64) {
        self.subvolume_tree = block;
    }

    fn set_free_tree(&mut self, block: u64) {
        self.free_tree = block;
    }

    fn put(&mut self, block: u64, bytes: &[u8]) {        self.blocks.push(NewBlock {
            block,
            bytes: bytes.to_vec(),
        });
    }

    /// F15, in order, and it is the order that is the feature: every new block, then the
    /// first superblock copy, then a flush, then the second copy and a second flush. Until
    /// the first copy lands, a crash leaves the old generation in charge; after it, the
    /// tree it names is already on the medium.
    pub fn finish(
        mut self,
        device: &mut dyn BlockDevice,
        superblock: &Superblock,
    ) -> Result<(), ()> {
        let sectors = (BLOCK_BYTES / device.lba_size() as usize) as u16;
        // Bottom-up: the caller adds children before the root, so the order here is the
        // order they were built and nothing points at a block that is not yet written.
        for new in self.blocks.iter() {
            let first = new.block * (BLOCK_BYTES as u64 / device.lba_size() as u64);
            if device.write(first, sectors, &new.bytes).is_err() {
                console::print("[ofs-kernel] ofsfs: write: block ");
                console::print_dec(new.block);
                console::println(" could not be written");
                return Err(());
            }
        }

        let mut next = *superblock;
        next.generation = self.generation;
        next.subvolume_tree = self.subvolume_tree;
        next.free_tree = self.free_tree;
        let mut block = ::alloc::vec![0u8; BLOCK_BYTES];
        if super::encode(&next, &mut block).is_err() {
            return Err(());
        }

        // F15: primary, flush, secondary, flush. The flush is what makes the order mean
        // something: without it the device may reorder the two copies, and the point of
        // the order is that the second copy cannot land before the first.
        if device.write(0, sectors, &block).is_err() {
            console::println("[ofs-kernel] ofsfs: write: the primary superblock failed");
            return Err(());
        }
        if device.flush().is_err() {
            console::println("[ofs-kernel] ofsfs: write: the flush after the primary failed");
            return Err(());
        }
        let second = BLOCK_BYTES as u64 / device.lba_size() as u64;
        if device.write(second, sectors, &block).is_err() {
            console::println("[ofs-kernel] ofsfs: write: the secondary superblock failed");
            return Err(());
        }
        if device.flush().is_err() {
            console::println("[ofs-kernel] ofsfs: write: the flush after the secondary failed");
            return Err(());
        }

        console::print("[ofs-kernel] ofsfs: write: generation ");
        console::print_dec(self.generation);
        console::print(" committed, ");
        console::print_dec(self.blocks.len() as u64);
        console::println(" block(s) written");
        Ok(())
    }
}

/// F11: a snapshot is one insert. The new record names the source subvolume's root and
/// generation, no data block is copied, and the blocks written are the depth of the
/// subvolume tree -- one, because this image's subvolume tree is a single leaf.
pub fn snapshot(
    device: &mut dyn BlockDevice,
    superblock: &Superblock,
    space: &mut FreeSpace,
    name: &[u8],
) -> Result<(), ()> {
    let mut items: ::alloc::vec::Vec<([u8; walk::KEY], ::alloc::vec::Vec<u8>)> =
        ::alloc::vec::Vec::new();
    let root = superblock.subvolume_tree;
    if root != 0 {
        let mut buffer = ::alloc::vec![0u8; BLOCK_BYTES];
        let node = match walk::load(
            device,
            root,
            superblock.block_count,
            superblock.generation,
            None,
            &mut buffer,
        ) {
            Ok(node) => node,
            Err(fault) => {
                walk::say_tree("subvolumes", root, fault);
                return Err(());
            }
        };
        let lo = [0u8; walk::KEY];
        let hi = [0xFFu8; walk::KEY];
        for item in walk::items(&buffer, &node, lo, hi, walk::SUBVOLUME_TYPES) {
            match item {
                Ok((_, key, Payload::Leaf(value))) => items.push((key, value.to_vec())),
                Ok((_, _, Payload::Child(_))) => {
                    console::println("[ofs-kernel] ofsfs: write: the subvolume tree is not one leaf");
                    return Err(());
                }
                Err(fault) => {
                    walk::say_tree("subvolumes", root, fault);
                    return Err(());
                }
            }
        }
    }
    let wanted = walk::key(0, 5, fnv1a64(name));
    if items.iter().any(|(key, _)| *key == wanted) {
        console::print("[ofs-kernel] ofsfs: write: a subvolume named \"");
        console::print(core::str::from_utf8(name).unwrap_or("?"));
        console::println("\" is already in the tree, so nothing was written");
        return Ok(());
    }
    items.push((wanted, subvolume_record(superblock, name)));
    // The tree's order is the hash's, not the caller's: `snap1` sorts below `root` here,
    // and appending it built a node whose keys went backwards -- which the encoder refused
    // with `item 1 is not after the item before it` before anything was written.
    items.sort_by(|left, right| left.0.cmp(&right.0));
    let mut tx = Tx::new(superblock);
    let Some(block) = tx.take(space) else {
        console::println("[ofs-kernel] ofsfs: write: no free block for the snapshot");
        return Err(());
    };
    let mut buffer = ::alloc::vec![0u8; BLOCK_BYTES];
    let built: ::alloc::vec::Vec<write::Item<'_>> = items
        .iter()
        .map(|(key, value)| write::Item::leaf(*key, value.as_slice()))
        .collect();
    if let Err(full) = write::leaf(tx.generation, &built, &mut buffer) {
        full.say();
        return Err(());
    }
    tx.put(block, &buffer);
    tx.set_subvolume_tree(block);

    // The free space changes in the same transaction, or the new tree would name a block
    // the free-space tree still offers: one block, two owners, which is exactly what the
    // allocator refused a page earlier in this boot.
    let Some(free_block) = tx.take(space) else {
        console::println("[ofs-kernel] ofsfs: write: no free block for the free-space tree");
        return Err(());
    };
    // Taken after both allocations, and that order is the file's first bug found by a
    // second boot: the leaf was built from runs read before its own block was taken, so it
    // recorded block 17 as free -- the block the leaf itself lives in. The second boot
    // mounted a filesystem that offered its own metadata to the next writer.
    let runs = space.runs().to_vec();
    let mut free_items: ::alloc::vec::Vec<write::Item<'_>> = ::alloc::vec::Vec::new();
    let mut values: ::alloc::vec::Vec<[u8; 4]> = ::alloc::vec::Vec::new();
    for run in runs.iter() {
        values.push((run.blocks as u32).to_le_bytes());
    }
    for (run, value) in runs.iter().zip(values.iter()) {
        free_items.push(write::Item::leaf(walk::key(0, 4, run.start), value));
    }
    let mut free_buffer = ::alloc::vec![0u8; BLOCK_BYTES];
    if let Err(full) = write::leaf(tx.generation, &free_items, &mut free_buffer) {
        full.say();
        return Err(());
    }
    tx.put(free_block, &free_buffer);
    tx.set_free_tree(free_block);
    tx.finish(device, superblock)
}

/// F11's value: the source's root and generation, no flags, the name, and the parent's
/// UUID, which is this filesystem's own.
fn subvolume_record(superblock: &Superblock, name: &[u8]) -> ::alloc::vec::Vec<u8> {
    let mut value = ::alloc::vec::Vec::with_capacity(SUBVOLUME_FIXED + name.len());
    value.extend_from_slice(&superblock.root.to_le_bytes());
    value.extend_from_slice(&superblock.generation.to_le_bytes());
    value.extend_from_slice(&0u32.to_le_bytes());
    value.extend_from_slice(&(name.len() as u32).to_le_bytes());
    value.extend_from_slice(&superblock.uuid);
    value.extend_from_slice(name);
    value
}

