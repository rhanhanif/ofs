//! Per-process address spaces.
//!
//! An address space is the kernel's own tables with the low half replaced. That
//! sounds like a trick, and it is: the kernel runs from the top 2 GiB and reaches
//! everything else through the direct map, so every address space has to contain
//! the kernel exactly as the kernel's own tables do. Copying the top-level entries
//! and then giving the process its own low half means the kernel is present,
//! identical, in all of them, and loading `%cr3` anywhere in the kernel is legal.
//!
//! The alternative — a second set of kernel tables, per process — would mean the
//! kernel could only run in the address space it happened to be built for, and
//! every entry into the kernel would have to switch tables first.
//!
//! What the process sees is a **list of regions**: an ordered, non-overlapping set
//! of ranges, each with its own permissions, its own kind and one `Page` state per
//! page. The granularity is the whole reason a stack can be promised instead of
//! allocated: a program touches the few pages at the top of its stack, and 4 KiB
//! is the cost of the pages it actually uses (`specs/cow.md` §3, `specs/vma.md`).
//!
//! Requirements: `specs/vma.md` V1–V14; `specs/scheduler.md` S1–S6, S19;
//! `specs/higher-half.md`; `specs/cow.md` C1–C7, D1–D5.

use alloc::vec::Vec;

use crate::mem::frame;
use crate::mem::paging;
use crate::user;

/// The end of the address range one page directory covers: 1 GiB.
///
/// The low half of every space is one page-directory-pointer table; entry 0 names
/// a page directory whose 512 entries cover this much. A region must lie below it
/// (`specs/vma.md` §3.4).
pub const COVERED_END: u64 = 0x4000_0000;

/// Where `mmap` allocates: downwards from the top of the covered gigabyte, so an
/// anonymous mapping never collides with the image at 4 MiB or the stack below it
/// (`specs/vma.md` §3.4).
pub const MMAP_TOP: u64 = COVERED_END;

/// Pages in the stack a new process starts with: 2 MiB, promised rather than
/// allocated (`specs/cow.md` D1).
pub const STACK_PAGES: u32 = 512;

/// What one page of a region is.
///
/// The permissions are not stored per page: they belong to the region, because a
/// region is a range with one permission set (`specs/vma.md` V3). That is the
/// difference from the slot-shaped version of this file, where a page had to carry
/// its own copy of them.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Page {
    /// Nothing is mapped here and nothing is promised.
    Absent,
    /// No frame yet: the first access fills it with a zeroed frame.
    Promise,
    /// Present, and this space is the only one mapping it.
    Private,
    /// Present, but at least one other space maps the same frame, so the entry is
    /// read-only everywhere. A write to it copies if the region is writable and
    /// kills the process if it is not (`specs/cow.md` C3, C4).
    Shared,
}

/// Why a mapping or an unmapping was refused.
///
/// The two answers are different failures, and a caller acts on them differently:
/// `Invalid` is a call the program got wrong, `NoMemory` is a call that was right
/// and could not be served. The syscall layer turns them into `-EINVAL` and
/// `-ENOMEM` (`specs/vma.md` §3.5, §3.6).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MapError {
    /// An argument the kernel will not guess at: a length of zero, an unaligned
    /// address, a hint without `MAP_FIXED`, or a `munmap` of something that is not
    /// entirely mapped.
    Invalid,
    /// A well-formed range that cannot be served: no gap in the covered gigabyte
    /// large enough, or `MAP_FIXED` over somebody else's mapping.
    NoMemory,
}

/// One range of a process's memory.
pub struct Region {
    base: u64,
    pages: u32,
    write: bool,
    execute: bool,
    state: Vec<Page>,
}

impl Region {
    /// First address of the region.
    pub fn base(&self) -> u64 {
        self.base
    }

    /// One past the last address of the region.
    pub fn end(&self) -> u64 {
        self.base + self.pages as u64 * paging::PAGE_SIZE
    }

    /// Length in 4 KiB pages.
    pub fn pages(&self) -> u32 {
        self.pages
    }

