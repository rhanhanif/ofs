//! Per-process address spaces.
//!
//! An address space is the kernel's own tables with one page directory replaced.
//! That sounds like a trick, and it is: the kernel runs from an identity map and
//! reaches everything else through the direct map, so every address space has to
//! contain the kernel exactly as the kernel's own tables do. Copying the top-level
//! entries and then giving the process a private page directory for the user
//! window means the kernel is present, identical, in all of them, and loading
//! `%cr3` anywhere in the kernel is legal.
//!
//! The alternative — a second set of kernel tables, per process — would mean the
//! kernel could only run in the address space it happened to be built for, and
//! every entry into the kernel would have to switch tables first.
//!
//! Requirements: `specs/scheduler.md` S1–S6, S19.

use crate::mem::frame;
use crate::mem::paging;
use crate::user;

/// How many 2 MiB pages the user window has: code, data, stack.
pub const WINDOW_SLOTS: usize = 3;

/// The window, by slot.
pub const WINDOW: [u64; WINDOW_SLOTS] = [user::CODE_BASE, user::DATA_BASE, user::STACK_BASE];

/// The page-table frames an address space owns.
const TABLE_SLOTS: usize = 3;

/// One process's view of memory.
pub struct AddressSpace {
    /// Physical address of the top-level table, which is also what `%cr3` holds.
    pml4: u64,
    /// Physical addresses of the tables this space allocated, so they can be
    /// returned.
    tables: [u64; TABLE_SLOTS],
    /// Physical frame behind each window slot, `None` if the slot is unused.
    pub window: [Option<u64>; WINDOW_SLOTS],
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

        // 2. The page-directory-pointer table that covers the first GiB, which is
        //    where both the identity map and the user window live (S2).
        let kernel_pdpt = paging::entry_address(paging::table_get(kernel, 0));
        for index in 0..512 {
            paging::table_set(pdpt, index, paging::table_get(kernel_pdpt, index));
        }
        paging::table_set(pml4, 0, pdpt | paging::ENTRY_TABLE);

        // 3. The page directory that holds the user window. This is the one table
        //    that is not shared: from here on, this process's window is its own.
        let kernel_pd = paging::entry_address(paging::table_get(kernel_pdpt, 0));
        for index in 0..512 {
            paging::table_set(pd, index, paging::table_get(kernel_pd, index));
        }
        paging::table_set(pdpt, 0, pd | paging::ENTRY_TABLE);

        // 4. An empty window. The kernel's own tables map the window too, because
        //    that is how the first slice worked; copying them would hand every
        //    process the same pages, which is exactly S3.
        for base in WINDOW {
            paging::table_set(pd, paging::pd_index(base), 0);
        }

        Some(Self {
            pml4,
            tables: [pml4, pdpt, pd],
            window: [None; WINDOW_SLOTS],
        })
    }

    /// Physical address of the page directory that holds this space's window.
    fn pd(&self) -> u64 {
        self.tables[2]
    }

    /// Maps `phys` at window slot `slot`, with the permissions the image asked for.
    ///
    /// The slot must be empty: mapping over a live page would leak the frame and
    /// silently change what a running program sees.
    pub fn map_window(&mut self, slot: usize, phys: u64, writable: bool, executable: bool) {
        assert!(slot < WINDOW_SLOTS, "window slot out of range");
        assert!(
            self.window[slot].is_none(),
            "window slot {slot} is already mapped"
        );

        let mut flags = paging::ENTRY_USER;
        if writable {
            flags |= paging::ENTRY_WRITABLE;
        }
        if !executable {
            // Executable is the exception, not the rule: everything is NX unless
            // a segment asked to be code.
            const ENTRY_NX: u64 = 1 << 63;
            flags |= ENTRY_NX;
        }
        paging::table_set(
            self.pd(),
            paging::pd_index(WINDOW[slot]),
            paging::huge_entry(phys, flags),
        );
        self.window[slot] = Some(phys);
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

    /// Returns every frame this space owns.
    pub fn destroy(self) {
        for frame in self.window.into_iter().flatten() {
            frame::free_huge(frame);
        }
        for table in self.tables {
            frame::free(table);
        }
    }
}
