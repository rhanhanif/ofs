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
//! The user window is three 2 MiB *slots*, each of which is a page table of 512
//! four-KiB pages rather than one huge page. The granularity is the whole reason a
//! stack can be promised instead of allocated: a program touches the few pages at
//! the top of its stack, and 4 KiB is the cost of the pages it actually uses
//! (`specs/cow.md` §3).
//!
//! Requirements: `specs/scheduler.md` S1–S6, S19; `specs/higher-half.md`;
//! `specs/cow.md` C1–C7, D1–D5.

use crate::mem::frame;
use crate::mem::paging;
use crate::user;

/// How many pages the user window has: code, data, stack.
pub const WINDOW_SLOTS: usize = 3;

/// The window, by slot.
pub const WINDOW: [u64; WINDOW_SLOTS] = [user::CODE_BASE, user::DATA_BASE, user::STACK_BASE];

/// Pages in one slot: 2 MiB of 4 KiB pages.
pub const SLOT_PAGES: usize = 512;

/// The name a log line gives a slot, because "slot 2" is not what a reader is
/// looking for when a fork says what it shared.
pub fn slot_name(slot: usize) -> &'static str {
    match slot {
        0 => "code",
        1 => "data",
        _ => "stack",
    }
}

/// The page-table frames an address space owns, before any slot has a table.
pub const TABLE_SLOTS: usize = 3;

/// What one page of the window is.
///
/// The permissions are recorded rather than read back from the entry because a
/// promised page has no entry, and because a shared page's entry says "read-only"
/// when what the kernel has to decide is whether a write should copy it or kill
/// the process. Deriving "code is executable" from the slot index would work for
/// today's three fixed windows and break the moment anything else is mapped in one.
#[derive(Clone, Copy)]
pub enum Page {
    /// Nothing is mapped here and nothing is promised.
    Absent,
    /// No frame yet: these are the permissions the frame will have when the first
    /// access fills it (`specs/cow.md` D1).
    Promise { writable: bool, executable: bool },
    /// Present, and this space is the only one mapping it.
    Private { writable: bool, executable: bool },
    /// Present, but at least one other space maps the same frame, so the entry is
    /// read-only everywhere. `writable` is what a private copy would be: a write
    /// to a shared code page is still a fault the process does not survive
    /// (`specs/cow.md` C3, C4).
    Shared { writable: bool, executable: bool },
}

/// One process's view of memory.
pub struct AddressSpace {
    /// Physical address of the top-level table, which is also what `%cr3` holds.
    pml4: u64,
    /// Physical addresses of the tables this space allocated, so they can be
    /// returned.
    tables: [u64; TABLE_SLOTS],
    /// The page table of each window slot, or 0 when the slot has no pages at all.
    slot_tables: [u64; WINDOW_SLOTS],
    /// What each page of each slot is.
    pages: [[Page; SLOT_PAGES]; WINDOW_SLOTS],
}

impl AddressSpace {
    /// Builds a new address space with every kernel mapping in place and an empty
    /// user window.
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
        //    whole first GiB is the process's own: a fresh page-directory-pointer
        //    table and a fresh page directory, both empty except for the link
        //    between them. Before the move to the higher half this step copied the
        //    kernel's own low tables, because the user window and the identity map
        //    used to share a page directory; there is no identity map to share now.
        paging::table_set(pml4, 0, pdpt | paging::ENTRY_TABLE);
        paging::table_set(pdpt, 0, pd | paging::ENTRY_TABLE);

