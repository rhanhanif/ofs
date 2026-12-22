//! The allocator: the free space as runs, and what it hands out.
//!
//! The walk checks that a free-space tree is a tree; it cannot check that the numbers in
//! its leaves *mean* anything, because an interval can be wrong in ways no checksum sees:
//! it can be empty, start inside the superblock, end past the last block, or overlap the
//! run next to it. Each of those hands one block to two owners, which is the failure this
//! module exists to refuse (`specs/ofsfs.md` F13a, F13b, §8.1).
//!
//! Allocation is first-fit with splitting, in memory, over the runs read at the start of
//! the transaction. The runs are not written back here: the commit path rebuilds the
//! free-space tree from the list this module returns, which is why the list is the whole
//! interface and `take` never touches the medium.

use alloc::vec::Vec;

use crate::console;
use crate::storage::ofsfs::walk::{self, Payload};
use crate::storage::ofsfs::Superblock;
use crate::storage::{BlockDevice, BLOCK_BYTES};

/// A run of free blocks: `blocks` blocks starting at `start`.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct Run {
    pub start: u64,
    pub blocks: u64,
}

impl Run {
    /// One past the last block of the run.
    pub fn end(&self) -> u64 {
        self.start + self.blocks
    }
}

/// Why a free-space tree cannot be trusted, and the numbers the line needs.
enum Refusal {
    /// A run of no blocks: a key that says "free here" and a value that says nothing.
    Empty { start: u64 },
    /// A run that starts in blocks 0 or 1, which are the superblock's own and are never
    /// in the allocator (`specs/ofsfs.md` §3).
    InsideSuperblock { start: u64, blocks: u64 },
    /// A run that ends past the last block of the filesystem.
    PastEnd {
        start: u64,
        blocks: u64,
        end: u64,
        block_count: u64,
    },
    /// A run that starts before the run read before it ends.
    Overlap {
        start: u64,
        blocks: u64,
        previous_start: u64,
        previous_end: u64,
    },
    /// A run that is free now and pinned at the same time: the block would be handed out
    /// twice, once by this transaction and once when the pending run drains.
    Pending { start: u64, blocks: u64 },
}

impl Refusal {
    fn say(&self) {
        console::print("[ofs-kernel] ofsfs: free space: the run at ");
        match self {
            Refusal::Empty { start } => {
                console::print_dec(*start);
                console::println(" is 0 blocks, and a run is at least one block");
            }
            Refusal::InsideSuperblock { start, blocks } => {
                console::print_dec(*start);
                console::print(" of ");
                console::print_dec(*blocks);
                console::println(" blocks starts inside the superblock's own blocks");
            }
            Refusal::PastEnd {
                start,
                blocks,
                end,
                block_count,
            } => {
                console::print_dec(*start);
                console::print(" of ");
                console::print_dec(*blocks);
                console::print(" blocks ends at ");
                console::print_dec(*end);
                console::print(", past block ");
                console::print_dec(*block_count);
                console::println("");
            }
            Refusal::Overlap {
                start,
                blocks,
                previous_start,
                previous_end,
            } => {
                console::print_dec(*start);
                console::print(" of ");
                console::print_dec(*blocks);
                console::print(" blocks starts before the run at ");
                console::print_dec(*previous_start);
                console::print(" ends at ");
                console::print_dec(*previous_end);
                console::println("");
            }
            Refusal::Pending { start, blocks } => {
                console::print_dec(*start);
                console::print(" of ");
                console::print_dec(*blocks);
                console::println(" blocks is free and pinned at once, so it would be handed out twice");
            }
        }
    }
}