    /// Whether the region allows writes.
    pub fn write(&self) -> bool {
        self.write
    }

}

/// One process's view of memory.
pub struct AddressSpace {
    /// Physical address of the top-level table, which is also what `%cr3` holds.
    pml4: u64,
    /// Physical address of the low half's page-directory-pointer table.
    pdpt: u64,
    /// Physical address of the page directory that covers the first gigabyte.
    pd: u64,
    /// The regions, sorted by `base` and never overlapping (`specs/vma.md` V1).
    regions: Vec<Region>,
}

impl AddressSpace {
    /// Builds a new address space with every kernel mapping in place and an empty
    /// user half.
    pub fn new() -> Option<Self> {
        let pml4 = frame::alloc_zeroed()?;
        let pdpt = match frame::alloc_zeroed() {
            Some(frame) => frame,
            None => {
                frame::free(pml4);
                return None;
            }
        };
        let pd = match frame::alloc_zeroed() {
            Some(frame) => frame,
            None => {
                frame::free(pdpt);
                frame::free(pml4);
                return None;
            }
        };

        let kernel = paging::kernel_pml4();

        // 1. Every kernel top-level entry, verbatim. This is what makes the
        //    direct map and the heap window reachable from this address space.
        for index in 0..512 {
            paging::table_set(pml4, index, paging::table_get(kernel, index));
        }

        // 2. The low half. The kernel keeps nothing down here any more, so the
        //    whole first gigabyte is the process's own: a fresh page-directory
        //    pointer table and a fresh page directory, both empty except for the
        //    link between them.
        paging::table_set(pml4, 0, pdpt | paging::ENTRY_TABLE);
        paging::table_set(pdpt, 0, pd | paging::ENTRY_TABLE);

        Some(Self {
            pml4,
            pdpt,
            pd,
            regions: Vec::new(),
        })
    }

    /// The entry flags for one page of `region`.
    fn entry_flags(&self, region: usize) -> u64 {
        let region = &self.regions[region];
        let mut flags = paging::ENTRY_USER;
        if region.write {
            flags |= paging::ENTRY_WRITABLE;
        }
        if !region.execute {
            // Executable is the exception, not the rule: everything is NX unless
            // the region asked to be code.
            flags |= paging::ENTRY_NX;
        }
        flags
    }

    /// The page table that holds `address`, allocating it on first use.
    ///
    /// A 2 MiB area with no pages has no page table, so a region that is only
    /// promised costs nothing until its first fill creates the table it goes into
    /// (`specs/cow.md` §3.1).
    fn table_for(&mut self, address: u64) -> Option<u64> {
        let index = paging::pd_index(address);
        let entry = paging::table_get(self.pd, index);
        if entry & paging::ENTRY_PRESENT != 0 {
            return Some(paging::entry_addr(entry));
        }
        let table = frame::alloc_zeroed()?;
        paging::table_set(self.pd, index, table | paging::ENTRY_TABLE);
        Some(table)
    }

    /// The page table that holds `address`, if one exists.
    fn existing_table(&self, address: u64) -> Option<u64> {
        let entry = paging::table_get(self.pd, paging::pd_index(address));
        if entry & paging::ENTRY_PRESENT == 0 {
            return None;
        }
        Some(paging::entry_addr(entry))
    }

    /// Frees the page table that holds `address` if every entry in it is gone.
    ///
    /// `munmap` calls this after it clears a range, so that a mapping and the
    /// unmapping of it leave the frame count where it started (`specs/vma.md` V7).
    fn free_table_if_empty(&mut self, address: u64) {
        let index = paging::pd_index(address);
        let entry = paging::table_get(self.pd, index);
        if entry & paging::ENTRY_PRESENT == 0 {
            return;
        }
        let table = paging::entry_addr(entry);
        for slot in 0..512 {
            if paging::table_get(table, slot) != 0 {
                return;
            }
        }
        frame::free(table);
        paging::table_set(self.pd, index, 0);
    }

