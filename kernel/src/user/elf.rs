//! An ELF64 image loader for user tasks.
//!
//! Deliberately narrow: statically linked, executable, one address space, and only
//! the region layout this slice defines. Every field that decides where bytes land
//! is checked before it is used, because the image is data, and data that decides
//! where memory is written is the thing an attacker would choose.
//!
//! Requirements: `specs/user-mode.md` U4–U8, `specs/scheduler.md` S3, S4.
//!
//! The loader writes into an [`AddressSpace`], never into "the" page tables: with
//! one space per process there is no single place where a segment belongs, and a
//! loader that assumed there was would hand two processes the same memory.

use crate::console;
use crate::mem::address_space::{AddressSpace, Kind};
use crate::mem::frame;
use crate::mem::paging;
use crate::user;

// --- ELF64 layout ----------------------------------------------------------

const EI_NIDENT: usize = 16;
const ELF_MAGIC: [u8; 4] = [0x7F, b'E', b'L', b'F'];
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const ET_EXEC: u16 = 2;
const EM_X86_64: u16 = 0x3E;
const PT_LOAD: u32 = 1;

const PF_X: u32 = 1 << 0;
const PF_W: u32 = 1 << 1;

/// Offset of each field this loader reads inside the ELF64 header.
const E_TYPE: usize = 16;
const E_MACHINE: usize = 18;
const E_ENTRY: usize = 24;
const E_PHOFF: usize = 32;
const E_PHENTSIZE: usize = 54;
const E_PHNUM: usize = 56;

/// A program header is 56 bytes; only the fields used here are named.
const PH_SIZE: usize = 56;
const P_TYPE: usize = 0;
const P_FLAGS: usize = 4;
const P_OFFSET: usize = 8;
const P_VADDR: usize = 16;
const P_FILESZ: usize = 32;
const P_MEMSZ: usize = 40;

#[derive(Debug, Clone, Copy)]
pub enum LoadError {
    Truncated,
    Magic,
    Class,
    Encoding,
    Type,
    Machine,
    ProgramHeaders,
    SegmentOutsideWindow,
    MixedPermissions,
    OutOfMemory,
    EntryOutsideCode,
}

impl LoadError {
    pub fn message(self) -> &'static str {
        match self {
            LoadError::Truncated => "image is too small to be an ELF64 file",
            LoadError::Magic => "image does not start with the ELF magic",
            LoadError::Class => "image is not a 64-bit ELF",
            LoadError::Encoding => "image is not little-endian",
            LoadError::Type => "image is not an executable",
            LoadError::Machine => "image is not for x86-64",
            LoadError::ProgramHeaders => "image program headers are out of bounds",
            LoadError::SegmentOutsideWindow => {
                "a segment would load outside the user window"
            }
            LoadError::MixedPermissions => {
                "writable and read-only segments share one 2 MiB page"
            }
            LoadError::OutOfMemory => "cannot allocate a page for a segment",
            LoadError::EntryOutsideCode => "entry point is not inside an executable segment",
        }
    }
}

