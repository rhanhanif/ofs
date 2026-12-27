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
/// The shell: prompt, line editing, and three commands.
pub const SH_IMAGE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/sh.elf"));
/// The pipe test: two processes, one ring, and the end of the file between them.
pub const PIPE_IMAGE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/pipe.elf"));
/// A program that asks for one character and reports it.
pub const READER_IMAGE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/ttyread.elf"));
/// The image that exercises the filesystem calls.
pub const FS_IMAGE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/fs.elf"));
/// The image whose thread faults, and whose process is what dies.
pub const THREADFAULT_IMAGE: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/threadfault.elf"));
/// The image that runs four contexts in one address space. Not in [`IMAGES`]: it is
/// run by the kernel's own test, not reached by name, the same as the shell and the
/// pipe test.
pub const THREAD_IMAGE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/thread.elf"));
/// The image that forks and finds out which pages two processes really share. Not
/// in [`IMAGES`], for the same reason as the thread and pipe tests: the kernel's
/// own test runs it.
pub const COW_IMAGE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/cow.elf"));
/// A program that reads a page inside a slot that no segment covers, and must die
/// doing it. Also not in [`IMAGES`]: it is a fault, not something to run by name.
pub const PAGEGAP_IMAGE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/pagegap.elf"));
/// A program that reads an address outside every slot, and must die doing it.
pub const PAGEOUTSIDE_IMAGE: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/pageoutside.elf"));
/// The image that writes into one pipe from four contexts at once. Not in
/// [`IMAGES`]: the kernel's own test runs it, and its number is the lock's
/// evidence (`specs/smp.md` §5).
pub const SMP_IMAGE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/smp.elf"));
/// The image that runs the whole lifecycle in a loop, until its clock says the
/// target has passed. Not in [`IMAGES`]: the kernel's own test runs it, and the only
/// name it needs in the namespace is the one its children exec into
/// (`specs/resilience.md` R11).
pub const STRESS_IMAGE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/stress.elf"));
/// What a stress child becomes when it execs: silent, and immediate.
pub const STRESSCHILD_IMAGE: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/stresschild.elf"));
/// The program that maps, unmaps and forks, and the child it becomes. The child is
/// in [`IMAGES`] because `exec` resolves through the namespace; the parent is not,
/// because the kernel's own test creates it (`specs/vma.md` §5).
pub const VM_IMAGE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/vm.elf"));
pub const VMCHILD_IMAGE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/vmchild.elf"));
/// The Linux ABI test, created directly with the `LINUX` personality. Not in [`IMAGES`]:
/// the kernel's own test runs it, and its syscalls are Linux's numbers.
pub const LINUX_IMAGE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/linux.elf"));

/// How long the stress image was built to run, in seconds.
///
/// The same number the assembler was given: `build.rs` reads
/// `OFS_STRESS_SECONDS` once and passes it both ways, so a log that says one second
/// is a log about a one-second build (`specs/resilience.md` R13).
pub fn stress_seconds() -> u64 {
    env!("OFS_STRESS_SECONDS")
        .parse::<u64>()
        .expect("build.rs always emits a decimal number")
}

/// Most arguments or environment entries a program may pass to `proc_exec`, and
/// the longest of each. Limits of the ABI, not of the kernel's buffer: the buffer
/// is sized from them (`specs/exec.md` E13).
pub const MAX_EXEC_ARGS: usize = 8;
pub const MAX_EXEC_STRING: usize = 64;

// --- Names -----------------------------------------------------------------
//
// The images the kernel carries, and the names the filesystem is seeded with.
// `proc_exec` resolves a path through the namespace rather than through this table
// (`specs/ramfs.md` F19); what makes the bytes an image is that the seed set marks
// them executable, and what makes them immutable is that they are a slice of the
// kernel image. The bootstrap exemption (D12) is now only about where the first
// bytes come from: the VFS in P2 changes the storage, not this list.

/// One image a program may `exec` by name.
pub struct Image {
    pub name: &'static str,
    pub bytes: &'static [u8],
}

/// Every image the filesystem is seeded with. `proc_exec` resolves a path through
/// the namespace, not through this table (`specs/ramfs.md` F19).
///
/// The names are bare because that is what the namespace stores: a path may carry
/// one leading `/`, and the lookup strips it (`specs/ramfs.md` F2), so `/init` and
/// `init` name the same entry without the entry having to be spelled both ways.
pub const IMAGES: &[Image] = &[
    Image { name: "init", bytes: INIT_IMAGE },
    Image { name: "rogue", bytes: ROGUE_IMAGE },
    Image { name: "fork", bytes: FORK_IMAGE },
    Image { name: "exec", bytes: EXEC_IMAGE },
    Image { name: "exec-child", bytes: EXEC_CHILD_IMAGE },
    Image { name: "fs", bytes: FS_IMAGE },
    // Only reachable as an `exec` target: the stress loop's children become this.
    // Its name is in the namespace because `proc_exec` resolves through the
    // namespace, not through this table (`specs/resilience.md` R11).
    Image { name: "stresschild", bytes: STRESSCHILD_IMAGE },
    Image { name: "vmchild", bytes: VMCHILD_IMAGE },
];