        Some(Self {
            pml4,
            tables: [pml4, pdpt, pd],
            slot_tables: [0; WINDOW_SLOTS],
            pages: [[Page::Absent; SLOT_PAGES]; WINDOW_SLOTS],
        })
    }

    /// Physical address of the page directory that holds this space's window.
    fn pd(&self) -> u64 {
        self.tables[2]
    }

    /// The page-table entry flags for one page.
    fn entry_flags(writable: bool, executable: bool) -> u64 {
        let mut flags = paging::ENTRY_USER;
        if writable {
            flags |= paging::ENTRY_WRITABLE;
        }
        if !executable {
            // Executable is the exception, not the rule: everything is NX unless
            // a segment asked to be code.
            flags |= paging::ENTRY_NX;
        }
        flags
    }

    /// Returns the page table of `slot`, allocating it on first use.
    ///
    /// A slot with no pages has no table, so a slot that is only promised costs
    /// nothing until the first fill creates the table it goes into.
    fn table_for(&mut self, slot: usize) -> Option<u64> {
        assert!(slot < WINDOW_SLOTS, "window slot out of range");
        if self.slot_tables[slot] != 0 {
            return Some(self.slot_tables[slot]);
        }
        let table = frame::alloc_zeroed()?;
        // The page directory entry becomes a pointer to a table, not a 2 MiB leaf:
        // the 512 entries below it are the pages of the slot.
        paging::table_set(
            self.pd(),
            paging::pd_index(WINDOW[slot]),
            table | paging::ENTRY_TABLE,
        );
        self.slot_tables[slot] = table;
        Some(table)
    }

    /// Writes the entry for one page, returning false when the slot's table could
    /// not be allocated.
    fn install(
        &mut self,
        slot: usize,
        index: usize,
        phys: u64,
        writable: bool,
        executable: bool,
    ) -> bool {
        assert!(index < SLOT_PAGES, "window page out of range");
        let Some(table) = self.table_for(slot) else {
            return false;
        };
        paging::table_set(
            table,
            index,
            paging::page_entry(phys, Self::entry_flags(writable, executable)),
        );
        true
    }

    /// Maps `phys` at one page as the only frame there, with these permissions.
    ///
    /// The caller has just allocated the frame or made a private copy of a shared
    /// one, so this space owns it (`specs/cow.md` C4).
    pub fn map_page(
        &mut self,
        slot: usize,
        index: usize,
        phys: u64,
        writable: bool,
        executable: bool,
    ) -> bool {
        assert!(
            matches!(self.pages[slot][index], Page::Absent | Page::Promise { .. }),
            "window page {slot}/{index} already maps a frame"
        );
        if !self.install(slot, index, phys, writable, executable) {
            return false;
        }
        self.pages[slot][index] = Page::Private {
            writable,
            executable,
        };
        true
    }

    /// Records that one page will be a zeroed frame the first time it is touched.
    pub fn promise_page(&mut self, slot: usize, index: usize, writable: bool, executable: bool) {
        assert!(
            matches!(self.pages[slot][index], Page::Absent),
            "window page {slot}/{index} is not empty"
        );
        self.pages[slot][index] = Page::Promise {
            writable,
            executable,
        };
    }

    /// Maps `phys` at one page read-only, taking a reference to it.
    ///
    /// `writable` is what the page would be if a write made a private copy; the
    /// entry itself is always read-only, because a frame two spaces can see is a
    /// frame neither may write (`specs/cow.md` C1, C3).
    pub fn share_page(
        &mut self,
        slot: usize,
        index: usize,
        phys: u64,
        writable: bool,
        executable: bool,
    ) -> bool {
        assert!(
            matches!(self.pages[slot][index], Page::Absent),
            "window page {slot}/{index} is not empty"
        );
        frame::retain(phys);
        if !self.install(slot, index, phys, false, executable) {
            frame::release(phys);
            return false;
        }
        self.pages[slot][index] = Page::Shared {
            writable,
            executable,
        };
        true
    }

    /// Makes one page of this space read-only and shared, returning its frame.
    ///
    /// `fork` does this to the parent as well as mapping the frame into the child:
    /// leaving the parent writable would be a frame two spaces can write, and the
    /// first write would silently reach the other side (`specs/cow.md` C3).
    pub fn unshare_page(&mut self, slot: usize, index: usize) -> Option<u64> {
        let Page::Private {
            writable,
            executable,
        } = self.pages[slot][index]
        else {
            return None;
        };
        let phys = self.page_phys(slot, index)?;
        self.install(slot, index, phys, false, executable);
        self.pages[slot][index] = Page::Shared { writable, executable };
        Some(phys)
    }

    /// Fills a promised page with a zeroed frame and returns its physical address.
    ///
    /// `None` means the page was not a promise or the machine is out of frames, and
    /// a caller that gets `None` must let the fault kill the process rather than
    /// resume an instruction that will fault again.
    pub fn fill_page(&mut self, slot: usize, index: usize) -> Option<u64> {
        let Page::Promise {
            writable,
            executable,
        } = self.pages[slot][index]
        else {
            return None;
        };
        let frame = frame::alloc_zeroed()?;
        if !self.install(slot, index, frame, writable, executable) {
            frame::release(frame);
            return None;
        }
        self.pages[slot][index] = Page::Private {
            writable,
            executable,
        };
        Some(frame)
    }

    /// Makes one page private and writable again, copying it if it is shared.
    ///
    /// Returns the frame the page now maps. `None` means the page is not shared
    /// (a write to it is not a copy-on-write fault) or the machine is out of
    /// frames (`specs/cow.md` C4).
    pub fn copy_page(&mut self, slot: usize, index: usize) -> Option<u64> {
        let Page::Shared {
            writable,
            executable,
        } = self.pages[slot][index]
        else {
            return None;
        };
        if !writable {
            // A shared code page: the write is a permission violation, not a copy.
            return None;
        }
        let old = self.page_phys(slot, index)?;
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
        if !self.install(slot, index, new, writable, executable) {
            frame::release(new);
            return None;
        }
        self.pages[slot][index] = Page::Private {
            writable,
            executable,
        };
        frame::release(old);
        Some(new)
    }

    /// What one page of the window is.
    pub fn page(&self, slot: usize, index: usize) -> Page {
        self.pages[slot][index]
    }

    /// The frame mapped at one page, if any.
    pub fn page_phys(&self, slot: usize, index: usize) -> Option<u64> {
        match self.pages[slot][index] {
            Page::Absent | Page::Promise { .. } => None,
            Page::Private { .. } | Page::Shared { .. } => {
                let table = self.slot_tables[slot];
                Some(paging::entry_addr(paging::table_get(table, index)))
            }
        }
    }

    /// Which slot and page an address falls in, or `None` for an address outside
    /// the window.
    ///
    /// The window is three fixed slots that all belong to the process, so an
    /// address outside them is a wild pointer and not a promise
    /// (`specs/cow.md` P3).
    pub fn locate(address: u64) -> Option<(usize, usize)> {
        let slot = WINDOW
            .iter()
            .position(|base| address >= *base && address < *base + frame::HUGE_PAGE_SIZE)?;
        let index = ((address - WINDOW[slot]) / paging::PAGE_SIZE) as usize;
        Some((slot, index))
    }

    /// Gives a second name to this address space's pages, for `fork`.
    ///
    /// Nothing is copied. Every present page is mapped in the copy read-only and
    /// gains a reference; a promised page is copied as a promise, so neither side
    /// pays for a page neither has touched (`specs/cow.md` C1, C2, D3).
    ///
    /// The parent's entries lose their writable bit in the same pass
    /// (`C3`). On failure every reference taken so far is dropped by `destroy`, so
    /// a fork that cannot be completed leaves no frame behind.
    pub fn clone_space(&mut self) -> Option<Self> {
        let mut copy = Self::new()?;

        for slot in 0..WINDOW_SLOTS {
            for index in 0..SLOT_PAGES {
                match self.pages[slot][index] {
                    Page::Absent => {}
                    Page::Promise {
                        writable,
                        executable,
                    } => copy.promise_page(slot, index, writable, executable),
                    Page::Private {
                        writable,
                        executable,
                    } => {
                        let Some(phys) = self.page_phys(slot, index) else {
                            copy.destroy();
                            return None;
                        };
                        if !copy.share_page(slot, index, phys, writable, executable) {
                            copy.destroy();
                            return None;
                        }
                        let Some(unshared) = self.unshare_page(slot, index) else {
                            copy.destroy();
                            return None;
                        };
                        debug_assert_eq!(unshared, phys);
                    }
                    Page::Shared {
                        writable,
                        executable,
                    } => {
                        let Some(phys) = self.page_phys(slot, index) else {
                            copy.destroy();
                            return None;
                        };
                        if !copy.share_page(slot, index, phys, writable, executable) {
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
        for slot in 0..WINDOW_SLOTS {
            for index in 0..SLOT_PAGES {
                match self.pages[slot][index] {
                    Page::Absent | Page::Promise { .. } => {}
                    Page::Private { .. } | Page::Shared { .. } => {
                        if let Some(phys) = self.page_phys(slot, index) {
                            frame::release(phys);
                        }
                    }
                }
            }
            if self.slot_tables[slot] != 0 {
                frame::free(self.slot_tables[slot]);
            }
        }
        for table in self.tables {
            frame::free(table);
        }
    }
}