    /// Writes the entry for one page, returning false when the table could not be
    /// allocated.
    fn install(&mut self, region: usize, page: usize, phys: u64, writable: bool) -> bool {
        let address = self.regions[region].base + page as u64 * paging::PAGE_SIZE;
        let Some(table) = self.table_for(address) else {
            return false;
        };
        let mut flags = self.entry_flags(region);
        if !writable {
            flags &= !paging::ENTRY_WRITABLE;
        }
        paging::table_set(
            table,
            paging::pt_index(address),
            paging::page_entry(phys, flags),
        );
        true
    }

    /// How many page tables this space holds: the top level, the low half's
    /// directory-pointer table, the directory that covers the gigabyte, and one per
    /// 2 MiB area that has a present page in it.
    ///
    /// This is what `munmap` gives back (`specs/vma.md` V7): a mapping of 512 MiB
    /// with a page in it is 256 tables, and removing it must leave the count where
    /// it was. A count only a destroyed space could be asked about would make "the
    /// emptied table was freed" a claim nothing could check.
    pub fn table_count(&self) -> u64 {
        let mut count = 3;
        for index in 0..512 {
            if paging::table_get(self.pd, index) & paging::ENTRY_PRESENT != 0 {
                count += 1;
            }
        }
        count
    }

    /// The regions of this space, sorted by base.
    pub fn regions(&self) -> &[Region] {
        &self.regions
    }

    /// The region that owns `address`, as an index into `regions()`.
    ///
    /// A binary search, because this runs on every page fault (`specs/vma.md` V2).
    pub fn region_for(&self, address: u64) -> Option<usize> {
        let mut low = 0usize;
        let mut high = self.regions.len();
        while low < high {
            let middle = (low + high) / 2;
            let region = &self.regions[middle];
            if address < region.base {
                high = middle;
            } else if address >= region.end() {
                low = middle + 1;
            } else {
                return Some(middle);
            }
        }
        None
    }

    /// Which region and page an address falls in, or `None` for an address the
    /// process does not own.
    ///
    /// An address outside every region is a wild pointer and not a promise
    /// (`specs/cow.md` P3, `specs/vma.md` V9).
    pub fn locate(&self, address: u64) -> Option<(usize, usize)> {
        let region = self.region_for(address)?;
        let page = ((address - self.regions[region].base) / paging::PAGE_SIZE) as usize;
        Some((region, page))
    }

    /// Adds a region, keeping the list sorted, and returns its index.
    ///
    /// # Panics
    ///
    /// If the range is empty, unaligned, outside the covered gigabyte, or overlaps
    /// a region that is already there. All three are kernel bugs, and the message
    /// carries the address (`specs/vma.md` V13).
    pub fn add_region(&mut self, base: u64, pages: u32, write: bool, execute: bool) -> usize {
        if pages == 0
            || base % paging::PAGE_SIZE != 0
            || base >= COVERED_END
            || base + pages as u64 * paging::PAGE_SIZE > COVERED_END
        {
            crate::panic::panic_now("a region was added outside the address space");
        }
        let end = base + pages as u64 * paging::PAGE_SIZE;
        let index = match self.regions.binary_search_by_key(&base, |region| region.base) {
            Ok(_) => crate::panic::panic_now("two regions start at the same address"),
            Err(index) => index,
        };
        if index > 0 && self.regions[index - 1].end() > base {
            crate::panic::panic_now("a region overlaps the one before it");
        }
        if index < self.regions.len() && self.regions[index].base < end {
            crate::panic::panic_now("a region overlaps the one after it");
        }
        let state = alloc::vec![Page::Absent; pages as usize];
        self.regions.insert(
            index,
            Region {
                base,
                pages,
                write,
                execute,
                state,
            },
        );
        index
    }

    /// Whether any region overlaps the half-open range `[base, end)`.
    fn overlaps(&self, base: u64, end: u64) -> bool {
        self.regions
            .iter()
            .any(|region| region.base < end && base < region.end())
    }

