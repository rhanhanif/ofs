//! The kernel heap.
//!
//! A boundary-tag allocator over a virtually contiguous window that grows in
//! 2 MiB steps, each backed by one zeroed frame from the physical allocator.
//!
//! Block layout (16-byte header, 8-byte trailer, both 16-aligned):
//!
//! ```text
//!  offset 0         offset 16                offset size-8
//!  +----------------+------------------------+---------+
//!  | size | flags   | payload ...            |  size   |
//!  +----------------+------------------------+---------+
//! ```
//!
//! `size` covers the whole block including both ends, is a multiple of 16 and is
//! at least `MIN_BLOCK`. `flags` carries the free bit and a magic tag. The trailer
//! repeats the size so the previous block can be found without scanning.
//!
//! Requirements: `specs/heap.md` H1–H13.

use core::alloc::{GlobalAlloc, Layout};
use core::sync::atomic::{AtomicU64, Ordering};

use crate::console;
use crate::mem::{frame, paging};

/// Base of the heap window. A PML4 slot of its own: the direct map lives at
/// `0xFFFF_8000_...`, so a heap pointer can never alias a physical address (H1).
pub const HEAP_BASE: u64 = 0xFFFF_A000_0000_0000;

/// Growth step. This is the only granularity the page tables have (H3).
const CHUNK: u64 = 2 * 1024 * 1024;

/// Upper bound on the window. Without one, a request larger than the arena would
/// grow forever instead of failing (H5). Public because it is also the largest single
/// file the read path will hold: it reads a file whole, and a `Vec` that cannot be
/// allocated is a panic and not a refusal (`specs/ofsfs.md` F23).
pub const MAX_HEAP: u64 = 256 * 1024 * 1024;

/// Header: size and flags, 8 bytes each, so payloads start 16-aligned (H6).
#[repr(C)]
struct Header {
    size: usize,
    flags: usize,
}

const HEADER_SIZE: usize = core::mem::size_of::<Header>();
const TRAILER_SIZE: usize = core::mem::size_of::<usize>();
/// Smallest representable block: header, eight usable bytes, trailer.
const MIN_BLOCK: usize = 32;
const BLOCK_ALIGN: usize = 16;
const FLAG_FREE: usize = 1;
/// Tag stored above the low flag bits, so a header the allocator did not write is
/// recognisable (H12).
const MAGIC: usize = 0x0F5_4EEE_DB16;
const MAGIC_SHIFT: usize = 4;

const _: () = assert!(HEADER_SIZE == 16);
const _: () = assert!(TRAILER_SIZE == 8);
const _: () = assert!(MIN_BLOCK % BLOCK_ALIGN == 0);
const _: () = assert!(MIN_BLOCK >= HEADER_SIZE + TRAILER_SIZE);

/// End of the mapped window; grows by `CHUNK`.
static ARENA_END: AtomicU64 = AtomicU64::new(HEAP_BASE);

fn align_up(value: usize, align: usize) -> usize {
    (value + align - 1) & !(align - 1)
}

#[derive(Clone, Copy)]
struct Block {
    addr: u64,
}

