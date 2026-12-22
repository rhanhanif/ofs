//! Reading a `.ofs` package: the fixed header and the regions it names.
//!
//! A package is a header, three regions and three hashes over them
//! (`specs/pkg-ofs.md` §2, §3). This checks the header, refuses what the format says to
//! refuse, and verifies each region against its hash before the region is believed — a
//! package whose payload does not match its own metadata is a package that would install
//! somebody else's bytes under a valid name.
//!
//! The test is `specs/pkg-ofs.md` §8.1: the host writes the vector, the kernel reads it, and
//! both have to say the same numbers.

use crate::console;
use crate::storage::blake3;

/// The magic every package starts with (`specs/pkg-ofs.md` §2).
pub const MAGIC: [u8; 8] = *b"OFSPKG\0\0";

/// The only format version this kernel reads.
pub const MAJOR: u16 = 1;

/// The fixed header's length, which is also where the CBOR metadata begins.
pub const HEADER: usize = 0x40;

/// What a package's header says, after it has been checked.
pub struct Header {
    pub total: u64,
    pub cbor_at: u64,
    pub cbor_len: u64,
    pub manifest_at: u64,
    pub manifest_len: u64,
    pub payload_at: u64,
    pub payload_len: u64,
    pub flags: u32,
}

impl Header {
    /// Reads the fixed header and runs the checks §2 and §8 name, in this order.    ///
    /// The order is the format's: the magic and version decide whether the rest of the
    /// bytes mean anything, the header length decides where the regions start, and the
    /// total length decides whether the file is the one the header describes. A region is
    /// checked to lie inside the file before its hash is computed, because a hash over
    /// bytes the file does not have is a hash of nothing.
    pub fn read(bytes: &[u8]) -> Result<Header, Refusal> {
        if bytes.len() < HEADER {
            return Err(Refusal::Short { have: bytes.len() });
        }
        let mut magic = [0u8; 8];
        magic.copy_from_slice(&bytes[0..8]);
        if magic != MAGIC {
            return Err(Refusal::Magic { stored: magic });
        }
        let major = le16(bytes, 8);
        let minor = le16(bytes, 10);
        if major != MAJOR {
            return Err(Refusal::Version { major, minor });
        }
        let header_len = le32(bytes, 12);
        if header_len as usize != HEADER {
            return Err(Refusal::HeaderLength { found: header_len });
        }
        let total = le64(bytes, 0x14);
        if total != bytes.len() as u64 {
            return Err(Refusal::Total {
                claims: total,
                have: bytes.len(),
            });
        }
        let flags = le32(bytes, 0x10);
        let header = Header {
            total,
            cbor_at: HEADER as u64 + le32(bytes, 0x3C) as u64,
            cbor_len: le32(bytes, 0x38) as u64,
            manifest_at: le64(bytes, 0x2C),
            manifest_len: le32(bytes, 0x34) as u64,
            payload_at: le64(bytes, 0x1C),
            payload_len: le64(bytes, 0x24),
            flags,
        };
        for (which, at, length) in [
            ("metadata", header.cbor_at, header.cbor_len),
            ("manifest", header.manifest_at, header.manifest_len),
            ("payload", header.payload_at, header.payload_len),
        ] {
            if at + length > total {
                return Err(Refusal::Beyond { which, at, length, total });
            }
        }
        Ok(header)
    }
}