    /// The highest address below the top of the covered gigabyte where `len` bytes
    /// fit between the regions that are already there.
    ///
    /// The walk is stateless: it starts at the top every time and steps below every
    /// region in its way. Remembering where the last mapping ended would be a
    /// second copy of the answer, and a `munmap` in the middle would leave it
    /// pointing into a hole (`specs/vma.md` §3.5).
    ///
    /// Each step lowers `top` to the base of a region strictly below the last one,
    /// so the loop runs once per region at worst.
    fn place(&self, len: u64) -> Result<u64, MapError> {
        let mut top = MMAP_TOP;
        for region in self.regions.iter().rev() {
            if top < len {
                return Err(MapError::NoMemory);
            }
            let candidate = top - len;
            if candidate >= region.end() {
                return Ok(candidate);
            }
            top = region.base();
        }
        if top < len {
            return Err(MapError::NoMemory);
        }
        Ok(top - len)
    }

    /// Maps `len` bytes of anonymous memory, every page promised and none
    /// allocated, and returns the base it used.
    ///
    /// The rules are `specs/vma.md` §3.5: `len` rounds up, `hint` is only honoured
    /// with `MAP_FIXED`, and a `MAP_FIXED` over a mapping is refused rather than
    /// clobbering it.
    pub fn map_anonymous(
        &mut self,
        hint: u64,
        len: u64,
        write: bool,
        execute: bool,
        fixed: bool,
    ) -> Result<u64, MapError> {
        if len == 0 {
            return Err(MapError::Invalid);
        }
        let Some(len) = len.checked_add(paging::PAGE_SIZE - 1) else {
            return Err(MapError::Invalid);
        };
        let len = len & !(paging::PAGE_SIZE - 1);
        if len / paging::PAGE_SIZE > u32::MAX as u64 {
            return Err(MapError::NoMemory);
        }
        let pages = (len / paging::PAGE_SIZE) as u32;

        let base = if fixed {
            // A named address is a promise, so anything that cannot be honoured
            // exactly is refused: unaligned, outside the gigabyte, or already
            // mapped (`specs/vma.md` §3.5).
            if hint % paging::PAGE_SIZE != 0 || hint >= COVERED_END {
                return Err(MapError::NoMemory);
            }
            let Some(end) = hint.checked_add(len) else {
                return Err(MapError::NoMemory);
            };
            if end > COVERED_END || self.overlaps(hint, end) {
                return Err(MapError::NoMemory);
            }
            hint
        } else {
            // A hint without `MAP_FIXED` may be ignored, and a promise the kernel
            // cannot keep silently is not one it should make.
            if hint != 0 {
                return Err(MapError::Invalid);
            }
            self.place(len)?
        };

        // `add_region` re-checks the range, so a mis-computed `base` panics here
        // instead of corrupting the list (`specs/vma.md` V13).
        let region = self.add_region(base, pages, write, execute);
        for page in 0..pages as usize {
            self.promise_page(region, page);
        }
        Ok(base)
    }