fn u16_at(bytes: &[u8], offset: usize) -> Option<u16> {
    let slice = bytes.get(offset..offset + 2)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

fn u32_at(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset + 4)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn u64_at(bytes: &[u8], offset: usize) -> Option<u64> {
    let slice = bytes.get(offset..offset + 8)?;
    let mut value = [0u8; 8];
    value.copy_from_slice(slice);
    Some(u64::from_le_bytes(value))
}

/// What the loader produced.
///
/// The frames belong to the address space it was given, which frees them when the
/// process is destroyed; the loader does not hold them.
pub struct Loaded {
    pub entry: u64,
    pub segments: u64,
}

/// Loads `image` into the user window and returns where to enter it.
///
/// `poison` exists for one test: when set, each physical page is filled with 0xAA
/// before the loader writes the segments into it. A `.bss` that reads as zero
/// afterwards was zeroed by the loader rather than by luck.
pub fn load(
    image: &[u8],
    space: &mut AddressSpace,
    pid: u64,
    poison: bool,
) -> Result<Loaded, LoadError> {
    if image.len() < EI_NIDENT + 64 {
        return Err(LoadError::Truncated);
    }
    if image[0..4] != ELF_MAGIC {
        return Err(LoadError::Magic);
    }
    if image[4] != ELFCLASS64 {
        return Err(LoadError::Class);
    }
    if image[5] != ELFDATA2LSB {
        return Err(LoadError::Encoding);
    }
    if u16_at(image, E_TYPE) != Some(ET_EXEC) {
        return Err(LoadError::Type);
    }
    if u16_at(image, E_MACHINE) != Some(EM_X86_64) {
        return Err(LoadError::Machine);
    }

    let entry = u64_at(image, E_ENTRY).ok_or(LoadError::Truncated)?;
    let phoff = u64_at(image, E_PHOFF).ok_or(LoadError::Truncated)? as usize;
    let phentsize = u16_at(image, E_PHENTSIZE).ok_or(LoadError::Truncated)? as usize;
    let phnum = u16_at(image, E_PHNUM).ok_or(LoadError::Truncated)? as usize;

    if phentsize != PH_SIZE || phnum == 0 {
        return Err(LoadError::ProgramHeaders);
    }
    // The whole table has to be inside the image, computed without overflow.
    let table_end = phoff
        .checked_add(phnum.checked_mul(phentsize).ok_or(LoadError::ProgramHeaders)?)
        .ok_or(LoadError::ProgramHeaders)?;
    if table_end > image.len() {
        return Err(LoadError::ProgramHeaders);
    }

    // --- first pass: check every segment before mapping anything ------------
    //
    // Mapping as we go and checking afterwards would mean a rejected image leaves
    // half of the user window filled with its bytes. Validation is cheap; do it
    // first, then load.
    let mut segments = 0u64;
    let mut page_flags: [(u64, bool, bool); 2] = [(0, false, false); 2];

    for index in 0..phnum {
        let header = phoff + index * phentsize;
        if u32_at(image, header + P_TYPE) != Some(PT_LOAD) {
            continue;
        }
        let flags = u32_at(image, header + P_FLAGS).ok_or(LoadError::Truncated)?;
        let offset = u64_at(image, header + P_OFFSET).ok_or(LoadError::Truncated)?;
        let vaddr = u64_at(image, header + P_VADDR).ok_or(LoadError::Truncated)?;
        let filesz = u64_at(image, header + P_FILESZ).ok_or(LoadError::Truncated)?;
        let memsz = u64_at(image, header + P_MEMSZ).ok_or(LoadError::Truncated)?;

        if memsz == 0 {
            continue;
        }
        if filesz > memsz {
            return Err(LoadError::Truncated);
        }
        let file_end = offset.checked_add(filesz).ok_or(LoadError::Truncated)?;
        if file_end > image.len() as u64 {
            return Err(LoadError::Truncated);
        }

        // The destination must be inside the user window, with no wrap.
        let end = vaddr.checked_add(memsz).ok_or(LoadError::SegmentOutsideWindow)?;
        if vaddr < user::CODE_BASE || end > user::WINDOW_END {
            return Err(LoadError::SegmentOutsideWindow);
        }
        // The whole segment must live in one slot: a segment that straddled the
        // code and data slots would be one image's bytes in two pages with different
        // permissions (`specs/user-mode.md` U5).
        if paging::slot_base(vaddr) != paging::slot_base(end - 1) {
            return Err(LoadError::SegmentOutsideWindow);
        }
        // And that slot must be one of the two the window defines for images.
        let base = paging::slot_base(vaddr);
        if base != user::CODE_BASE && base != user::DATA_BASE {
            return Err(LoadError::SegmentOutsideWindow);
        }

        let writable = flags & PF_W != 0;
        let executable = flags & PF_X != 0;

        // Accumulate the permissions asked of each page, then check that they do
        // not conflict. A page cannot be both writable and executable here.
        let slot = if base == user::CODE_BASE { 0 } else { 1 };
        let (seen, was_writable, was_executable) = page_flags[slot];
        if seen == 0 {
            page_flags[slot] = (base, writable, executable);
        } else if was_writable != writable || was_executable != executable {
            return Err(LoadError::MixedPermissions);
        }

        segments += 1;
    }

    if segments == 0 {
        return Err(LoadError::ProgramHeaders);
    }

    // A code page is executable and not writable, by definition of the window; a
    // segment that asks otherwise is an image the window cannot represent.
    for (base, writable, executable) in page_flags {
        if base == 0 {
            continue;
        }
        if base == user::CODE_BASE && writable {
            return Err(LoadError::MixedPermissions);
        }
        if base == user::DATA_BASE && executable {
            return Err(LoadError::MixedPermissions);
        }
    }

    // The entry point has to land in the code page, or the first instruction the
    // CPU fetches is a page fault.
    if entry < user::CODE_BASE || entry >= user::DATA_BASE {
        return Err(LoadError::EntryOutsideCode);
    }

    // --- second pass: map and copy -----------------------------------------
    //
    // One 4 KiB frame per page the segment actually occupies. The pages past
    // `memsz` are not mapped at all: a program that reads past the end of its
    // `.bss` is reading memory it does not have, and a fault that says so is
    // better than a page of zeroes that hides the bug (`specs/cow.md` §6).
    for index in 0..phnum {
        let header = phoff + index * phentsize;
        if u32_at(image, header + P_TYPE) != Some(PT_LOAD) {
            continue;
        }
        let flags = u32_at(image, header + P_FLAGS).ok_or(LoadError::Truncated)?;
        let offset = u64_at(image, header + P_OFFSET).ok_or(LoadError::Truncated)? as usize;
        let vaddr = u64_at(image, header + P_VADDR).ok_or(LoadError::Truncated)?;
        let filesz = u64_at(image, header + P_FILESZ).ok_or(LoadError::Truncated)? as u64;
        let memsz = u64_at(image, header + P_MEMSZ).ok_or(LoadError::Truncated)? as u64;

        if memsz == 0 {
            continue;
        }
        let writable = flags & PF_W != 0;
        let executable = flags & PF_X != 0;

        let first = paging::page_base(vaddr);
        let last = paging::page_base(vaddr + memsz - 1);
        // One region per segment. The first pass has already proved the segment
        // lives inside one of the image's two slots and that every segment in a
        // slot asked for the same permissions, so the regions this creates can
        // never overlap (`specs/vma.md` V1, V13).
        let pages = ((last - first) / paging::PAGE_SIZE + 1) as u32;
        let region = space.add_region(first, pages, writable, executable, Kind::Image);
        let mut page = first;
        while page <= last {
            let Some(frame) = frame::alloc_zeroed() else {
                // Nothing is freed here on purpose. Every frame allocated so far is
                // already mapped in the address space, which frees the lot when the
                // caller destroys it after this error. Freeing them twice, once here
                // and once there, is a double free the allocator treats as a panic.
                return Err(LoadError::OutOfMemory);
            };

            // SAFETY: the frame was just allocated and the direct map covers it, so
            // writing its 4 KiB is writing memory nothing else owns.
            //
            // The poison is the whole page, and it is the only thing that happens
            // here: a poisoned page is not quietly zeroed afterwards, because then
            // the poison would prove nothing. Everything the image does not write is
            // set to zero by the `memsz - filesz` tail below, which is named
            // explicitly. If that tail were forgotten, a poisoned page would leave
            // 0xAA where the program's `.bss` should be, and the program says so.
            let destination = paging::phys_to_virt(frame);
            unsafe {
                if poison {
                    core::ptr::write_bytes(destination as *mut u8, 0xAA, paging::PAGE_SIZE as usize);
                }

                // The bytes of the file that land in this page, clipped at both ends.
                let page_end = page + paging::PAGE_SIZE;
                let copy_start = vaddr.max(page);
                let copy_end = (vaddr + filesz).min(page_end);
                if copy_end > copy_start {
                    core::ptr::copy_nonoverlapping(
                        image.as_ptr().add(offset + (copy_start - vaddr) as usize),
                        (destination + (copy_start - page)) as *mut u8,
                        (copy_end - copy_start) as usize,
                    );
                }

                // U6: `p_memsz - p_filesz` bytes must be zero. This is the `.bss`,
                // and it is the one part of the image that has no bytes in the file,
                // so it is also the one part that is easy to forget.
                let zero_start = (vaddr + filesz).max(page);
                let zero_end = (vaddr + memsz).min(page_end);
                if zero_end > zero_start {
                    core::ptr::write_bytes(
                        (destination + (zero_start - page)) as *mut u8,
                        0,
                        (zero_end - zero_start) as usize,
                    );
                }
            }

            let page_index = ((page - first) / paging::PAGE_SIZE) as usize;
            if !space.map_page(region, page_index, frame) {
                frame::release(frame);
                return Err(LoadError::OutOfMemory);
            }

            console::print("[ofs-kernel] sched: pid ");
            console::print_dec(pid);
            console::print(": page ");
            console::print_hex(page);
            console::print(" -> ");
            console::print_hex(frame);
            console::print(" ");
            console::print(if executable { "execute" } else { "write" });
            console::println("");

            page += paging::PAGE_SIZE;
        }
    }

    Ok(Loaded { entry, segments })
}
