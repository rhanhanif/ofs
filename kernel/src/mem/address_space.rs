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

/// Where a region's pages come from.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Filled by the ELF loader from a segment.
    Image,
    /// The stack: promised, zeroed on first touch.
    Stack,
    /// `mmap` with `MAP_ANONYMOUS`: promised, zeroed on first touch.
    Anonymous,
}

/// One range of a process's memory.
pub struct Region {
    base: u64,
    pages: u32,
    write: bool,
    execute: bool,
    kind: Kind,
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

    /// Whether the region allows instruction fetch.
    pub fn execute(&self) -> bool {
        self.execute
    }

    /// Where the pages come from.
    pub fn kind(&self) -> Kind {
        self.kind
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
    /// The address the next kernel-chosen `mmap` will end at.
    mmap_top: u64,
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
            mmap_top: MMAP_TOP,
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
    pub fn add_region(
        &mut self,
        base: u64,
        pages: u32,
        write: bool,
        execute: bool,
        kind: Kind,
    ) -> usize {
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
                kind,
                state,
            },
        );
        index
    }

    /// Creates the stack region and promises every page of it.
    ///
    /// Returns the region index, or `None` when the region could not be recorded
    /// (which can only be the heap failing).
    pub fn promise_stack(&mut self) -> Option<usize> {
        let region = self.add_region(user::STACK_BASE, STACK_PAGES, true, false, Kind::Stack);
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
        copy.mmap_top = self.mmap_top;

        for region in 0..self.regions.len() {
            let (base, pages, write, execute, kind) = {
                let region = &self.regions[region];
                (region.base, region.pages, region.write, region.execute, region.kind)
            };
            let child = copy.add_region(base, pages, write, execute, kind);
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