    /// Takes `[address, address + len)` away from this space, releasing every frame
    /// and every page table the range was the last user of.
    ///
    /// The rules are `specs/vma.md` §3.6: the whole range must be mapped, and a
    /// range that covers part of a region splits or shortens it. Nothing is removed
    /// until the whole range is known to be mapped, because a half-done `munmap` is
    /// a leak the caller cannot see.
    pub fn unmap(&mut self, address: u64, len: u64) -> Result<(), MapError> {
        if address % paging::PAGE_SIZE != 0 || len == 0 {
            return Err(MapError::Invalid);
        }
        let Some(len) = len.checked_add(paging::PAGE_SIZE - 1) else {
            return Err(MapError::Invalid);
        };
        let len = len & !(paging::PAGE_SIZE - 1);
        let Some(end) = address.checked_add(len) else {
            return Err(MapError::Invalid);
        };
        if end > COVERED_END {
            return Err(MapError::Invalid);
        }

        // 1. Every page of the range must belong to a region. The walk jumps from
        //    one region end to the next, so it is one step per region the range
        //    touches, not one per page.
        let mut cursor = address;
        while cursor < end {
            let Some(region) = self.region_for(cursor) else {
                return Err(MapError::Invalid);
            };
            let next = self.regions[region].end();
            cursor = if next < end { next } else { end };
        }

        // 2. Clear the entries and give the frames back. The regions are still
        //    whole at this point, so `locate` is valid for every page.
        let mut cursor = address;
        while cursor < end {
            if let Some((region, page)) = self.locate(cursor) {
                self.clear_page(region, page);
            }
            cursor += paging::PAGE_SIZE;
        }

        // 3. Reshape the list: remove, shorten or split every region the range
        //    touched. Nothing is inserted before `index`, so the loop only has to
        //    skip the tail a split leaves behind.
        let mut index = 0;
        while index < self.regions.len() {
            let base = self.regions[index].base;
            let region_end = self.regions[index].end();
            if region_end <= address || base >= end {
                index += 1;
                continue;
            }
            let low = if base > address { base } else { address };
            let high = if region_end < end { region_end } else { end };
            let head_pages = ((low - base) / paging::PAGE_SIZE) as usize;
            let tail_pages = ((region_end - high) / paging::PAGE_SIZE) as usize;
            let region_pages = self.regions[index].pages as usize;
            if head_pages == 0 && tail_pages == 0 {
                self.regions.remove(index);
                continue;
            }
            if head_pages == 0 {
                // The range starts at the region's base: what is left moves up.
                self.regions[index]
                    .state
                    .drain(..region_pages - tail_pages);
                self.regions[index].base = high;
                self.regions[index].pages = tail_pages as u32;
                index += 1;
                continue;
            }
            if tail_pages == 0 {
                // The range ends at the region's end: shorten it from the tail.
                self.regions[index].pages = head_pages as u32;
                self.regions[index].state.truncate(head_pages);
                index += 1;
                continue;
            }
            // The range is in the middle: the head stays, the tail becomes a new
            // region with the same permissions. `rest` holds the removed pages
            // followed by the tail, so the tail starts `removed` pages in.
            let removed = region_pages - head_pages - tail_pages;
            let mut rest: Vec<Page> = self.regions[index].state.split_off(head_pages);
            let tail = rest.split_off(removed);
            let write = self.regions[index].write;
            let execute = self.regions[index].execute;
            self.regions[index].pages = head_pages as u32;
            self.regions.insert(
                index + 1,
                Region {
                    base: high,
                    pages: tail_pages as u32,
                    write,
                    execute,
                    state: tail,
                },
            );
            index += 2;
        }

        // 4. Free the page tables the range emptied. One check per 2 MiB area, not
        //    per page, so a 512 MiB `munmap` scans each table once (`V7`).
        let mut area = address & !(paging::PAGE_SIZE * 512 - 1);
        while area < end {
            self.free_table_if_empty(area);
            area += paging::PAGE_SIZE * 512;
        }
        Ok(())
    }

    /// Clears one page's entry and releases the frame it mapped.
    fn clear_page(&mut self, region: usize, page: usize) {
        let address = self.regions[region].base + page as u64 * paging::PAGE_SIZE;
        match self.regions[region].state[page] {
            Page::Absent | Page::Promise => {}
            Page::Private | Page::Shared => {
                if let Some(phys) = self.page_phys(region, page) {
                    frame::release(phys);
                }
            }
        }
        self.regions[region].state[page] = Page::Absent;
        if let Some(table) = self.existing_table(address) {
            paging::table_set(table, paging::pt_index(address), 0);
        }
    }

    /// Creates the stack region and promises every page of it.
    ///
    /// Returns the region index, or `None` when the region could not be recorded
    /// (which can only be the heap failing).
    pub fn promise_stack(&mut self) -> Option<usize> {
        let region = self.add_region(user::STACK_BASE, STACK_PAGES, true, false);
        for page in 0..self.regions[region].pages as usize {
            self.promise_page(region, page);
        }
        Some(region)
    }

