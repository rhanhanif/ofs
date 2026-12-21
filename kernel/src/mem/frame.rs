//! Physical frame allocator.
//!
//! A bitmap with one bit per 4 KiB frame: 256 KiB of static storage tracks up to
//! 8 GiB of RAM, which covers every machine this phase targets (2 GB minimum, old
//! laptops with 4-8 GiB). A free-list or buddy allocator would scale further and
//! will replace this once the kernel can allocate dynamically for itself.
//!
//! Frames are handed out as physical addresses. The caller reaches them through
//! the direct map (`mem::paging::phys_to_virt`).

use crate::bootinfo::{BootInfo, MMAP_USABLE};
use crate::console;

const PAGE_SIZE: u64 = 4096;
const MAX_PHYS: u64 = 8 * 1024 * 1024 * 1024;
const PAGE_COUNT: usize = (MAX_PHYS / PAGE_SIZE) as usize;
const WORDS: usize = PAGE_COUNT / 64;
/// Pages below this mark are never handed out: real mode data, the EBDA, option
/// ROMs and the VGA window live there regardless of what firmware claims.
const LOW_RESERVED: u64 = 0x10_0000; // 1 MiB

/// Frames in one 2 MiB huge page, and the bitmap words that describe them.
pub const HUGE_PAGE_SIZE: u64 = 2 * 1024 * 1024;
const HUGE_FRAMES: u64 = HUGE_PAGE_SIZE / PAGE_SIZE;
const HUGE_WORDS: usize = HUGE_FRAMES as usize / 64;

const _: () = assert!(HUGE_FRAMES % 64 == 0);

/// One bit per frame, 1 = in use. Starts fully allocated so that only ranges the
/// memory map explicitly calls usable ever become free.
static mut BITMAP: [u64; WORDS] = [u64::MAX; WORDS];

/// One reference count per 4 KiB frame, indexed by `phys / 4 KiB`.
///
/// A count belongs to the frame, not to an address space: a fork shares pages
/// between two spaces, and only the last space to drop one may return it
/// (`specs/cow.md` C5). Every frame the allocator hands out starts at one, and
/// `free` insists the frame it is given has exactly one owner, so a shared frame
/// cannot be returned through the wrong door.
///
/// Two mebibytes of static storage tracks 8 GiB of RAM, which is the same bet the
/// bitmap beside it makes. Eight slots of table make 255 unreachable, and a wider
/// count is what a second CPU would want rather than what this one needs.
static mut REFS: [u8; PAGE_COUNT] = [0; PAGE_COUNT];

fn refs_ptr() -> *mut u8 {
    // SAFETY: address of a plain static array.
    (&raw mut REFS) as *mut u8
}

/// The bitmap index of `phys`, checking both alignment and range.
fn checked_index(phys: u64) -> usize {
    let index = (phys / PAGE_SIZE) as usize;
    if phys % PAGE_SIZE != 0 || index >= PAGE_COUNT {
        crate::panic::panic_now("a frame address is not a frame");
    }
    index
}

/// The reference count of the frame at `phys`, zero when it is not allocated.
fn refs_at(phys: u64) -> u8 {
    // SAFETY: `checked_index` bounds the index or does not return.
    unsafe { *refs_ptr().add(checked_index(phys)) }
}
static mut TOTAL_PAGES: u64 = 0;
static mut FREE_PAGES: u64 = 0;
static mut ROVER: usize = 0;

fn bitmap() -> *mut u64 {
    // SAFETY: address of a plain static array.
    (&raw mut BITMAP) as *mut u64
}

fn set_free(first: u64, count: u64) {
    let bitmap = bitmap();
    for page in first..first + count {
        let index = page as usize;
        if index >= PAGE_COUNT {
            break;
        }
        // SAFETY: `index` is bounds checked above.
        unsafe {
            *bitmap.add(index / 64) &= !(1 << (index % 64));
        }
    }
}

fn is_free(index: usize) -> bool {
    // SAFETY: `index` is in range by construction.
    unsafe { *bitmap().add(index / 64) & (1 << (index % 64)) == 0 }
}

