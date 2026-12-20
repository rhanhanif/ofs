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
/// The image that execs, and the image it execs itself into.
pub const EXEC_IMAGE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/exec.elf"));
pub const EXEC_CHILD_IMAGE: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/exec-child.elf"));

/// Most arguments or environment entries a program may pass to `proc_exec`, and
/// the longest of each. Limits of the ABI, not of the kernel's buffer: the buffer
/// is sized from them (`specs/exec.md` E13).
pub const MAX_EXEC_ARGS: usize = 8;
pub const MAX_EXEC_STRING: usize = 64;

// --- Names -----------------------------------------------------------------
//
// `proc_exec` takes a path, and there is no filesystem to give a path a meaning
// yet. This table is the bootstrap exemption (D12): the names are compiled in,
// they cannot be created or removed, and the VFS replaces the lookup in P2
// without changing the ABI (`specs/exec.md` E11, §6).

/// One image a program may `exec` by name.
pub struct Image {
    pub name: &'static str,
    pub bytes: &'static [u8],
}

/// Every name `proc_exec` accepts.
pub const IMAGES: &[Image] = &[
    Image { name: "/init", bytes: INIT_IMAGE },
    Image { name: "/rogue", bytes: ROGUE_IMAGE },
    Image { name: "/fork", bytes: FORK_IMAGE },
    Image { name: "/exec", bytes: EXEC_IMAGE },
    Image { name: "/exec-child", bytes: EXEC_CHILD_IMAGE },
];

/// Looks a name up. `None` is `-ENOENT`, not a bug: a program asking for an image
/// that does not exist is a program finding out what the system has.
pub fn image_named(name: &[u8]) -> Option<&'static [u8]> {
    IMAGES
        .iter()
        .find(|image| image.name.as_bytes() == name)
        .map(|image| image.bytes)
}