impl Block {
    /// SAFETY: `addr` must be the start of a block inside the mapped window.
    unsafe fn header(&self) -> &'static mut Header {
        &mut *(self.addr as *mut Header)
    }

    unsafe fn size(&self) -> usize {
        self.header().size
    }

    unsafe fn flags(&self) -> usize {
        self.header().flags
    }

    unsafe fn is_free(&self) -> bool {
        self.flags() & FLAG_FREE != 0
    }

    unsafe fn set_flags(&self, flags: usize) {
        self.header().flags = flags;
    }

    /// Sets the size in the header and writes the matching trailer (H7).
    unsafe fn set_size(&self, size: usize) {
        self.header().size = size;
        let trailer = (self.addr as usize + size - TRAILER_SIZE) as *mut usize;
        core::ptr::write_unaligned(trailer, size);
    }

    unsafe fn next(&self) -> Option<Block> {
        let end = self.addr + self.size() as u64;
        if end >= ARENA_END.load(Ordering::Relaxed) {
            return None;
        }
        Some(Block { addr: end })
    }

    /// The previous block, found through the trailer rather than by scanning (H7).
    unsafe fn prev(&self) -> Option<Block> {
        if self.addr <= HEAP_BASE {
            return None;
        }
        let trailer = (self.addr as *const usize).sub(1);
        let prev_size = core::ptr::read_unaligned(trailer);
        if prev_size < MIN_BLOCK || prev_size as u64 > self.addr - HEAP_BASE {
            return None;
        }
        Some(Block {
            addr: self.addr - prev_size as u64,
        })
    }
}

/// Grows the window by one chunk (H2, H3, H4).
///
/// Returns false at the cap or when the physical allocator is out of frames,
/// which are the only failure modes at this layer.
fn grow() -> bool {
    let start = ARENA_END.load(Ordering::Relaxed);
    if start - HEAP_BASE >= MAX_HEAP {
        return false;
    }

    // A 2 MiB-aligned run of 512 frames, not one 4 KiB frame: the page tables map
    // this window 2 MiB at a time, and a 2 MiB entry cannot describe a physical
    // base with bits 12..20 set.
    let Some(physical) = frame::alloc_huge_zeroed() else {
        return false;
    };

    paging::map_2m(start, physical);
    ARENA_END.store(start + CHUNK, Ordering::Relaxed);

    // Seed the new area with one free block.
    let block = Block { addr: start };
    // SAFETY: the chunk was just mapped and is entirely ours.
    unsafe {
        block.set_flags(FLAG_FREE | (MAGIC << MAGIC_SHIFT));
        block.set_size(CHUNK as usize);

        // If the chunk before this one ends in a free block, merge them: two
        // adjacent free blocks must not exist (H8).
        if let Some(prev) = block.prev() {
            if prev.is_free() {
                prev.set_size(prev.size() + CHUNK as usize);
            }
        }
    }
    true
}

/// Initialises the window with its first chunk.
pub fn init() {
    if !grow() {
        crate::panic::panic_now("cannot allocate the first heap chunk");
    }
    let end = ARENA_END.load(Ordering::Relaxed);
    console::print("[ofs-kernel] heap: window at ");
    console::print_hex(HEAP_BASE);
    console::print("..");
    console::print_hex(end);
    console::print(", ");
    console::print_dec(chunks());
    console::print(" chunks of ");
    console::print_dec(CHUNK / 1024);
    console::println(" KiB");
}

/// Number of 2 MiB chunks mapped so far.
pub fn chunks() -> u64 {
    (ARENA_END.load(Ordering::Relaxed) - HEAP_BASE) / CHUNK
}

/// Allocates `size` bytes with `align`.
///
/// Returns null when the request cannot be satisfied, and never panics (H5).
unsafe fn allocate(size: usize, align: usize) -> *mut u8 {
    let size = size.max(1);
    let align = align.max(BLOCK_ALIGN);
    if !align.is_power_of_two() {
        return core::ptr::null_mut();
    }
    // Size of the payload block alone, then the worst-case alignment gap in front
    // of it: `try_carve` may move the payload forward by up to `align` bytes to
    // find a gap that is either empty or a block of its own.
    let payload_block = align_up(size.saturating_add(HEADER_SIZE + TRAILER_SIZE), BLOCK_ALIGN);
    let needed = payload_block.saturating_add(align).saturating_add(MIN_BLOCK);

    'walk: loop {
        let arena_end = ARENA_END.load(Ordering::Relaxed);
        let mut addr = HEAP_BASE;

        while addr < arena_end {
            let block = Block { addr };
            let block_size = block.size();

            // A header outside the invariant means the arena is corrupt, and
            // continuing would walk off into arbitrary memory.
            if block_size < MIN_BLOCK || block_size % BLOCK_ALIGN != 0 {
                crate::panic::panic_now("heap is corrupt: block size out of range");
            }

            if block.is_free() && block_size >= needed {
                if let Some(payload) = try_carve(block, block_size, size, align) {
                    return payload;
                }
            }

            addr += block_size as u64;
        }

        // Nothing fits. Grow and start the walk again from the bottom: a new chunk
        // may have been merged into the block before it, so the old walk position
        // no longer points at a block boundary.
        if !grow() {
            return core::ptr::null_mut();
        }
        continue 'walk;
    }
}