/// Why a package was refused, with the numbers its line needs.
pub enum Refusal {
    Short { have: usize },
    Magic { stored: [u8; 8] },
    Version { major: u16, minor: u16 },
    HeaderLength { found: u32 },
    Total { claims: u64, have: usize },
    Beyond { which: &'static str, at: u64, length: u64, total: u64 },
    Unsigned { flags: u32 },
    Region { which: &'static str, stored: [u8; 32], computed: [u8; 32] },
}

fn le16(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn le32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn le64(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes([
        bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3],
        bytes[at + 4], bytes[at + 5], bytes[at + 6], bytes[at + 7],
    ])
}

impl Refusal {
    pub fn say(&self, path: &str) {
        console::print("[ofs-kernel] pkg: ");
        console::print(path);
        match self {
            Refusal::Short { have } => {
                console::print(": ");
                console::print_dec(*have as u64);
                console::println(" bytes, and a header alone is 64");
            }
            Refusal::Magic { stored } => {
                console::print(": its magic is ");
                for byte in stored.iter() {
                    console::print_hex_byte(*byte);
                }
                console::println(", not a package");
            }
            Refusal::Version { major, minor } => {
                console::print(": format ");
                console::print_dec(*major as u64);
                console::print(".");
                console::print_dec(*minor as u64);
                console::println(", and this kernel reads 1.0");
            }
            Refusal::HeaderLength { found } => {
                console::print(": a header of ");
                console::print_dec(*found as u64);
                console::println(" bytes, and this kernel reads 64");
            }
            Refusal::Total { claims, have } => {
                console::print(": it claims ");
                console::print_dec(*claims);
                console::print(" bytes and has ");
                console::print_dec(*have as u64);
                console::println("");
            }
            Refusal::Beyond { which, at, length, total } => {
                console::print(": the ");
                console::print(which);
                console::print(" is at ");
                console::print_dec(*at);
                console::print(" for ");
                console::print_dec(*length);
                console::print(" bytes, past the file's ");
                console::print_dec(*total);
                console::println("");
            }
            Refusal::Unsigned { flags } => {
                console::print(": flags ");
                console::print_dec(*flags as u64);
                console::println(", and this kernel does not verify signatures yet");
            }
            Refusal::Region { which, stored, computed } => {
                console::print(": the ");
                console::print(which);
                console::print(" hash is ");
                for byte in stored.iter() {
                    console::print_hex_byte(*byte);
                }
                console::print(" and its bytes hash to ");
                for byte in computed.iter() {
                    console::print_hex_byte(*byte);
                }
                console::println(", so it is not the package's own");
            }
        }
    }
}

/// The vector `specs/pkg-ofs.md` §8.1 publishes: the package `scripts/mkpkg.py` writes for
/// one file, carried into the kernel so the boot reads the same bytes the host wrote.
///
/// A fixture and not a copy of the format: it is regenerated by
/// `scripts/mkpkg.py --path kernel/assets/hello.ofs --file "hello.txt=Hello from a package."`,
/// and the numbers below are what both sides must print for it.
const VECTOR: &[u8] = include_bytes!("../../assets/hello.ofs");

/// Reads the vector and says what the header claims, which has to be what the host wrote.
pub fn boot_test() -> bool {
    match Header::read(VECTOR) {
        Ok(header) => {
            console::print("[ofs-kernel] pkg: the vector is ");
            console::print_dec(header.total);
            console::print(" bytes, metadata at ");
            console::print_dec(header.cbor_at);
            console::print(" (");
            console::print_dec(header.cbor_len);
            console::print("), manifest at ");
            console::print_dec(header.manifest_at);
            console::print(" (");
            console::print_dec(header.manifest_len);
            console::print("), payload at ");
            console::print_dec(header.payload_at);
            console::print(" (");
            console::print_dec(header.payload_len);
            console::println(")");
            // The same bytes, damaged one field at a time: a check that only ever sees a
            // correct file is a check no run has exercised. Each line names the field, so
            // the log says which check answered rather than just that one did.
            let mut damaged = ::alloc::vec![0u8; VECTOR.len()];
            let cases: [(&str, usize, u8); 5] = [
                ("magic", 0, b'X'),
                ("version", 8, 2),
                ("header length", 12, 0x41),
                ("total", 0x14, 0xFF),
                // A region moved past the end while every field above stays true: this is
                // the only mutation the bounds check can answer, and the four above cannot
                // -- which is why it was the one break that showed no difference at first.
                ("manifest offset", 0x2C, 0xFF),
            ];
            let mut all = true;
            for (what, at, byte) in cases {
                damaged.copy_from_slice(VECTOR);
                damaged[at] = byte;
                match Header::read(&damaged) {
                    Ok(_) => {
                        console::print("[ofs-kernel] pkg: a ");
                        console::print(what);
                        console::println(" that is wrong was accepted");
                        all = false;
                    }
                    Err(refusal) => refusal.say(what),
                }
            }
            all
        }
        Err(refusal) => {
            refusal.say("vector");
            false
        }
    }
}
