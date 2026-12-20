//! The user window, the images that run in it, and the ELF loader.
//!
//! What a user program may name, and where its bytes go. The transition itself —
//! entering ring 3, taking interrupts there, and coming back — is the scheduler's
//! (`crate::sched`), because with more than one process the transition and the
//! switch are the same operation.
//!
//! Requirements: `specs/user-mode.md`, `specs/scheduler.md`.

pub mod elf;

// --- The user window -------------------------------------------------------
//
// The same addresses in every process; what differs is the physical memory they
// reach. That is the whole mechanism of isolation, and it is why the loader takes
// an address space rather than writing into "the" page tables.

/// Where the image's executable segment is loaded. 2 MiB aligned, so it is exactly
/// one page-table entry.
pub const CODE_BASE: u64 = 0x0040_0000;
/// Where writable segments are loaded. A different 2 MiB page, because one page
/// cannot be both writable and read-only.
pub const DATA_BASE: u64 = 0x0060_0000;
/// The task's stack.
pub const STACK_BASE: u64 = 0x0080_0000;
pub const STACK_TOP: u64 = 0x00A0_0000;
/// One past the last address in the window. Segments must end below it.
pub const WINDOW_END: u64 = STACK_TOP;
/// Highest address a user pointer may name.
pub const LIMIT: u64 = 0x0000_8000_0000_0000;

/// The image the self test runs as several processes.
pub const INIT_IMAGE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/init.elf"));
/// The image that does something ring 3 may not do.
pub const ROGUE_IMAGE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/rogue.elf"));
/// The image that forks, waits for its child, and checks what it can see.
pub const FORK_IMAGE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/fork.elf"));