/// Reads one tree of runs and appends them in key order.
///
/// The mount has already walked this tree with a bitmap that refuses a block reached
/// twice, so within one boot the descent below is over a tree already proven acyclic.
/// The bound is kept anyway: a counter that stops at `block_count` nodes costs nothing
/// and turns a cycle into a refusal instead of a hang the day this is called without a
/// walk in front of it.
fn collect(
    device: &mut dyn BlockDevice,
    label: &str,
    root: u64,
    generation: u64,
    block_count: u64,
    out: &mut Vec<Run>,
) -> Result<(), ()> {
    if root == 0 {
        return Ok(());
    }
    let mut buffer = alloc::vec![0u8; BLOCK_BYTES];
    let mut stack: Vec<(u64, [u8; walk::KEY], [u8; walk::KEY], Option<u8>)> = Vec::new();
    stack.push((root, [0u8; walk::KEY], [0xFFu8; walk::KEY], None));
    let mut visited = 0u64;
    let mut child_ids: Vec<u64> = Vec::new();
    let mut child_keys: Vec<[u8; walk::KEY]> = Vec::new();

    while let Some((block, lo, hi, level)) = stack.pop() {
        visited += 1;
        if visited > block_count {
            walk::say_tree(label, block, walk::Fault::Visited);
            return Err(());
        }
        let node = match walk::load(device, block, block_count, generation, level, &mut buffer) {
            Ok(node) => node,
            Err(fault) => {
                walk::say_tree(label, block, fault);
                return Err(());
            }
        };
        child_ids.clear();
        child_keys.clear();
        for item in walk::items(&buffer, &node, lo, hi, walk::FREE_TYPES) {
            match item {
                Ok((_, item_key, Payload::Leaf(value))) => {
                    out.push(Run {
                        start: walk::le64(&item_key, 16),
                        blocks: walk::le32(value, 0) as u64,
                    });
                }
                Ok((_, item_key, Payload::Child(child))) => {
                    child_keys.push(item_key);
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
                stack.push((
                    child_ids[position],
                    child_keys[position],
                    hi,
                    Some(node.level - 1),
                ));
            }
        }
    }
    Ok(())
}

/// The free space of a mounted filesystem, as runs in key order.
///
/// The pending set is read and checked but not kept: this commit asks what the allocator
/// would hand out, and a block the pending set pins is a block it must not, which F13b
/// settles before the list exists. The commit that drains the pending set is the one that
/// needs to hold it.
pub struct FreeSpace {
    runs: Vec<Run>,
}

fn plural(count: u64, one: &'static str, many: &'static str) {
    console::print_dec(count);
    console::print(if count == 1 { one } else { many });
}

/// `1 run`, `2 runs`: the number and the word together, because `plural(1, "1 run", ...)`
/// printed `11 run` the first time this line was written.
fn runs_word(count: usize) {
    console::print_dec(count as u64);
    console::print(if count == 1 { " run" } else { " runs" });
}

impl FreeSpace {
    /// Reads both trees of runs and checks what the numbers in them claim.
    ///
    /// Nothing is allocated when the trees do not add up: a commit that allocated from a
    /// self-contradictory free space is a commit that writes over a live block, and the
    /// expensive part is saying so rather than the four checks that say it.
    pub fn read(device: &mut dyn BlockDevice, superblock: &Superblock) -> Result<FreeSpace, ()> {
        let mut runs = Vec::new();
        collect(
            device,
            "free space",
            superblock.free_tree,
            superblock.generation,
            superblock.block_count,
            &mut runs,
        )?;
        let mut pending = Vec::new();
        collect(
            device,
            "pending free",
            superblock.pending_free_tree,
            superblock.generation,
            superblock.block_count,
            &mut pending,
        )?;

        // F13a, in key order: a run of no blocks, a run inside the superblock's own
        // blocks, a run past the end, and a run that overlaps the one before it. Sustained
        // only if every run is a non-empty interval and the intervals are disjoint and
        // inside the filesystem.
        let mut previous_start = 0u64;
        let mut previous_end = 0u64;
        for run in runs.iter() {
            let fault = if run.blocks == 0 {
                Some(Refusal::Empty { start: run.start })
            } else if run.start < 2 {
                Some(Refusal::InsideSuperblock {
                    start: run.start,
                    blocks: run.blocks,
                })
            } else if run.end() > superblock.block_count {
                Some(Refusal::PastEnd {
                    start: run.start,
                    blocks: run.blocks,
                    end: run.end(),
                    block_count: superblock.block_count,
                })
            } else if run.start < previous_end {
                Some(Refusal::Overlap {
                    start: run.start,
                    blocks: run.blocks,
                    previous_start,
                    previous_end,
                })
            } else {
                None
            };
            if let Some(fault) = fault {
                fault.say();
                console::println(
                    "[ofs-kernel] ofsfs: the free space does not add up, so nothing is allocated",
                );
                return Err(());
            }
            previous_start = run.start;
            previous_end = run.end();
        }

        // F13b: a block in both trees is a block that will be handed out twice.
        for pin in pending.iter() {
            for free in runs.iter() {
                if pin.start < free.end() && free.start < pin.end() {
                    let _ = free;
                    Refusal::Pending {
                        start: pin.start,
                        blocks: pin.blocks,
                    }
                    .say();
                    console::println(
                        "[ofs-kernel] ofsfs: the free space does not add up, so nothing is allocated",
                    );
                    return Err(());
                }
            }
        }

        // F13: the pending set is reported, because a filesystem whose free space is
        // smaller than the blocks it claims are free is a fact the operator has to see.
        let blocks: u64 = runs.iter().map(|run| run.blocks).sum();
        console::print("[ofs-kernel] ofsfs: free space: ");
        if runs.is_empty() {
            console::println("empty, so nothing can be allocated");
        } else {
            plural(blocks, " block in ", " blocks in ");
            let count = runs.len();
            runs_word(count);
            console::print(", the first at ");
            console::print_dec(runs[0].start);
            console::println("");
        }
        let pinned: u64 = pending.iter().map(|run| run.blocks).sum();
        console::print("[ofs-kernel] ofsfs: pending free: ");
        plural(pinned, " block in ", " blocks in ");
        runs_word(pending.len());
        console::println(if pending.is_empty() {
            ", so nothing waits for a snapshot"
        } else {
            ", waiting for a snapshot to go"
        });

        Ok(FreeSpace { runs })
    }

    /// The blocks this allocator would hand out: every run's blocks, summed.
    pub fn blocks(&self) -> u64 {
        self.runs.iter().map(|run| run.blocks).sum()
    }

    pub fn runs(&self) -> &[Run] {
        &self.runs
    }

    /// Puts one block back and keeps the list in address order, coalescing with the runs
    /// on either side so that a drained pending set does not leave the free list in
    /// fragments of one block.
    pub fn give_back(&mut self, block: u64) {
        let at = self.runs.iter().position(|run| run.start > block).unwrap_or(self.runs.len());
        let joins_left = at > 0 && self.runs[at - 1].end() == block;
        let joins_right = at < self.runs.len() && self.runs[at].start == block + 1;
        match (joins_left, joins_right) {
            (true, true) => {
                let right = self.runs.remove(at);
                self.runs[at - 1].blocks += 1 + right.blocks;
            }
            (true, false) => self.runs[at - 1].blocks += 1,
            (false, true) => {
                self.runs[at].start = block;
                self.runs[at].blocks += 1;
            }
            (false, false) => self.runs.insert(at, Run { start: block, blocks: 1 }),
        }
    }

    /// First-fit with splitting: the first run that is big enough gives `blocks` from its
    /// front, and its start moves past them. `None` when no single run is that big — a
    /// request is one contiguous extent and not a scatter of small ones.
    pub fn take(&mut self, blocks: u64) -> Option<Run> {
        for index in 0..self.runs.len() {
            if self.runs[index].blocks < blocks {
                continue;
            }
            let start = self.runs[index].start;
            if self.runs[index].blocks == blocks {
                self.runs.remove(index);
            } else {
                self.runs[index].start += blocks;
                self.runs[index].blocks -= blocks;
            }
            return Some(Run { start, blocks });
        }
        None
    }
}

/// What the boot asks the allocator, after the read path has asked its own questions.
///
/// Five allocations and one refusal, in an order where every line depends on the one
/// before it: the first-fit rule is only observable if a run is cut, a request is
/// refused, and the tree is finally emptied (`specs/ofsfs.md` §8.1).
pub fn boot_test(device: &mut dyn BlockDevice, superblock: &Superblock) -> bool {
    let Ok(mut space) = FreeSpace::read(device, superblock) else {
        return false;
    };

    let Some(first) = space.take(1) else {
        console::println("[ofs-kernel] ofsfs: a one-block request was refused on a filesystem with free space");
        return false;
    };
    console::print("[ofs-kernel] ofsfs: the allocator handed out block ");
    console::print_dec(first.start);
    console::print(", and ");
    console::print_dec(space.blocks());
    console::println(" blocks remain");

    let Some(second) = space.take(5) else {
        console::println("[ofs-kernel] ofsfs: a five-block request was refused");
        return false;
    };
    console::print("[ofs-kernel] ofsfs: the allocator handed out blocks ");
    console::print_dec(second.start);
    console::print("..");
    console::print_dec(second.end());
    console::print(", and ");
    console::print_dec(space.blocks());
    console::println(" blocks remain in 1 run");

    // One block more than is left: first-fit must refuse a request no single run can
    // satisfy, and must not take a piece of it.
    let too_big = space.blocks() + 1;
    if space.take(too_big).is_some() {
        console::print("[ofs-kernel] ofsfs: a request for ");
        console::print_dec(too_big);
        console::println(" blocks was granted, and no run is that big");
        return false;
    }
    console::print("[ofs-kernel] ofsfs: a ");
    console::print_dec(too_big);
    console::print("-block request is refused, and ");
    console::print_dec(space.blocks());
    console::println(" blocks are free");

    let all = space.blocks();
    let Some(rest) = space.take(all) else {
        console::println("[ofs-kernel] ofsfs: the whole free space could not be handed out");
        return false;
    };
    console::print("[ofs-kernel] ofsfs: the allocator handed out blocks ");
    console::print_dec(rest.start);
    console::print("..");
    console::print_dec(rest.end());
    if space.blocks() == 0 && space.runs().is_empty() {
        console::println(", and the free space is empty");
    } else {
        console::print(", and ");
        console::print_dec(space.blocks());
        console::println(" blocks remain, which is not empty");
        return false;
    }
    true
}