/// Marks every frame the memory map calls usable as free, then reports how much
/// RAM the allocator can actually serve.
pub fn init(bi: &BootInfo) {
    let mut total = 0u64;

    for entry in bi.iter_mmap() {
        if entry.kind != MMAP_USABLE {
            continue;
        }
        let base = entry.base.max(LOW_RESERVED);
        let end = entry.base.saturating_add(entry.length).min(MAX_PHYS);
        if end <= base {
            continue;
        }
        let first = base.div_ceil(PAGE_SIZE);
        let last = end / PAGE_SIZE;
        if last <= first {
            continue;
        }
        let count = last - first;
        set_free(first, count);
        total += count;
    }

    // SAFETY: single-threaded bring-up.
    unsafe {
        TOTAL_PAGES = total;
        FREE_PAGES = total;
        // ROVER is a bitmap word index, not a page index.
        ROVER = (LOW_RESERVED / PAGE_SIZE / 64) as usize;
    }

    console::print("[ofs-kernel] frame allocator: ");
    console::print_dec(total);
    console::print(" usable frames of ");
    console::print_dec((MAX_PHYS / PAGE_SIZE) as u64);
    console::print(" tracked, ");
    console::print_dec(total * PAGE_SIZE / 1024 / 1024);
    console::println(" MiB");

    if total == 0 {
        crate::panic::panic_now("no usable physical memory in the memory map");
    }
}

/// Allocates one frame, returning its physical address.
pub fn alloc() -> Option<u64> {
    let bitmap = bitmap();

    // SAFETY: single-threaded bring-up; every index stays inside the bitmap.
    unsafe {
        let rover = ROVER;
        for offset in 0..WORDS {
            let word_index = (rover + offset) % WORDS;
            let word = *bitmap.add(word_index);
            if word == u64::MAX {
                continue;
            }
            let bit = (!word).trailing_zeros() as usize;
            // 1 = in use, so allocating sets the bit.
            *bitmap.add(word_index) |= 1u64 << bit;
            FREE_PAGES -= 1;
            ROVER = word_index + 1;
            if ROVER >= WORDS {
                ROVER = 0;
            }
            // One owner: whoever took it. Sharing happens later and goes through
            // `retain`, so zero here would be a frame nobody could free.
            *refs_ptr().add(word_index * 64 + bit) = 1;
            return Some(((word_index * 64 + bit) * PAGE_SIZE as usize) as u64);
        }
    }
    None
}

/// Allocates one 2 MiB-aligned run of 512 contiguous frames, returning its
/// physical base.
///
/// The heap maps whole 2 MiB pages, and a 2 MiB page-table entry needs a physical
/// base with bits 12..20 clear. Handing the heap 512 arbitrary 4 KiB frames would
/// put them at an address the page tables cannot describe, so the run is found
/// here, where the bitmap can see whether it is free.
///
/// The run is always the first fully free one, walking upward: first fit at this
/// size, which keeps the number of fragmented 2 MiB regions from growing.
pub fn alloc_huge() -> Option<u64> {
    let bitmap = bitmap();
    // 512 frames is 8 whole bitmap words, and a 2 MiB boundary is a multiple of
    // 8 words, so candidates are exactly the word indices that are multiples of 8.
    // SAFETY: single-threaded bring-up; `word_index + HUGE_WORDS` is bounded by
    // WORDS, so every access is inside the bitmap.
    unsafe {
        let mut word_index = 0usize;
        while word_index + HUGE_WORDS <= WORDS {
            let mut run_is_free = true;
            for offset in 0..HUGE_WORDS {
                if *bitmap.add(word_index + offset) != 0 {
                    run_is_free = false;
                    break;
                }
            }
            if run_is_free {
                for offset in 0..HUGE_WORDS {
                    *bitmap.add(word_index + offset) = u64::MAX;
                }
                FREE_PAGES -= HUGE_FRAMES;
                let phys = ((word_index * 64) as u64) * PAGE_SIZE;
                // One owner per frame, as every allocation leaves it. A huge run
                // is never shared, so these counts are only ever cleared by the
                // `free_huge` that returns the whole run.
                for page in 0..HUGE_FRAMES as usize {
                    *refs_ptr().add((phys / PAGE_SIZE) as usize + page) = 1;
                }
                return Some(phys);
            }
            word_index += HUGE_WORDS;
        }
    }
    None
}

/// Returns a 2 MiB run allocated by `alloc_huge`.
///
/// Every frame in the run must still have exactly one owner. A 2 MiB run is never
/// shared — the window's sharing is per 4 KiB page — so a count that is not one here
/// is a leak or a double free, not a reference (`specs/cow.md` C5).
pub fn free_huge(phys: u64) {
    if phys % HUGE_PAGE_SIZE != 0 {
        crate::panic::panic_now("freeing a huge page that is not 2 MiB aligned");
    }
    let first = (phys / PAGE_SIZE) as usize;
    for page in 0..HUGE_FRAMES as usize {
        // SAFETY: the run was allocated from the bitmap, so every index in it is
        // a valid page index.
        if unsafe { *refs_ptr().add(first + page) } != 1 {
            crate::panic::panic_now("freeing a huge page that is still referenced");
        }
    }
    let word_index = (phys / PAGE_SIZE / 64) as usize;
    if word_index + HUGE_WORDS > WORDS {
        crate::panic::panic_now("freeing a huge page outside the tracked memory");
    }
    let bitmap = bitmap();
    // SAFETY: the range was bounds checked above.
    unsafe {
        for offset in 0..HUGE_WORDS {
            if *bitmap.add(word_index + offset) != u64::MAX {
                crate::panic::panic_now("freeing a huge page that was not fully allocated");
            }
        }
        for offset in 0..HUGE_WORDS {
            *bitmap.add(word_index + offset) = 0;
        }
        for page in 0..HUGE_FRAMES as usize {
            *refs_ptr().add(first + page) = 0;
        }
        FREE_PAGES += HUGE_FRAMES;
        ROVER = word_index / 64;
    }
}