    /// Maps `phys` at one page as the only frame there, with the region's
    /// permissions.
    ///
    /// The caller has just allocated the frame or made a private copy of a shared
    /// one, so this space owns it (`specs/cow.md` C4).
    pub fn map_page(&mut self, region: usize, page: usize, phys: u64) -> bool {
        self.check_page(region, page);
        if !matches!(self.regions[region].state[page], Page::Absent | Page::Promise) {
            crate::panic::panic_now("a page that already maps a frame was mapped again");
        }
        let writable = self.regions[region].write;
        if !self.install(region, page, phys, writable) {
            return false;
        }
        self.regions[region].state[page] = Page::Private;
        true
    }

    /// Records that one page will be a zeroed frame the first time it is touched.
    pub fn promise_page(&mut self, region: usize, page: usize) {
        self.check_page(region, page);
        if self.regions[region].state[page] != Page::Absent {
            crate::panic::panic_now("a page that was not empty was promised");
        }
        self.regions[region].state[page] = Page::Promise;
    }

    /// Maps `phys` at one page read-only, taking a reference to it, for `fork`.
    ///
    /// The entry is always read-only, because a frame two spaces can see is a
    /// frame neither may write (`specs/cow.md` C1, C3).
    pub fn share_page(&mut self, region: usize, page: usize, phys: u64) -> bool {
        self.check_page(region, page);
        if self.regions[region].state[page] != Page::Absent {
            crate::panic::panic_now("a page that was not empty was shared");
        }
        frame::retain(phys);
        if !self.install(region, page, phys, false) {
            frame::release(phys);
            return false;
        }
        self.regions[region].state[page] = Page::Shared;
        true
    }

    /// Makes one page of this space read-only and shared, returning its frame.
    ///
    /// `fork` does this to the parent as well as mapping the frame into the child:
    /// leaving the parent writable would be a frame two spaces can write, and the
    /// first write would silently reach the other side (`specs/cow.md` C3).
    pub fn unshare_page(&mut self, region: usize, page: usize) -> Option<u64> {
        self.check_page(region, page);
        if self.regions[region].state[page] != Page::Private {
            return None;
        }
        let phys = self.page_phys(region, page)?;
        if !self.install(region, page, phys, false) {
            return None;
        }
        self.regions[region].state[page] = Page::Shared;
        Some(phys)
    }

    /// Fills a promised page with a zeroed frame and returns its physical address.
    ///
    /// `None` means the page was not a promise or the machine is out of frames, and
    /// a caller that gets `None` must let the fault kill the process rather than
    /// resume an instruction that will fault again.
    pub fn fill_page(&mut self, region: usize, page: usize) -> Option<u64> {
        self.check_page(region, page);
        if self.regions[region].state[page] != Page::Promise {
            return None;
        }
        let frame = frame::alloc_zeroed()?;
        let writable = self.regions[region].write;
        if !self.install(region, page, frame, writable) {
            frame::release(frame);
            return None;
        }
        self.regions[region].state[page] = Page::Private;
        Some(frame)
    }

    /// Makes one page private and writable again, copying it if it is shared.
    ///
    /// Returns the frame the page now maps. `None` means the page is not shared
    /// (a write to it is not a copy-on-write fault), the region does not allow
    /// writes (the write is a permission violation, not a copy), or the machine is
    /// out of frames (`specs/cow.md` C4).
    pub fn copy_page(&mut self, region: usize, page: usize) -> Option<u64> {
        self.check_page(region, page);
        if self.regions[region].state[page] != Page::Shared {
            return None;
        }
        if !self.regions[region].write {
            // A shared page of a read-only region: a permission violation, not a
            // copy. This is what keeps a write to shared code from succeeding.
            return None;
        }
        let old = self.page_phys(region, page)?;
        let new = frame::alloc()?;
        // SAFETY: both frames are allocated and the direct map covers them, so the
        // copy reads the frame this page maps and writes one nothing else maps.
        unsafe {
            core::ptr::copy_nonoverlapping(
                paging::phys_to_virt(old) as *const u8,
                paging::phys_to_virt(new) as *mut u8,
                paging::PAGE_SIZE as usize,
            );
        }
        if !self.install(region, page, new, true) {
            frame::release(new);
            return None;
        }
        self.regions[region].state[page] = Page::Private;
        frame::release(old);
        Some(new)
    }