/// Splits `block` so that `size` bytes at `align` fit, and returns the payload.
///
/// Three pieces can come out of this: a free block in front (only when the
/// alignment gap can hold one), the allocated block, and a free block behind it.
unsafe fn try_carve(block: Block, block_size: usize, size: usize, align: usize) -> Option<*mut u8> {
    let start = block.addr as usize;
    let end = start + block_size;

    // The lowest aligned payload address this block can offer.
    let base_start = align_up(start + HEADER_SIZE, align) - HEADER_SIZE;

    // The gap in front either holds a real block or must not exist at all: a header
    // with no room for a payload inside it is not representable. When the gap is
    // too small, move the payload on by one whole alignment so the gap doubles in
    // size and becomes a block -- do *not* give up on this block. Giving up means
    // every block in the arena is skipped for that alignment class, the walk ends,
    // and the heap grows a chunk per request until it hits its cap, with an arena
    // that is 99% free and still cannot answer.
    let mut front = base_start - start;
    let mut aligned_start = base_start;
    if front != 0 && front < MIN_BLOCK {
        // Adding one alignment keeps `aligned_start + HEADER_SIZE` aligned, because
        // it was already congruent to minus the header size modulo `align`.
        aligned_start += align;
        front += align;
    }
    if front != 0 && front < MIN_BLOCK {
        // Still unrepresentable, which means the alignment is absurdly small;
        // without this the split below would write a header over itself.
        crate::panic::panic_now("heap cannot split an alignment gap into blocks");
    }

    let payload = aligned_start + HEADER_SIZE;
    let wanted = size + HEADER_SIZE + TRAILER_SIZE;
    let mut block_end = aligned_start + align_up(wanted, BLOCK_ALIGN);
    if block_end > end {
        return None;
    }

    if front != 0 {
        let front_block = Block { addr: start as u64 };
        front_block.set_flags(FLAG_FREE | (MAGIC << MAGIC_SHIFT));
        front_block.set_size(front);
    }

    let allocated = Block {
        addr: aligned_start as u64,
    };

    let back = end - block_end;
    if back >= MIN_BLOCK {
        let back_block = Block {
            addr: block_end as u64,
        };
        back_block.set_flags(FLAG_FREE | (MAGIC << MAGIC_SHIFT));
        back_block.set_size(back);
    } else {
        // Too small to be its own block: part of this allocation, so that no byte
        // is lost (H9).
        block_end = end;
    }

    let allocated_size = block_end - aligned_start;
    allocated.set_flags(MAGIC << MAGIC_SHIFT); // free bit clear
    allocated.set_size(allocated_size);

    Some(payload as *mut u8)
}

/// Returns a block to the free list and merges it with its neighbours (H8).
unsafe fn release(addr: u64) {
    let block = Block { addr };

    if block.flags() >> MAGIC_SHIFT != MAGIC {
        console::print("[ofs-kernel] heap: BAD FREE of ");
        console::print_hex(addr);
        console::println("");
        crate::panic::panic_now("free of a pointer the heap did not hand out");
    }
    if block.is_free() {
        crate::panic::panic_now("double free");
    }

    block.set_flags(block.flags() | FLAG_FREE);

    // Merge forward first, then backward: a run of three free blocks collapses in
    // a single pass this way.
    if let Some(next) = block.next() {
        if next.is_free() {
            block.set_size(block.size() + next.size());
        }
    }
    if let Some(prev) = block.prev() {
        if prev.is_free() {
            prev.set_size(prev.size() + block.size());
        }
    }
}