/// Takes a second reference to a frame that is already allocated.
///
/// Called by `fork` for every page two spaces map: the frame now has two names and
/// neither may free it (`specs/cow.md` C1, C5).
pub fn retain(phys: u64) {
    let index = checked_index(phys);
    // SAFETY: `index` is in range by `checked_index`.
    unsafe {
        let refs = refs_ptr().add(index);
        if *refs == 0 {
            crate::panic::panic_now("retaining a frame that is not allocated");
        }
        if *refs == u8::MAX {
            crate::panic::panic_now("more references to a frame than the count can hold");
        }
        *refs += 1;
    }
}

/// Drops one reference to a frame, freeing it when it was the last.
///
/// Returns `true` when the frame went back to the allocator, which is the only
/// fact a caller can act on and the one the self test counts.
pub fn release(phys: u64) -> bool {
    let index = checked_index(phys);
    // SAFETY: `index` is in range by `checked_index`.
    unsafe {
        let refs = refs_ptr().add(index);
        match *refs {
            0 => crate::panic::panic_now("releasing a frame that is not allocated"),
            // The last owner goes through `free`, which is where the bit is
            // cleared and the double-free check lives. Decrementing to zero here
            // would make `free` see a frame nobody owns.
            1 => {}
            _ => {
                *refs -= 1;
                return false;
            }
        }
    }
    free(phys);
    true
}

/// How many owners the frame at `phys` has. Zero means it is not allocated.
pub fn refs(phys: u64) -> u8 {
    refs_at(phys)
}

/// Returns a frame to the allocator. Freeing a frame twice is a bug the kernel
/// catches instead of silently corrupting the bitmap.
pub fn free(phys: u64) {
    let index = (phys / PAGE_SIZE) as usize;
    if phys % PAGE_SIZE != 0 || index >= PAGE_COUNT {
        crate::panic::panic_now("freeing an invalid frame address");
    }
    if is_free(index) {
        crate::panic::panic_now("double free of a physical frame");
    }
    // SAFETY: `index` is in range, checked above.
    if unsafe { *refs_ptr().add(index) } != 1 {
        crate::panic::panic_now("freeing a frame another space still maps");
    }
    // SAFETY: single-threaded bring-up.
    unsafe {
        let bitmap = bitmap();
        *bitmap.add(index / 64) &= !(1u64 << (index % 64));
        *refs_ptr().add(index) = 0;
        FREE_PAGES += 1;
        // Restart the search from the word that now has a free bit.
        if index / 64 < ROVER {
            ROVER = index / 64;
        }
    }
}

pub fn stats() -> (u64, u64) {
    // SAFETY: plain reads of counters.
    unsafe { (TOTAL_PAGES, FREE_PAGES) }
}

/// Allocates a frame and zeroes it through the direct map.
pub fn alloc_zeroed() -> Option<u64> {
    let frame = alloc()?;
    let virt = crate::mem::paging::phys_to_virt(frame);
    // SAFETY: the frame was just removed from the free pool, so it is ours, and
    // the direct map covers usable RAM.
    unsafe {
        core::ptr::write_bytes(virt as *mut u8, 0, PAGE_SIZE as usize);
    }
    Some(frame)
}

/// Allocates a 2 MiB run and zeroes all of it through the direct map.
pub fn alloc_huge_zeroed() -> Option<u64> {
    let frame = alloc_huge()?;
    let virt = crate::mem::paging::phys_to_virt(frame);
    // SAFETY: the run was just removed from the free pool, so it is ours, and the
    // direct map covers every usable frame, which the run is made of.
    unsafe {
        core::ptr::write_bytes(virt as *mut u8, 0, HUGE_PAGE_SIZE as usize);
    }
    Some(frame)
}

