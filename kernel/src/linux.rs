//! The Linux ABI's number table (`specs/linux-abi.md` §3).
//!
//! A `LINUX` personality process carries Linux's syscall numbers in `rax`, and this kernel's
//! own calls are numbered differently. The translation is a table and not arithmetic, because
//! Linux's numbers are not ordered by anything: `read` is 0 and `getpid` is 39.
//!
//! Only calls this kernel already implements appear here. Everything else answers `ENOSYS`,
//! which is the rule §3 states: a program that asks for what is missing should be told, and
//! the coverage list should grow from real programs rather than from guesses.

/// One row: the Linux number, this kernel's number, and the name for the log.
pub struct Row {
    pub linux: u64,
    pub ofs: u64,
    pub name: &'static str,
}

/// The rows this slice implements.
///
/// The file and process groups are here because they already exist and are what a program
/// reaches for first. The startup group is mostly absent, and its absence is the honest
/// reason a glibc binary still cannot run: `arch_prctl`, `set_tid_address` and `rseq` are not
/// in this table.
pub const TABLE: [Row; 27] = [
    Row { linux: 0, ofs: 0x0102, name: "read" },
    Row { linux: 1, ofs: 0x0103, name: "write" },
    Row { linux: 3, ofs: 0x0101, name: "close" },
    Row { linux: 5, ofs: 0x0911, name: "fstat" },
    Row { linux: 8, ofs: 0x0104, name: "lseek" },
    Row { linux: 9, ofs: 0x0010, name: "mmap" },
    Row { linux: 11, ofs: 0x0011, name: "munmap" },
    Row { linux: 12, ofs: 0x0902, name: "brk" },
    Row { linux: 17, ofs: 0x0913, name: "pread64" },
    Row { linux: 18, ofs: 0x0914, name: "pwrite64" },
    Row { linux: 37, ofs: 0x0906, name: "getppid" },
    Row { linux: 39, ofs: 0x0005, name: "getpid" },
    Row { linux: 56, ofs: 0x0907, name: "clone" },
    Row { linux: 57, ofs: 0x0002, name: "fork" },
    Row { linux: 59, ofs: 0x0003, name: "execve" },
    Row { linux: 60, ofs: 0x0001, name: "exit" },
    Row { linux: 61, ofs: 0x0004, name: "wait4" },
    Row { linux: 63, ofs: 0x0901, name: "uname" },
    Row { linux: 96, ofs: 0x0303, name: "gettimeofday" },
    Row { linux: 158, ofs: 0x0903, name: "arch_prctl" },
    Row { linux: 186, ofs: 0x0006, name: "gettid" },
    Row { linux: 217, ofs: 0x0912, name: "getdents64" },
    Row { linux: 218, ofs: 0x0904, name: "set_tid_address" },
    Row { linux: 387, ofs: 0x0905, name: "set_robust_list" },
    Row { linux: 228, ofs: 0x0303, name: "clock_gettime" },
    Row { linux: 231, ofs: 0x0001, name: "exit_group" },
    Row { linux: 257, ofs: 0x0910, name: "openat" },
];

/// This kernel's number for Linux's `number`, or `None` when the call is not implemented.
pub fn translate(number: u64) -> Option<u64> {
    TABLE.iter().find(|row| row.linux == number).map(|row| row.ofs)
}

/// The name of Linux's `number`, for a log line that says what a program wanted.
pub fn name(number: u64) -> &'static str {
    TABLE
        .iter()
        .find(|row| row.linux == number)
        .map(|row| row.name)
        .unwrap_or("an unimplemented call")
}

/// What the boot asks the table, so that a wrong row is a failing boot and not a bug found by
/// a program months later.
///
/// The interesting rows are the two that share a kernel call: `exit` and `exit_group` are 60
/// and 231 in Linux and both end the process here, and `gettimeofday`/`clock_gettime` are two
/// Linux calls behind one. A table that mapped them to different things would be a table that
/// looked plausible and was wrong.
/// `struct stat` as x86_64 Linux lays it out, 144 bytes (`specs/linux-abi.md` §4).
///
/// The layout is the ABI: a program links against a structure whose field offsets were compiled
/// in, so a field in the wrong place is not a wrong value but a wrong program.
pub fn stat_x86_64(size: u64, mode: u32) -> [u8; 144] {
    let mut out = [0u8; 144];
    out[0..8].copy_from_slice(&0u64.to_le_bytes()); // st_dev
    out[8..16].copy_from_slice(&2u64.to_le_bytes()); // st_ino
    out[16..24].copy_from_slice(&1u64.to_le_bytes()); // st_nlink
    out[24..28].copy_from_slice(&mode.to_le_bytes()); // st_mode
    out[48..56].copy_from_slice(&size.to_le_bytes()); // st_size
    out[56..64].copy_from_slice(&4096u64.to_le_bytes()); // st_blksize
    out[64..72].copy_from_slice(&size.div_ceil(512).to_le_bytes()); // st_blocks
    out
}

/// Which of Linux's `O_*` bits this kernel honours, and the value it uses instead.
///
/// The numbers are Linux's already, which is the point of the whole slice: a program that passes
/// `O_CREAT` is not translated, it is understood.
pub fn linux_flags(flags: u64) -> Option<u32> {
    const KNOWN: u64 = 0o3 | 0x40 | 0x200; // O_ACCMODE, O_CREAT, O_TRUNC
    if flags & !KNOWN != 0 {
        return None;
    }
    Some(flags as u32)
}

/// What the boot asks the table, so that a wrong row is a failing boot and not a bug found by a
/// program months later.
pub fn boot_test() -> bool {
    use crate::console;

    let checks: [(u64, Option<u64>); 6] = [
        (0, Some(0x0102)),
        (60, Some(0x0001)),
        (231, Some(0x0001)),
        (39, Some(0x0005)),
        // Not implemented, and the answer has to be `None` and not zero: zero is `read`.
        // `clone3` (435) is deliberately absent: its argument is a structure, and reading one
        // belongs to the slice that can parse it rather than refuse it.
        (435, None),
        (334, None),
    ];

    let mut all = true;
    for (linux, want) in checks {
        if translate(linux) != want {
            console::print("[ofs-kernel] linux: number ");
            console::print_dec(linux);
            console::print(" translates to ");
            match translate(linux) {
                Some(ofs) => console::print_dec(ofs),
                None => console::print("nothing"),
            }
            console::println(", and that is wrong");
            all = false;
        }
    }
    if all {
        console::print("[ofs-kernel] linux: ");
        console::print_dec(TABLE.len() as u64);
        console::println(" calls are translated, and the rest answer ENOSYS");
    }
    all
}