/// Walks the arena and checks every invariant from `specs/heap.md` §3.2.
///
/// Returns `(blocks, free bytes, free blocks)`, and panics with a description when
/// something does not add up. A head count of allocations proves nothing about the
/// arena's shape; this is what makes the self test mean anything.
pub fn check() -> (u64, u64, u64) {
    let arena_end = ARENA_END.load(Ordering::Relaxed);
    let mut addr = HEAP_BASE;
    let mut blocks = 0u64;
    let mut free_bytes = 0u64;
    let mut free_blocks = 0u64;
    let mut previous_was_free = false;

    // SAFETY: the arena is mapped and the walk is bounded by its end.
    unsafe {
        while addr < arena_end {
            let block = Block { addr };
            let size = block.size();

            if size < MIN_BLOCK || size % BLOCK_ALIGN != 0 {
                console::print("[ofs-kernel] heap: bad size ");
                console::print_dec(size as u64);
                console::print(" at ");
                console::print_hex(addr);
                console::println("");
                crate::panic::panic_now("heap block size is invalid");
            }
            if addr + size as u64 > arena_end {
                crate::panic::panic_now("heap block runs past the end of the window");
            }
            if block.flags() >> MAGIC_SHIFT != MAGIC {
                crate::panic::panic_now("heap block magic is wrong");
            }
            let trailer =
                core::ptr::read_unaligned((addr as usize + size - TRAILER_SIZE) as *const usize);
            if trailer != size {
                crate::panic::panic_now("heap block trailer disagrees with its header");
            }

            if block.is_free() {
                if previous_was_free {
                    crate::panic::panic_now("two adjacent free blocks");
                }
                free_blocks += 1;
                free_bytes += size as u64;
                previous_was_free = true;
            } else {
                previous_was_free = false;
            }

            blocks += 1;
            addr += size as u64;
        }

        if addr != arena_end {
            crate::panic::panic_now("heap blocks do not add up to the window size");
        }
    }

    (blocks, free_bytes, free_blocks)
}

// ---------------------------------------------------------------------------
// GlobalAlloc
// ---------------------------------------------------------------------------

struct KernelHeap;

unsafe impl GlobalAlloc for KernelHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        allocate(layout.size(), layout.align())
    }

    unsafe fn dealloc(&self, ptr: *mut u8, _layout: Layout) {
        if ptr.is_null() {
            return;
        }
        release(ptr as u64 - HEADER_SIZE as u64);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // Shrinking in place keeps the pointer stable and costs nothing (H13).
        if new_size <= layout.size() {
            return ptr;
        }

        let new_ptr = self.alloc(Layout::from_size_align_unchecked(new_size, layout.align()));
        if !new_ptr.is_null() {
            core::ptr::copy_nonoverlapping(ptr, new_ptr, layout.size());
            self.dealloc(ptr, layout);
        }
        new_ptr
    }
}

#[global_allocator]
static ALLOCATOR: KernelHeap = KernelHeap;

// ---------------------------------------------------------------------------
// Self test
// ---------------------------------------------------------------------------

/// A deterministic pseudo-random generator: a failing run has to be reproducible
/// from the serial log, so the seed must be enough.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // xorshift64*: three instructions, and this is a test.
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, limit: u64) -> u64 {
        self.next() % limit
    }
}