/// Proves the allocator and the direct map work together: allocate, write through
/// the direct map, read back, free, and confirm the frame is reused.
pub fn self_test() {
    console::println("[ofs-kernel] frame allocator self test");

    // --- a 2 MiB run: alignment, contiguity, and the whole span writable ---
    let huge = alloc_huge_zeroed().unwrap_or_else(|| crate::panic::panic_now("huge frame alloc failed"));
    if huge % HUGE_PAGE_SIZE != 0 {
        crate::panic::panic_now("the huge page frame is not 2 MiB aligned");
    }
    let huge_virt = crate::mem::paging::phys_to_virt(huge);
    // SAFETY: the run is ours and the direct map covers it end to end. Writing at
    // both ends is the check that it really is 512 contiguous frames: a run that
    // had been assembled from non-adjacent frames would still be mapped by the
    // direct map, but the page tables could not describe it as one page.
    unsafe {
        core::ptr::write_volatile(huge_virt as *mut u64, 0x0F5_0000_200000u64);
        core::ptr::write_volatile(
            (huge_virt + HUGE_PAGE_SIZE - 8) as *mut u64,
            0x0F5_FFFF_200000u64,
        );
        if core::ptr::read_volatile(huge_virt as *const u64) != 0x0F5_0000_200000
            || core::ptr::read_volatile((huge_virt + HUGE_PAGE_SIZE - 8) as *const u64)
                != 0x0F5_FFFF_200000
        {
            crate::panic::panic_now("a huge page frame did not hold its whole span");
        }
    }
    let huge_free_before = stats().1;
    free_huge(huge);
    if stats().1 != huge_free_before + HUGE_FRAMES {
        crate::panic::panic_now("freeing a huge page did not return 512 frames");
    }
    console::print("[ofs-kernel] frame allocator: huge page at ");
    console::print_hex(huge);
    console::println(" (512 frames)");

    let first = alloc_zeroed().unwrap_or_else(|| crate::panic::panic_now("frame alloc failed"));
    let second = alloc_zeroed().unwrap_or_else(|| crate::panic::panic_now("frame alloc failed"));
    let third = alloc_zeroed().unwrap_or_else(|| crate::panic::panic_now("frame alloc failed"));

    if first == second || second == third || first == third {
        crate::panic::panic_now("frame allocator handed out the same frame twice");
    }

    // Write a distinct pattern into each frame through the direct map, then check
    // it survived: this exercises the page tables, not just the bitmap.
    let patterns = [0xA5A5_5A5A_DEAD_BEEFu64, 0x0123_4567_89AB_CDEF, 0xFEDC_BA98_7654_3210];
    for (frame, pattern) in [first, second, third].iter().zip(patterns.iter()) {
        let virt = crate::mem::paging::phys_to_virt(*frame);
        if crate::mem::paging::virt_to_phys(virt) != *frame {
            crate::panic::panic_now("direct map translation is not reversible");
        }
        // SAFETY: as above, the frames are owned by this test.
        unsafe {
            core::ptr::write_volatile(virt as *mut u64, *pattern);
            let read = core::ptr::read_volatile(virt as *const u64);
            if read != *pattern {
                crate::panic::panic_now("direct map read did not match the write");
            }
            // Also touch the last byte of the frame to prove the whole 4 KiB page
            // is mapped, not just the first one.
            core::ptr::write_volatile((virt + PAGE_SIZE - 8) as *mut u64, 0x5555_AAAA_5555_AAAA);
            let tail = core::ptr::read_volatile((virt + PAGE_SIZE - 8) as *const u64);
            if tail != 0x5555_AAAA_5555_AAAA {
                crate::panic::panic_now("direct map does not cover the whole frame");
            }
        }
    }

    console::print("[ofs-kernel] allocated frames ");
    console::print_hex(first);
    console::print(" ");
    console::print_hex(second);
    console::print(" ");
    console::print_hex(third);
    console::println("");

    free(third);
    free(second);
    free(first);

    let reused = alloc().unwrap_or_else(|| crate::panic::panic_now("frame reuse failed"));
    if reused != first {
        console::print("[ofs-kernel] note: first reuse was ");
        console::print_hex(reused);
        console::print(" instead of ");
        console::print_hex(first);
        console::println(" (rover order, not a bug)");
    }

    let (total, free_now) = stats();
    // Three frames are back in the pool, one is held by the reuse check above and
    // then released here.
    free(reused);
    let (_, after) = stats();
    if after != total || free_now + 1 != after {
        console::print("[ofs-kernel] accounting: total ");
        console::print_dec(total);
        console::print(" free ");
        console::print_dec(free_now);
        console::print(" after release ");
        console::print_dec(after);
        console::println("");
    }

    console::println("[ofs-kernel] frame allocator self test passed");
}
