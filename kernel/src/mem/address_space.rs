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
//! Requirements: `specs/scheduler.md` S1–S6, S19; `specs/higher-half.md`.

use crate::mem::frame;
use crate::mem::paging;
use crate::user;

/// How many 2 MiB pages the user window has: code, data, stack.
pub const WINDOW_SLOTS: usize = 3;

/// The window, by slot.
pub const WINDOW: [u64; WINDOW_SLOTS] = [user::CODE_BASE, user::DATA_BASE, user::STACK_BASE];

/// The page-table frames an address space owns.
const TABLE_SLOTS: usize = 3;

/// One mapped window slot: the frame that backs it and the permissions it was
/// given.
///
/// The permissions are recorded rather than recomputed because a copy has to
/// reproduce them. Deriving "code is executable" from the slot index would work
/// for today's three fixed windows and break the moment anything else is mapped
/// in one.
#[derive(Clone, Copy)]
pub struct WindowFrame {
    pub phys: u64,
    pub writable: bool,
    pub executable: bool,
}

/// One process's view of memory.
pub struct AddressSpace {
    /// Physical address of the top-level table, which is also what `%cr3` holds.
    pml4: u64,
    /// Physical addresses of the tables this space allocated, so they can be
    /// returned.
    tables: [u64; TABLE_SLOTS],
    /// The frame behind each window slot, `None` if the slot is unused.
    pub window: [Option<WindowFrame>; WINDOW_SLOTS],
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
        self.window[slot] = Some(WindowFrame {
            phys,
            writable,
            executable,
        });
    }

    /// Copies this address space, frame by frame, for `fork`.
    ///
    /// The copy is eager: every mapped window page gets a new frame and its
    /// contents are reproduced byte for byte. That is more work than a
    /// copy-on-write map and it is what makes the isolation claim true at the
    /// moment of the copy instead of at the first fault
    /// (`specs/process-lifecycle.md` L2, L3). COW is a later slice with its own
    /// spec, because it needs a fault handler that can tell a COW fault from a
    /// program's bad pointer.
    ///
    /// On failure everything already allocated is freed before returning `None`,
    /// so a fork that cannot be completed leaves no frame behind (L7).
    pub fn clone_space(&self) -> Option<Self> {
        let mut copy = Self::new()?;

        for slot in 0..WINDOW_SLOTS {
            let Some(source) = self.window[slot] else {
                continue;
            };
            let Some(frame) = frame::alloc_huge() else {
                copy.destroy();
                return None;
            };

            // SAFETY: `source.phys` belongs to the address space being copied and
            // `frame` was just taken from the allocator, so neither is in use by
            // anything else, and the direct map covers both for the whole 2 MiB.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    paging::phys_to_virt(source.phys) as *const u8,
                    paging::phys_to_virt(frame) as *mut u8,
                    frame::HUGE_PAGE_SIZE as usize,
                );
            }

            copy.map_window(slot, frame, source.writable, source.executable);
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

    /// Returns every frame this space owns.
    pub fn destroy(self) {
        for frame in self.window.into_iter().flatten() {
            frame::free_huge(frame.phys);
        }
        for table in self.tables {
            frame::free(table);
        }
    }
}