/// Runs the heap self test. Panics with a specific message on any failure.
pub fn self_test() {
    console::println("[ofs-kernel] heap self test");

    const SLOTS: usize = 96;
    // 96 slots of at most 3000 bytes is 288 KiB, so the whole phase has to fit in
    // the chunk the window started with. Measured once at the end: a heap that
    // grows because it cannot answer a request it has room for is the failure this
    // assertion exists for, and it is otherwise invisible -- the allocations still
    // succeed, the arena is just full of chunks that were never needed.
    let chunks_at_start = chunks();
    // (pointer, size, alignment, tag) for every live allocation.
    let mut live: [(u64, usize, usize, u8); SLOTS] = [(0, 0, 0, 0); SLOTS];
    let mut rng = Rng(0x0F5_5EED_1234_5678);
    let mut allocations = 0u64;
    let mut frees = 0u64;
    let mut peak_live = 0usize;

    for round in 0..SLOTS * 8 {
        let slot = round % SLOTS;

        // --- free the slot if it is occupied ---------------------------------
        if live[slot].0 != 0 {
            let (address, size, alignment, tag) = live[slot];
            // Verify the contents before returning it: a heap that hands the same
            // block to two owners fails here, not on some later corruption.
            for index in 0..size {
                let byte = unsafe { core::ptr::read_volatile((address as *const u8).add(index)) };
                if byte != tag {
                    console::print("[ofs-kernel] heap: block ");
                    console::print_hex(address);
                    console::print(" byte ");
                    console::print_dec(index as u64);
                    console::print(" is ");
                    console::print_dec(byte as u64);
                    console::print(", expected ");
                    console::print_dec(tag as u64);
                    console::println("");
                    crate::panic::panic_now("heap block contents were overwritten");
                }
            }
            unsafe {
                ALLOCATOR.dealloc(
                    address as *mut u8,
                    Layout::from_size_align_unchecked(size, alignment),
                );
            }
            live[slot] = (0, 0, 0, 0);
            frees += 1;
            continue;
        }

        // --- allocate --------------------------------------------------------
        let size = 1 + rng.below(3000) as usize;
        let alignment = 1usize << rng.below(9).min(6); // 1, 2, 4, 8, 16, 32, 64
        let tag = 1 + rng.below(254) as u8;

        let Some(layout) = Layout::from_size_align(size, alignment).ok() else {
            continue;
        };
        let pointer = unsafe { ALLOCATOR.alloc(layout) };
        if pointer.is_null() {
            // Out of memory is a legitimate outcome, not a failure.
            continue;
        }
        allocations += 1;

        if pointer as usize % alignment != 0 {
            crate::panic::panic_now("heap returned a misaligned pointer");
        }

        unsafe {
            for index in 0..size {
                core::ptr::write_volatile(pointer.add(index), tag);
            }
        }

        live[slot] = (pointer as u64, size, alignment, tag);
        peak_live = peak_live.max(live.iter().filter(|entry| entry.0 != 0).count());
    }

    // --- drain -------------------------------------------------------------
    for entry in live.iter() {
        if entry.0 != 0 {
            unsafe {
                ALLOCATOR.dealloc(
                    entry.0 as *mut u8,
                    Layout::from_size_align_unchecked(entry.1, entry.2),
                );
            }
            frees += 1;
        }
    }

    console::print("[ofs-kernel] heap self test: ");
    console::print_dec(allocations);
    console::print(" allocations, ");
    console::print_dec(frees);
    console::print(" frees, peak ");
    console::print_dec(peak_live as u64);
    console::println(" live");

    // --- the arena must now be one free block again ------------------------
    let (blocks, free_bytes, free_blocks) = check();
    let arena = ARENA_END.load(Ordering::Relaxed) - HEAP_BASE;

    console::print("[ofs-kernel] heap self test: ");
    console::print_dec(blocks);
    console::print(" blocks, ");
    console::print_dec(free_blocks);
    console::print(" free, ");
    console::print_dec(free_bytes / 1024);
    console::print(" of ");
    console::print_dec(arena / 1024);
    console::println(" KiB free");

    if blocks != 1 || free_blocks != 1 {
        crate::panic::panic_now("the heap did not coalesce back into one block");
    }

    console::print("[ofs-kernel] heap self test: ");
    console::print_dec(chunks_at_start);
    console::print(" chunk(s) at start, ");
    console::print_dec(chunks());
    console::println(" at end");
    if chunks() != chunks_at_start {
        crate::panic::panic_now("the heap grew for a working set that fits in one chunk");
    }
    if free_bytes != arena {
        crate::panic::panic_now("the heap lost bytes across the test");
    }
    console::println("[ofs-kernel] heap self test: coalesced");

    // --- alignment beyond 16 ----------------------------------------------
    // The block format only guarantees 16 bytes for free; anything stricter has
    // to be served by splitting (H10).
    for shift in 5..=12 {
        let alignment = 1usize << shift;
        let Some(layout) = Layout::from_size_align(64, alignment).ok() else {
            continue;
        };
        let pointer = unsafe { ALLOCATOR.alloc(layout) };
        if pointer.is_null() {
            break;
        }
        if pointer as usize % alignment != 0 {
            crate::panic::panic_now("heap did not honour an alignment above 16");
        }
        unsafe { ALLOCATOR.dealloc(pointer, layout) };
    }
    console::println("[ofs-kernel] heap self test: alignment ok");

    // --- a zero-sized allocation (H11) ------------------------------------
    let empty = Layout::from_size_align(0, 1).expect("invalid layout");
    let pointer = unsafe { ALLOCATOR.alloc(empty) };
    if pointer.is_null() {
        crate::panic::panic_now("a zero-sized allocation returned null");
    }
    unsafe { ALLOCATOR.dealloc(pointer, empty) };
    console::println("[ofs-kernel] heap self test: zero-sized ok");

    // --- realloc preserves contents (H13) ---------------------------------
    let layout = Layout::from_size_align(64, 8).expect("invalid layout");
    let pointer = unsafe { ALLOCATOR.alloc(layout) };
    if pointer.is_null() {
        crate::panic::panic_now("cannot allocate for the realloc test");
    }
    unsafe {
        for index in 0..64 {
            core::ptr::write_volatile(pointer.add(index), index as u8);
        }
        let bigger = ALLOCATOR.realloc(pointer, layout, 4096);
        if bigger.is_null() {
            crate::panic::panic_now("realloc returned null while growing");
        }
        for index in 0..64 {
            if core::ptr::read_volatile(bigger.add(index)) != index as u8 {
                crate::panic::panic_now("realloc lost the contents it promised to keep");
            }
        }
        ALLOCATOR.dealloc(bigger, Layout::from_size_align_unchecked(4096, 8));
    }
    console::println("[ofs-kernel] heap self test: realloc ok");

    // --- Rust's own collections, over this allocator ----------------------
    // The point of the whole exercise: later code can stop using fixed-size
    // static arrays.
    {
        use alloc::boxed::Box;
        use alloc::vec::Vec;

        let boxed = Box::new(0x0F5_u64);
        if *boxed != 0x0F5 {
            crate::panic::panic_now("Box over the kernel heap returned the wrong value");
        }

        let mut vector: Vec<u64> = Vec::new();
        for index in 0..2000u64 {
            vector.push(index.wrapping_mul(2_654_435_761));
        }
        if vector.len() != 2000 || vector[1999] != 1999u64.wrapping_mul(2_654_435_761) {
            crate::panic::panic_now("Vec over the kernel heap lost elements");
        }
    }

    let (blocks, free_bytes, _) = check();
    console::print("[ofs-kernel] heap self test: Box and Vec ok, ");
    console::print_dec(blocks);
    console::print(" block(s), ");
    console::print_dec(free_bytes / 1024);
    console::println(" KiB free");

    if blocks != 1 {
        crate::panic::panic_now("the heap did not coalesce after the collections");
    }

    console::println("[ofs-kernel] heap self test passed");
}
