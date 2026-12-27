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
/// The file, process, startup, descriptor and signal groups are here because they already
/// exist or are implemented in this batch (`specs/linux-abi.md` §3). What is absent is named
/// by the table itself: a real glibc still wants `rseq`, `futex`, `prlimit64` and the dynamic
/// loader's calls, and each of those answers `ENOSYS` until its slice lands.
pub const TABLE: [Row; 42] = [
    Row { linux: 0, ofs: 0x0102, name: "read" },
    Row { linux: 1, ofs: 0x0103, name: "write" },
    Row { linux: 3, ofs: 0x0101, name: "close" },
    Row { linux: 5, ofs: 0x0911, name: "fstat" },
    Row { linux: 8, ofs: 0x0104, name: "lseek" },
    Row { linux: 9, ofs: 0x0010, name: "mmap" },
    Row { linux: 11, ofs: 0x0011, name: "munmap" },
    Row { linux: 12, ofs: 0x0902, name: "brk" },
    Row { linux: 13, ofs: 0x090d, name: "rt_sigaction" },
    Row { linux: 14, ofs: 0x090e, name: "rt_sigprocmask" },
    Row { linux: 15, ofs: 0x090f, name: "rt_sigreturn" },
    Row { linux: 17, ofs: 0x0913, name: "pread64" },
    Row { linux: 18, ofs: 0x0914, name: "pwrite64" },
    Row { linux: 19, ofs: 0x090a, name: "readv" },
    Row { linux: 20, ofs: 0x090b, name: "writev" },
    Row { linux: 24, ofs: 0x0022, name: "sched_yield" },
    Row { linux: 32, ofs: 0x090c, name: "dup" },
    Row { linux: 33, ofs: 0x0908, name: "dup2" },
    Row { linux: 37, ofs: 0x0906, name: "getppid" },
    Row { linux: 39, ofs: 0x0005, name: "getpid" },
    Row { linux: 56, ofs: 0x0907, name: "clone" },
    Row { linux: 57, ofs: 0x0002, name: "fork" },
    Row { linux: 59, ofs: 0x0003, name: "execve" },
    Row { linux: 60, ofs: 0x0001, name: "exit" },
    Row { linux: 61, ofs: 0x0004, name: "wait4" },
    Row { linux: 62, ofs: 0x0915, name: "kill" },
    Row { linux: 63, ofs: 0x0901, name: "uname" },
    Row { linux: 72, ofs: 0x0909, name: "fcntl" },
    Row { linux: 96, ofs: 0x091b, name: "gettimeofday" },
    Row { linux: 102, ofs: 0x0917, name: "getuid" },
    Row { linux: 104, ofs: 0x0918, name: "getgid" },
    Row { linux: 107, ofs: 0x0919, name: "geteuid" },
    Row { linux: 108, ofs: 0x091a, name: "getegid" },
    Row { linux: 158, ofs: 0x0903, name: "arch_prctl" },
    Row { linux: 186, ofs: 0x091c, name: "gettid" },
    Row { linux: 217, ofs: 0x0912, name: "getdents64" },
    Row { linux: 218, ofs: 0x0904, name: "set_tid_address" },
    Row { linux: 228, ofs: 0x0303, name: "clock_gettime" },
    Row { linux: 231, ofs: 0x0001, name: "exit_group" },
    Row { linux: 234, ofs: 0x0916, name: "tgkill" },
    Row { linux: 257, ofs: 0x0910, name: "openat" },
    Row { linux: 387, ofs: 0x0905, name: "set_robust_list" },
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

/// Maps a returned error from this kernel's table to Linux's (`specs/linux-abi.md` §2 rule 3).
///
/// The two tables are not the same numbers: this kernel's `EBADF` is 3 where Linux's is 9, and
/// its `EINVAL` is 11 where Linux's is 22 -- which is Linux's `EAGAIN`. An untranslated error is
/// not a slightly wrong error, it is a different error. A value that is not a negative error in
/// `-1..=-4095` is a success value and is returned untouched.
pub fn errno_result(result: u64) -> u64 {
    let signed = result as i64;
    if !(-4095..0).contains(&signed) {
        return result;
    }
    (-errno(-signed)) as u64
}

/// The Linux number for this kernel's error `ofs`, given as the positive magnitude.
///
/// An error this table does not name is `EIO` and said out loud: a program hearing a number
/// nobody defined would guess, and the log is where the missing row gets added
/// (`specs/linux-abi.md` §8 rule 2).
pub fn errno(ofs: i64) -> i64 {
    let linux = match ofs {
        1 => 1,   // EPERM
        2 => 2,   // ENOENT
        3 => 9,   // EBADF
        4 => 11,  // EAGAIN
        5 => 12,  // ENOMEM
        6 => 13,  // EACCES
        7 => 14,  // EFAULT
        8 => 17,  // EEXIST
        9 => 20,  // ENOTDIR
        10 => 21, // EISDIR
        11 => 22, // EINVAL
        12 => 28, // ENOSPC
        13 => 30, // EROFS
        14 => 110, // ETIMEDOUT
        15 => 4,  // EINTR
        16 => 38, // ENOSYS
        17 => 16, // EBUSY
        18 => 10, // ECHILD
        19 => 32, // EPIPE
        20 => 3,  // ESRCH
        other => {
            crate::console::print("[ofs-kernel] linux: native error ");
            crate::console::print_dec(other as u64);
            crate::console::println(" has no Linux row; answering EIO");
            5
        }
    };
    linux
}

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

    let checks: [(u64, Option<u64>); 8] = [
        (0, Some(0x0102)),
        (60, Some(0x0001)),
        (231, Some(0x0001)),
        (39, Some(0x0005)),
        (96, Some(0x091b)),
        (228, Some(0x0303)),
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

    // Every native error this kernel defines has a Linux number (`specs/linux-abi.md` §2
    // rule 3). The two tables number errors differently -- this kernel's EBADF is 3 where
    // Linux's is 9 -- so an untranslated value is a different error, not a merely wrong one.
    // A success value must pass through untouched, and an error with no row must be loud.
    let mappings: [(i64, i64); 20] = [
        (1, 1),   // EPERM
        (2, 2),   // ENOENT
        (3, 9),   // EBADF
        (4, 11),  // EAGAIN
        (5, 12),  // ENOMEM
        (6, 13),  // EACCES
        (7, 14),  // EFAULT
        (8, 17),  // EEXIST
        (9, 20),  // ENOTDIR
        (10, 21), // EISDIR
        (11, 22), // EINVAL
        (12, 28), // ENOSPC
        (13, 30), // EROFS
        (14, 110), // ETIMEDOUT
        (15, 4),  // EINTR
        (16, 38), // ENOSYS
        (17, 16), // EBUSY
        (18, 10), // ECHILD
        (19, 32), // EPIPE
        (20, 3),  // ESRCH
    ];
    let mut translations_ok = true;
    for (ofs, linux) in mappings {
        if errno(ofs) != linux {
            translations_ok = false;
        }
        let native = (-(ofs as i64)) as u64;
        let want = (-(linux as i64)) as u64;
        if errno_result(native) != want {
            translations_ok = false;
        }
    }
    let success_ok = errno_result(0) == 0 && errno_result(4096) == 4096;
    let unknown = errno(99);
    if all && translations_ok && success_ok && unknown == 5 {
        console::print("[ofs-kernel] linux: ");
        console::print_dec(mappings.len() as u64);
        console::print(" native errors map to Linux numbers, an unknown one answers ");
        console::print_dec(unknown as u64);
        console::println(", and a success value is untouched");
    } else {
        if !translations_ok || !success_ok || unknown != 5 {
            console::print("[ofs-kernel] linux: errno translation probe answered ");
            console::print_dec(unknown as u64);
            console::println(", which is not the Linux answer");
            all = false;
        }
    }
    all
}