    /// What one page of a region is.
    pub fn page(&self, region: usize, page: usize) -> Page {
        self.check_page(region, page);
        self.regions[region].state[page]
    }

    /// The frame mapped at one page, if any.
    pub fn page_phys(&self, region: usize, page: usize) -> Option<u64> {
        self.check_page(region, page);
        match self.regions[region].state[page] {
            Page::Absent | Page::Promise => None,
            Page::Private | Page::Shared => {
                let address = self.regions[region].base + page as u64 * paging::PAGE_SIZE;
                let table = self.existing_table(address)?;
                Some(paging::entry_addr(paging::table_get(
                    table,
                    paging::pt_index(address),
                )))
            }
        }
    }

    /// Panics if `region`/`page` is not a page of this space.
    fn check_page(&self, region: usize, page: usize) {
        if region >= self.regions.len() || page >= self.regions[region].pages as usize {
            crate::panic::panic_now("a page outside every region was addressed");
        }
    }

    /// Gives a second name to this address space's pages, for `fork`.
    ///
    /// Nothing is copied. Every present page is mapped in the copy read-only and
    /// gains a reference; a promised page is copied as a promise, so neither side
    /// pays for a page neither has touched (`specs/cow.md` C1, C2, D3).
    ///
    /// The parent's entries lose their writable bit in the same pass (`C3`). On
    /// failure every reference taken so far is dropped by `destroy`, so a fork that
    /// cannot be completed leaves no frame behind.
    pub fn clone_space(&mut self) -> Option<Self> {
        let mut copy = Self::new()?;

        for region in 0..self.regions.len() {
            let (base, pages, write, execute) = {
                let region = &self.regions[region];
                (region.base, region.pages, region.write, region.execute)
            };
            let child = copy.add_region(base, pages, write, execute);
            for page in 0..pages as usize {
                match self.regions[region].state[page] {
                    Page::Absent => {}
                    Page::Promise => copy.regions[child].state[page] = Page::Promise,
                    Page::Private => {
                        let Some(phys) = self.page_phys(region, page) else {
                            copy.destroy();
                            return None;
                        };
                        if !copy.share_page(child, page, phys) {
                            copy.destroy();
                            return None;
                        }
                        let Some(unshared) = self.unshare_page(region, page) else {
                            copy.destroy();
                            return None;
                        };
                        debug_assert_eq!(unshared, phys);
                    }
                    Page::Shared => {
                        let Some(phys) = self.page_phys(region, page) else {
                            copy.destroy();
                            return None;
                        };
                        if !copy.share_page(child, page, phys) {
                            copy.destroy();
                            return None;
                        }
                    }
                }
            }
        }

        Some(copy)
    }

    /// Loads this address space, flushing the TLB.
    pub fn activate(&self) {
        // SAFETY: every kernel mapping is present in this space, so the code and
        // stack that perform the switch stay valid across it.
        unsafe { paging::load_cr3(self.pml4) };
    }

    pub fn cr3(&self) -> u64 {
        self.pml4
    }

    /// Drops this space's reference to every frame it maps, then its tables.
    ///
    /// A frame that another space still maps is not freed; the last space to drop
    /// it is the one that returns it to the allocator (`specs/cow.md` C5).
    pub fn destroy(self) {
        for region in 0..self.regions.len() {
            for page in 0..self.regions[region].pages as usize {
                match self.regions[region].state[page] {
                    Page::Absent | Page::Promise => {}
                    Page::Private | Page::Shared => {
                        if let Some(phys) = self.page_phys(region, page) {
                            frame::release(phys);
                        }
                    }
                }
            }
        }
        for index in 0..512 {
            let entry = paging::table_get(self.pd, index);
            if entry & paging::ENTRY_PRESENT != 0 {
                frame::free(paging::entry_addr(entry));
            }
        }
        frame::free(self.pd);
        frame::free(self.pdpt);
        frame::free(self.pml4);
    }
}
