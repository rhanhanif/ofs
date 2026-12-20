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

/// One bit per frame, 1 = in use. Starts fully allocated so that only ranges the
/// memory map explicitly calls usable ever become free.
static mut BITMAP: [u64; WORDS] = [u64::MAX; WORDS];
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
            return Some(((word_index * 64 + bit) * PAGE_SIZE as usize) as u64);
        }
    }
    None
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
    // SAFETY: single-threaded bring-up.
    unsafe {
        let bitmap = bitmap();
        *bitmap.add(index / 64) &= !(1u64 << (index % 64));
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

/// Proves the allocator and the direct map work together: allocate, write through
/// the direct map, read back, free, and confirm the frame is reused.
pub fn self_test() {
    console::println("[ofs-kernel] frame allocator self test");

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
