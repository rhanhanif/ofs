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
    root: u64,
    pending_free_tree: u64,
}

impl Tx {
    pub fn new(superblock: &Superblock) -> Tx {
        Tx {
            generation: superblock.generation + 1,
            blocks: ::alloc::vec::Vec::new(),
            subvolume_tree: superblock.subvolume_tree,
            free_tree: superblock.free_tree,
            root: superblock.root,
            pending_free_tree: superblock.pending_free_tree,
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

    fn set_root(&mut self, block: u64) {
        self.root = block;
    }

    fn set_pending_free_tree(&mut self, block: u64) {
        self.pending_free_tree = block;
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
        self,
        device: &mut dyn BlockDevice,
        superblock: &Superblock,
    ) -> Result<Superblock, ()> {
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
        next.root = self.root;
        next.pending_free_tree = self.pending_free_tree;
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
        // The committed superblock, and not the one that was passed in: the next commit
        // in the same boot must build on this generation. Two commits from one stale
        // copy both wrote generation 2, and the second one's roots -- the ones from
        // before the first -- silently undid it.
        Ok(next)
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
) -> Result<Superblock, ()> {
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
        return Ok(*superblock);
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

/// The generation a snapshot record carries, which is the id that record answers to.
///
/// F11 stores the *source's* generation at the moment of the snapshot, because that is what
/// the deferred-free floor compares. Returning the committing generation instead -- which is
/// what happened first -- made `snap_create` answer 2 for a record that says 1, so the id
/// could not then be used to find the snapshot again.
pub fn snapshot_generation_of(
    device: &mut dyn BlockDevice,
    superblock: &Superblock,
    name: &[u8],
) -> Option<u64> {
    let items = items_of(
        device,
        "subvolumes",
        superblock.subvolume_tree,
        superblock,
        walk::SUBVOLUME_TYPES,
    )
    .ok()?;
    let wanted = walk::key(0, 5, fnv1a64(name));
    for (key, value) in items.iter() {
        if *key == wanted && value.len() >= 16 {
            return Some(walk::le64(value, 8));
        }
    }
    None
}

/// The name of the snapshot whose record carries `generation`, if one does.
///
/// A snapshot's id is the generation it recorded, because that is the only stable number a
/// record has: the key is the hash of a name the caller chose, and a caller that renamed
/// nothing still has to find the same snapshot twice.
pub fn snapshot_name_of(
    device: &mut dyn BlockDevice,
    superblock: &Superblock,
    generation: u64,
) -> Option<::alloc::vec::Vec<u8>> {
    let items = items_of(
        device,
        "subvolumes",
        superblock.subvolume_tree,
        superblock,
        walk::SUBVOLUME_TYPES,
    )
    .ok()?;
    for (key, value) in items.iter() {
        if walk::le64(value, 8) != generation || walk::le32(key, 8) != 5 {
            continue;
        }
        let length = walk::le32(value, 20) as usize;
        if 40 + length > value.len() {
            continue;
        }
        return Some(value[40..40 + length].to_vec());
    }
    None
}

/// F12, the other direction: points the root subvolume at a snapshot's root.
///
/// Nothing is copied and nothing is deleted. The blocks the file used stay reachable from
/// the snapshot that named them before it was written, which is why a rollback is one
/// insert into the subvolume tree -- and why it is instant however large the change was.
pub fn rollback(
    device: &mut dyn BlockDevice,
    superblock: &Superblock,
    space: &mut FreeSpace,
    name: &[u8],
) -> Result<Superblock, ()> {
    let mut items = items_of(
        device,
        "subvolumes",
        superblock.subvolume_tree,
        superblock,
        walk::SUBVOLUME_TYPES,
    )?;
    let wanted = walk::key(0, 5, fnv1a64(name));
    let Some((_, record)) = items.iter().find(|(key, _)| *key == wanted) else {
        console::print("[ofs-kernel] ofsfs: write: there is no subvolume named \"");
        console::print(core::str::from_utf8(name).unwrap_or("?"));
        console::println("\" to roll back to");
        return Err(());
    };
    let snapshot_root = walk::le64(record, 0);
    let snapshot_generation = walk::le64(record, 8);

    let mut tx = Tx::new(superblock);
    let root_key = walk::key(0, 5, fnv1a64(b"root"));
    let mut found = false;
    for (key, value) in items.iter_mut() {
        if *key == root_key {
            value[0..8].copy_from_slice(&snapshot_root.to_le_bytes());
            value[8..16].copy_from_slice(&snapshot_generation.to_le_bytes());
            found = true;
        }
    }
    if !found {
        console::println("[ofs-kernel] ofsfs: write: the subvolume tree has no root subvolume");
        return Err(());
    }
    let mut buffer = ::alloc::vec![0u8; BLOCK_BYTES];
    let Some(block) = tx.take(space) else {
        console::println("[ofs-kernel] ofsfs: write: no free block for the subvolume tree");
        return Err(());
    };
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
    let old_root = superblock.root;
    let old_subvolume_tree = superblock.subvolume_tree;
    tx.set_root(snapshot_root);
    // Two trees are replaced by a rollback: the subvolume leaf that named the state, and
    // the root tree that state had built. The snapshot's own tree is untouched, which is
    // the whole point -- the blocks the rollback appears to discard are still reachable
    // from the snapshot.
    free_old(
        &mut tx,
        device,
        superblock,
        space,
        &[
            (old_subvolume_tree, walk::SUBVOLUME_TYPES),
            (old_root, walk::ROOT_TYPES),
        ],
        &mut buffer,
    )?;

    drain_pending(&mut tx, device, superblock, space, &mut buffer)?;
    let free_block = match tx.take(space) {
        Some(block) => block,
        None => {
            console::println("[ofs-kernel] ofsfs: write: no free block for the free-space tree");
            return Err(());
        }
    };
    let runs = space.runs().to_vec();
    let mut free_items: ::alloc::vec::Vec<write::Item<'_>> = ::alloc::vec::Vec::new();
    let mut values: ::alloc::vec::Vec<[u8; 4]> = ::alloc::vec::Vec::new();
    for run in runs.iter() {
        values.push((run.blocks as u32).to_le_bytes());
    }
    for (run, value) in runs.iter().zip(values.iter()) {
        free_items.push(write::Item::leaf(walk::key(0, 4, run.start), value));
    }
    if let Err(full) = write::leaf(tx.generation, &free_items, &mut buffer) {
        full.say();
        return Err(());
    }
    tx.put(free_block, &buffer);
    tx.set_free_tree(free_block);
    console::print("[ofs-kernel] ofsfs: write: rolled back to \"");
    console::print(core::str::from_utf8(name).unwrap_or("?"));
    console::print("\", root ");
    console::print_dec(snapshot_root);
    console::print(", generation ");
    console::print_dec(snapshot_generation);
    console::println("");
    tx.finish(device, superblock)
}

/// F8's inode value: mode, uid, gid, links, size, three times, data_root, generation.
fn inode_value(mode: u32, size: u64, data_root: u64, generation: u64) -> ::alloc::vec::Vec<u8> {
    let mut value = ::alloc::vec::Vec::with_capacity(64);
    for field in [mode, 0, 0, 1] {
        value.extend_from_slice(&field.to_le_bytes());
    }
    value.extend_from_slice(&size.to_le_bytes());
    for _ in 0..3 {
        value.extend_from_slice(&generation.to_le_bytes());
    }
    value.extend_from_slice(&data_root.to_le_bytes());
    value.extend_from_slice(&generation.to_le_bytes());
    value
}

/// F9's dirent value: child inode, file type, name length, name.
fn dirent_value(child: u64, ftype: u32, name: &[u8]) -> ::alloc::vec::Vec<u8> {
    let mut value = ::alloc::vec::Vec::with_capacity(16 + name.len());
    value.extend_from_slice(&child.to_le_bytes());
    value.extend_from_slice(&ftype.to_le_bytes());
    value.extend_from_slice(&(name.len() as u32).to_le_bytes());
    value.extend_from_slice(name);
    value
}

/// F7's extent value: `phys`, `blocks`, `flags`.
fn extent_value(phys: u64, blocks: u32, flags: u32) -> ::alloc::vec::Vec<u8> {
    let mut value = ::alloc::vec::Vec::with_capacity(16);
    value.extend_from_slice(&phys.to_le_bytes());
    value.extend_from_slice(&blocks.to_le_bytes());
    value.extend_from_slice(&flags.to_le_bytes());
    value
}

/// Writes a file: one data block, one extent leaf, an inode, and a dirent in the root
/// directory -- four inserts into two trees, one commit.
///
/// The data block is written before anything names it, which is F15's rule applied to a
/// block that is not a node: a crash before the superblock leaves a block nobody points at
/// (a leak, which the pending-free tree will collect) and never a file whose bytes are not
/// there.
pub fn create_file(
    device: &mut dyn BlockDevice,
    superblock: &Superblock,
    space: &mut FreeSpace,
    name: &[u8],
    data: &[u8],
) -> Result<Superblock, ()> {
    create_files(device, superblock, space, &[(name, data)])
}

/// Writes several files in one transaction, which is what a package install is: one
/// generation for the whole set, or none of it (`specs/generations.md` §4.1 step 4).
///
/// Every file gets its own data blocks and its own extent leaf, and the root tree is rebuilt
/// once at the end — so the commit that names them names all of them, and a refusal anywhere
/// leaves the filesystem exactly as it was.
pub fn create_files(
    device: &mut dyn BlockDevice,
    superblock: &Superblock,
    space: &mut FreeSpace,
    files: &[(&[u8], &[u8])],
) -> Result<Superblock, ()> {
    create_in(device, superblock, space, 1, files)
}

/// Creates a directory inside `parent` and returns the new superblock and the directory's
/// inode number, so a caller can put files in it.
///
/// A directory is an inode with no data tree and a dirent of type 2 in its parent — the
/// smallest thing the format allows, which is all a store needs for `/system/store`.
pub fn create_dir(
    device: &mut dyn BlockDevice,
    superblock: &Superblock,
    space: &mut FreeSpace,
    parent: u64,
    name: &[u8],
) -> Result<(Superblock, u64), ()> {
    let mut tx = Tx::new(superblock);
    let mut root_items = items_of(device, "root", superblock.root, superblock, walk::ROOT_TYPES)?;
    let mut next_inode = 1u64;
    for (key, _) in root_items.iter() {
        if walk::le32(key, 8) == 0 {
            next_inode = next_inode.max(walk::le64(key, 0) + 1);
        }
    }
    if root_items
        .iter()
        .any(|(key, _)| *key == walk::key(parent, 1, fnv1a64(name)))
    {
        console::print("[ofs-kernel] ofsfs: write: ");
        console::print(core::str::from_utf8(name).unwrap_or("?"));
        console::println(" is already in that directory");
        return Err(());
    }
    let inode = next_inode;
    root_items.push((
        walk::key(inode, 0, 0),
        inode_value(0o040755, 0, 0, tx.generation),
    ));
    root_items.push((walk::key(parent, 1, fnv1a64(name)), dirent_value(inode, 2, name)));
    root_items.sort_by(|left, right| left.0.cmp(&right.0));

    let mut buffer = ::alloc::vec![0u8; BLOCK_BYTES];
    drain_pending(&mut tx, device, superblock, space, &mut buffer)?;
    let old_root = superblock.root;
    let root = rebuild(&mut tx, space, &root_items)?;
    tx.set_root(root);
    free_old(&mut tx, device, superblock, space, &[(old_root, walk::ROOT_TYPES)], &mut buffer)?;
    let Some(free_block) = tx.take(space) else {
        return Err(());
    };
    let runs = space.runs().to_vec();
    let mut free_items: ::alloc::vec::Vec<write::Item<'_>> = ::alloc::vec::Vec::new();
    let mut values: ::alloc::vec::Vec<[u8; 4]> = ::alloc::vec::Vec::new();
    for run in runs.iter() {
        values.push((run.blocks as u32).to_le_bytes());
    }
    for (run, value) in runs.iter().zip(values.iter()) {
        free_items.push(write::Item::leaf(walk::key(0, 4, run.start), value));
    }
    if let Err(full) = write::leaf(tx.generation, &free_items, &mut buffer) {
        full.say();
        return Err(());
    }
    tx.put(free_block, &buffer);
    tx.set_free_tree(free_block);
    Ok((tx.finish(device, superblock)?, inode))
}

/// Writes files into a directory whose inode number the caller names.
///
/// The root directory is inode 1 and every tree this kernel writes so far was flat, so the
/// parent was a constant in the code; naming it is what makes a directory tree possible —
/// `/system/store/` is a directory in the same root tree, keyed by its own inode.
pub fn create_in(
    device: &mut dyn BlockDevice,
    superblock: &Superblock,
    space: &mut FreeSpace,
    parent: u64,
    files: &[(&[u8], &[u8])],
) -> Result<Superblock, ()> {
    let mut tx = Tx::new(superblock);
    let mut root_items = items_of(
        device,
        "root",
        superblock.root,
        superblock,
        walk::ROOT_TYPES,
    )?;

    // The next inode number: one past the largest this tree already names.
    let mut next_inode = 1u64;
    for (key, _) in root_items.iter() {
        if walk::le32(key, 8) == 0 {
            next_inode = next_inode.max(walk::le64(key, 0) + 1);
        }
    }
    // Every name is checked before a block is taken, so a set with one duplicate leaves the
    // free space untouched instead of half-spent on names that will never be written.
    for (name, _) in files.iter() {
        if root_items
            .iter()
            .any(|(key, _)| *key == walk::key(parent, 1, fnv1a64(name)))
        {
            console::print("[ofs-kernel] ofsfs: write: ");
            console::print(core::str::from_utf8(name).unwrap_or("?"));
            console::println(" is already in the root directory");
            return Err(());
        }
    }

    let mut buffer = ::alloc::vec![0u8; BLOCK_BYTES];
    let mut inode = next_inode;
    for (name, data) in files.iter() {
        // The file's own tree, one leaf, in a block of its own.
        let blocks = (data.len() as u64).div_ceil(BLOCK_BYTES as u64).max(1);
        let Some(data_block) = tx.take(space) else {
            console::println("[ofs-kernel] ofsfs: write: no free block for the data");
            return Err(());
        };
        let Some(extent_block) = tx.take(space) else {
            console::println("[ofs-kernel] ofsfs: write: no free block for the extent tree");
            return Err(());
        };
        let mut payload = ::alloc::vec![0u8; (blocks as usize) * BLOCK_BYTES];
        payload[..data.len()].copy_from_slice(data);
        tx.put(data_block, &payload);
        let extent = extent_value(data_block, blocks as u32, 0);
        let extent_items = [write::Item::leaf(walk::key(inode, 2, 0), &extent)];
        if let Err(full) = write::leaf(tx.generation, &extent_items, &mut buffer) {
            full.say();
            return Err(());
        }
        tx.put(extent_block, &buffer);
        root_items.push((
            walk::key(inode, 0, 0),
            inode_value(0o100644, data.len() as u64, extent_block, tx.generation),
        ));
        root_items.push((
            walk::key(parent, 1, fnv1a64(name)),
            dirent_value(inode, 1, name),
        ));
        inode += 1;
    }
    root_items.sort_by(|left, right| left.0.cmp(&right.0));

    // F13's drain runs first, so the transaction that needs space can use what the last one
    // released instead of failing on a filesystem that is only full of history.
    drain_pending(&mut tx, device, superblock, space, &mut buffer)?;
    let old_root = superblock.root;
    let root = rebuild(&mut tx, space, &root_items)?;
    tx.set_root(root);
    // The tree that was just replaced is garbage: unreachable from the new root, and still
    // named by any snapshot taken before this commit. It waits in the pending set (F13)
    // rather than going back on the free list.
    free_old(
        &mut tx,
        device,
        superblock,
        space,
        &[(old_root, walk::ROOT_TYPES)],
        &mut buffer,
    )?;

    let free_block = match tx.take(space) {
        Some(block) => block,
        None => {
            console::println("[ofs-kernel] ofsfs: write: no free block for the free-space tree");
            return Err(());
        }
    };
    let runs = space.runs().to_vec();
    let mut free_items: ::alloc::vec::Vec<write::Item<'_>> = ::alloc::vec::Vec::new();
    let mut values: ::alloc::vec::Vec<[u8; 4]> = ::alloc::vec::Vec::new();
    for run in runs.iter() {
        values.push((run.blocks as u32).to_le_bytes());
    }
    for (run, value) in runs.iter().zip(values.iter()) {
        free_items.push(write::Item::leaf(walk::key(0, 4, run.start), value));
    }
    if let Err(full) = write::leaf(tx.generation, &free_items, &mut buffer) {
        full.say();
        return Err(());
    }
    tx.put(free_block, &buffer);
    tx.set_free_tree(free_block);
    tx.finish(device, superblock)
}

/// The oldest generation any live subvolume names: the floor F13 defers to.
fn oldest_live(device: &mut dyn BlockDevice, superblock: &Superblock) -> Result<u64, ()> {
    let items = items_of(
        device,
        "subvolumes",
        superblock.subvolume_tree,
        superblock,
        walk::SUBVOLUME_TYPES,
    )?;
    let mut oldest = u64::MAX;
    for (_, value) in items.iter() {
        oldest = oldest.min(walk::le64(value, 8));
    }
    Ok(if oldest == u64::MAX {
        superblock.generation
    } else {
        oldest
    })
}

/// F13's drain: pending runs that no live subvolume can reach go back on the free list.
///
/// A run is released when its generation is *below* the oldest live generation: a snapshot
/// taken at or after that generation can still reach the blocks, and handing them out would
/// corrupt the snapshot. The line reports what came back and what is still waiting, because
/// a filesystem whose free space is smaller than the blocks it has released is a fact the
/// operator has to see.
fn drain_pending(
    tx: &mut Tx,
    device: &mut dyn BlockDevice,
    superblock: &Superblock,
    space: &mut FreeSpace,
    buffer: &mut [u8],
) -> Result<(), ()> {
    let items = items_of(
        device,
        "pending free",
        superblock.pending_free_tree,
        superblock,
        walk::FREE_TYPES,
    )?;
    if items.is_empty() {
        return Ok(());
    }
    // The floor is the higher of two statements: what the subvolume records say (no live
    // snapshot is older) and what the superblock records as the oldest live generation. The
    // recorded one can move forward when an operator gives up a snapshot, and the records
    // can only ever move it further forward -- so the higher of the two is the safe floor.
    let floor = oldest_live(device, superblock)?.max(superblock.oldest_live);
    let mut keep: ::alloc::vec::Vec<([u8; walk::KEY], ::alloc::vec::Vec<u8>)> =
        ::alloc::vec::Vec::new();
    let mut released: ::alloc::vec::Vec<u64> = ::alloc::vec::Vec::new();
    let mut waiting = 0u64;
    for (key, value) in items.iter() {
        let generation = walk::le64(key, 0);
        let start = walk::le64(key, 16);
        let count = walk::le32(value, 0) as u64;
        if generation < floor {
            for block in start..start + count {
                released.push(block);
            }
        } else {
            waiting += count;
            keep.push((*key, value.clone()));
        }
    }
    if released.is_empty() {
        return Ok(());
    }
    for block in released.iter() {
        space.give_back(*block);
    }
    let Some(block) = tx.take(space) else {
        console::println("[ofs-kernel] ofsfs: write: no free block for the pending tree");
        return Err(());
    };
    let built: ::alloc::vec::Vec<write::Item<'_>> = keep
        .iter()
        .map(|(key, value)| write::Item::leaf(*key, value.as_slice()))
        .collect();
    if let Err(full) = write::leaf(tx.generation, &built, buffer) {
        full.say();
        return Err(());
    }
    tx.put(block, buffer);
    tx.set_pending_free_tree(block);
    console::print("[ofs-kernel] ofsfs: write: ");
    console::print_dec(released.len() as u64);
    console::print(" pending blocks came back at generation ");
    console::print_dec(tx.generation);
    console::print(", and ");
    console::print_dec(waiting);
    console::println(" still wait for a snapshot");
    Ok(())
}

/// F13: the blocks a commit replaced wait in the pending set, keyed by the generation that
/// freed them.
///
/// A block freed by a transaction newer than the oldest live generation must not be handed
/// out until every snapshot that pinned it is gone. This writes the pending entry and does
/// not drain it; draining is the next piece, and it needs "no live subvolume has a
/// generation at or below this one" to be computed rather than assumed.
fn free_old(
    tx: &mut Tx,
    device: &mut dyn BlockDevice,
    superblock: &Superblock,
    space: &mut FreeSpace,
    old: &[(u64, u16)],
    buffer: &mut [u8],
) -> Result<(), ()> {
    let mut blocks: ::alloc::vec::Vec<u64> = ::alloc::vec::Vec::new();
    for (root, allowed) in old.iter() {
        nodes_of(device, "old", *root, superblock, *allowed, &mut blocks)?;
    }
    if blocks.is_empty() {
        return Ok(());
    }
    let mut items = items_of(
        device,
        "pending free",
        superblock.pending_free_tree,
        superblock,
        walk::FREE_TYPES,
    )?;
    let runs = runs_of(&mut blocks);
    let mut count = 0u64;
    for (start, blocks_in_run) in runs.iter() {
        items.push((
            walk::key(tx.generation, 4, *start),
            blocks_in_run.to_le_bytes().to_vec(),
        ));
        count += *blocks_in_run as u64;
    }
    items.sort_by(|left, right| left.0.cmp(&right.0));
    let Some(block) = tx.take(space) else {
        console::println("[ofs-kernel] ofsfs: write: no free block for the pending-free tree");
        return Err(());
    };
    let built: ::alloc::vec::Vec<write::Item<'_>> = items
        .iter()
        .map(|(key, value)| write::Item::leaf(*key, value.as_slice()))
        .collect();
    if let Err(full) = write::leaf(tx.generation, &built, buffer) {
        full.say();
        return Err(());
    }
    tx.put(block, buffer);
    tx.set_pending_free_tree(block);
    console::print("[ofs-kernel] ofsfs: write: ");
    console::print_dec(count);
    console::print(" blocks are pending from generation ");
    console::print_dec(tx.generation);
    console::print(", and the oldest live generation is ");
    console::print_dec(superblock.oldest_live);
    console::println("");
    Ok(())
}

/// Every node block of a tree, so a commit can say what it made garbage.
///
/// A whole-tree rebuild leaves the previous tree untouched and unreachable, which is what
/// makes the commit copy-on-write; the price is that those blocks are now in nobody's
/// tree. They are not free yet -- a snapshot may still name that root -- so they go to the
/// pending set (`specs/ofsfs.md` F13) and wait for the generation that pinned them.
fn nodes_of(
    device: &mut dyn BlockDevice,
    label: &str,
    root: u64,
    superblock: &Superblock,
    allowed: u16,
    out: &mut ::alloc::vec::Vec<u64>,
) -> Result<(), ()> {
    if root == 0 {
        return Ok(());
    }
    let mut buffer = ::alloc::vec![0u8; BLOCK_BYTES];
    let mut stack: ::alloc::vec::Vec<(u64, [u8; walk::KEY], [u8; walk::KEY], Option<u8>)> =
        ::alloc::vec::Vec::new();
    stack.push((root, [0u8; walk::KEY], [0xFFu8; walk::KEY], None));
    let mut seen = 0u64;
    let mut child_ids: ::alloc::vec::Vec<u64> = ::alloc::vec::Vec::new();
    let mut child_keys: ::alloc::vec::Vec<[u8; walk::KEY]> = ::alloc::vec::Vec::new();
    while let Some((block, lo, hi, level)) = stack.pop() {
        seen += 1;
        if seen > superblock.block_count {
            walk::say_tree(label, block, walk::Fault::Visited);
            return Err(());
        }
        let node = match walk::load(
            device,
            block,
            superblock.block_count,
            superblock.generation,
            level,
            &mut buffer,
        ) {
            Ok(node) => node,
            Err(fault) => {
                walk::say_tree(label, block, fault);
                return Err(());
            }
        };
        out.push(block);
        child_ids.clear();
        child_keys.clear();
        for item in walk::items(&buffer, &node, lo, hi, allowed) {
            match item {
                Ok((_, key, Payload::Child(child))) => {
                    child_keys.push(key);
                    child_ids.push(child);
                }
                Ok((_, _, Payload::Leaf(_))) => {}
                Err(fault) => {
                    walk::say_tree(label, block, fault);
                    return Err(());
                }
            }
        }
        if !node.is_leaf() {
            for position in (0..child_ids.len()).rev() {
                let hi = match child_keys.get(position + 1) {
                    Some(next) => *next,
                    None => hi,
                };
                stack.push((child_ids[position], child_keys[position], hi, Some(node.level - 1)));
            }
        }
    }
    Ok(())
}

/// Coalesces a set of block numbers into runs, in address order: what a free list is made
/// of, and what a pending set is made of.
fn runs_of(blocks: &mut ::alloc::vec::Vec<u64>) -> ::alloc::vec::Vec<(u64, u32)> {
    blocks.sort_unstable();
    blocks.dedup();
    let mut runs: ::alloc::vec::Vec<(u64, u32)> = ::alloc::vec::Vec::new();
    for block in blocks.iter() {
        match runs.last_mut() {
            Some((start, count)) if *start + *count as u64 == *block => *count += 1,
            _ => runs.push((*block, 1)),
        }
    }
    runs
}

/// Rebuilds a tree from its items: leaves first, then each level above them, until one
/// node is left. Every node is a fresh block, which is what makes a commit copy-on-write
/// even when the change is one key -- the old nodes are untouched and still reachable from
/// the old root, which is what a snapshot holds.
///
/// This is a whole-tree rebuild and not a path copy. It is the honest first version: it
/// costs the tree's height in blocks per insert rather than one, and the commit that
/// needs the difference is the one that has a million files.
fn rebuild(
    tx: &mut Tx,
    space: &mut FreeSpace,
    items: &[([u8; walk::KEY], ::alloc::vec::Vec<u8>)],
) -> Result<u64, ()> {
    if items.is_empty() {
        return Ok(0);
    }
    let mut buffer = ::alloc::vec![0u8; BLOCK_BYTES];
    let mut level = 0u8;
    let mut nodes: ::alloc::vec::Vec<([u8; walk::KEY], u64)> = ::alloc::vec::Vec::new();
    let mut start = 0;
    while start < items.len() {
        let mut end = start;
        let mut used = 32usize;
        while end < items.len() && used + 32 + items[end].1.len() <= BLOCK_BYTES {
            used += 32 + items[end].1.len();
            end += 1;
        }
        let Some(block) = tx.take(space) else {
            console::println("[ofs-kernel] ofsfs: write: no free block for a leaf");
            return Err(());
        };
        let slice: ::alloc::vec::Vec<write::Item<'_>> = items[start..end]
            .iter()
            .map(|(key, value)| write::Item::leaf(*key, value.as_slice()))
            .collect();
        if let Err(full) = write::leaf(tx.generation, &slice, &mut buffer) {
            full.say();
            return Err(());
        }
        tx.put(block, &buffer);
        nodes.push((items[start].0, block));
        start = end;
    }
    while nodes.len() > 1 {
        level += 1;
        let mut up: ::alloc::vec::Vec<([u8; walk::KEY], u64)> = ::alloc::vec::Vec::new();
        let mut index = 0;
        while index < nodes.len() {
            let mut end = index;
            let mut used = 32usize;
            while end < nodes.len() && used + 32 <= BLOCK_BYTES {
                used += 32;
                end += 1;
            }
            let children: ::alloc::vec::Vec<write::Child> = nodes[index..end]
                .iter()
                .map(|(key, block)| write::Child {
                    key: *key,
                    block: *block,
                })
                .collect();
            let Some(block) = tx.take(space) else {
                console::println("[ofs-kernel] ofsfs: write: no free block for a parent");
                return Err(());
            };
            if let Err(full) = write::internal(tx.generation, level, &children, &mut buffer) {
                full.say();
                return Err(());
            }
            tx.put(block, &buffer);
            up.push((nodes[index].0, block));
            index = end;
        }
        nodes = up;
    }
    Ok(nodes[0].1)
}

/// Every leaf item of a tree, in key order.
///
/// The mount has already walked this tree with a bitmap that refuses a cycle, so within
/// one boot this descent is over a tree proven to terminate; the node bound is kept
/// anyway, because a bound costs nothing and a cycle here is a hang.
fn items_of(
    device: &mut dyn BlockDevice,
    label: &str,
    root: u64,
    superblock: &Superblock,
    allowed: u16,
) -> Result<::alloc::vec::Vec<([u8; walk::KEY], ::alloc::vec::Vec<u8>)>, ()> {
    let mut out = ::alloc::vec::Vec::new();
    if root == 0 {
        return Ok(out);
    }
    let mut buffer = ::alloc::vec![0u8; BLOCK_BYTES];
    let mut stack: ::alloc::vec::Vec<(u64, [u8; walk::KEY], [u8; walk::KEY], Option<u8>)> =
        ::alloc::vec::Vec::new();
    stack.push((root, [0u8; walk::KEY], [0xFFu8; walk::KEY], None));
    let mut seen = 0u64;
    let mut child_ids: ::alloc::vec::Vec<u64> = ::alloc::vec::Vec::new();
    let mut child_keys: ::alloc::vec::Vec<[u8; walk::KEY]> = ::alloc::vec::Vec::new();
    while let Some((block, lo, hi, level)) = stack.pop() {
        seen += 1;
        if seen > superblock.block_count {
            walk::say_tree(label, block, walk::Fault::Visited);
            return Err(());
        }
        let node = match walk::load(
            device,
            block,
            superblock.block_count,
            superblock.generation,
            level,
            &mut buffer,
        ) {
            Ok(node) => node,
            Err(fault) => {
                walk::say_tree(label, block, fault);
                return Err(());
            }
        };
        child_ids.clear();
        child_keys.clear();
        for item in walk::items(&buffer, &node, lo, hi, allowed) {
            match item {
                Ok((_, key, Payload::Leaf(value))) => out.push((key, value.to_vec())),
                Ok((_, key, Payload::Child(child))) => {
                    child_keys.push(key);
                    child_ids.push(child);
                }
                Err(fault) => {
                    walk::say_tree(label, block, fault);
                    return Err(());
                }
            }
        }
        if !node.is_leaf() {
            for position in (0..child_ids.len()).rev() {
                let hi = match child_keys.get(position + 1) {
                    Some(next) => *next,
                    None => hi,
                };
                stack.push((child_ids[position], child_keys[position], hi, Some(node.level - 1)));
            }
        }
    }
    Ok(out)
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

