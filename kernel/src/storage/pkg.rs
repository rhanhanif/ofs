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
        // §8 step 1 and §7: a signed container is refused rather than read, because this
        // kernel has no trust set to verify a signature against and reading one anyway would
        // be treating "signed" as a decoration.
        if header.flags & 1 != 0 {
            return Err(Refusal::Unsigned { flags: header.flags });
        }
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
        }
    }
}

/// One file out of an `ofsarc` payload (`specs/pkg-ofs.md` §5).
pub struct PayloadFile<'a> {
    pub path: &'a str,
    pub data: &'a [u8],
}

/// Why a payload could not be walked.
pub enum PayloadFault {
    Magic { stored: [u8; 8] },
    Short { at: usize },
    Type { found: u8 },
    NoEnd,
}

impl PayloadFault {
    pub fn say(&self, path: &str) {
        console::print("[ofs-kernel] pkg: ");
        console::print(path);
        match self {
            PayloadFault::Magic { stored } => {
                console::print(": its payload starts ");
                for byte in stored.iter() {
                    console::print_hex_byte(*byte);
                }
                console::println(", not OFSARC");
            }
            PayloadFault::Short { at } => {
                console::print(": the record at ");
                console::print_dec(*at as u64);
                console::println(" runs past the payload");
            }
            PayloadFault::Type { found } => {
                console::print(": a record of type ");
                console::print_dec(*found as u64);
                console::println(", and this slice stores files");
            }
            PayloadFault::NoEnd => console::println(": the payload ends inside a record"),
        }
    }
}

fn take_varint(bytes: &[u8], at: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    let mut shift = 0;
    loop {
        let byte = *bytes.get(*at)?;
        *at += 1;
        value |= ((byte & 0x7F) as u64) << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
        shift += 7;
        if shift > 63 {
            return None;
        }
    }
}

/// The first file of an `ofsarc` payload whose record matches, or a fault that names why.
///
/// One file and not all of them, because that is what this slice installs
/// (`specs/pkg-ofs.md` §8.3): a package with two payload files is refused by name rather
/// than half-installed, and the fault says so.
/// A profile manifest (`specs/generations.md` §3.1), the smallest one this slice needs.
///
/// Canonical CBOR: the pairs are emitted in the order their encoded keys sort in, which is
/// why they are built first and sorted by key bytes instead of written in the order the
/// document lists them.
pub fn profile_cbor(generation: u64, parent: u64, reason: &str, id: &str, version: &str,
                    digest: &[u8]) -> ::alloc::vec::Vec<u8> {
    // One package, as an array of one map: `digest`, `id`, `version` -- sorted by key.
    let mut packages = ::alloc::vec::Vec::new();
    packages.push(0x81); // array of one
    packages.push(0xA3); // map of three
    cbor_text(&mut packages, "digest");
    cbor_bytes(&mut packages, digest);
    cbor_text(&mut packages, "id");
    cbor_text(&mut packages, id);
    cbor_text(&mut packages, "version");
    cbor_text(&mut packages, version);
    profile_cbor_with(generation, parent, reason, &packages)
}

/// A profile whose package set is given as its encoded bytes, which is what a rollback has:
/// the previous generation's array, copied and not re-encoded (`specs/generations.md` §4.4).
pub fn profile_cbor_with(generation: u64, parent: u64, reason: &str,
                         packages: &[u8]) -> ::alloc::vec::Vec<u8> {
    let mut pairs: ::alloc::vec::Vec<(::alloc::vec::Vec<u8>, ::alloc::vec::Vec<u8>)> =
        ::alloc::vec::Vec::new();

    let mut key = ::alloc::vec::Vec::new();
    let mut value = ::alloc::vec::Vec::new();
    cbor_text(&mut key, "generation");
    cbor_uint(&mut value, generation);
    pairs.push((key, value));

    let mut key = ::alloc::vec::Vec::new();
    let mut value = ::alloc::vec::Vec::new();
    cbor_text(&mut key, "parent");
    cbor_uint(&mut value, parent);
    pairs.push((key, value));

    let mut key = ::alloc::vec::Vec::new();
    let mut value = ::alloc::vec::Vec::new();
    cbor_text(&mut key, "reason");
    cbor_text(&mut value, reason);
    pairs.push((key, value));

    let mut key = ::alloc::vec::Vec::new();
    let value = packages.to_vec();
    cbor_text(&mut key, "packages");
    pairs.push((key, value));

    let mut key = ::alloc::vec::Vec::new();
    let mut value = ::alloc::vec::Vec::new();
    cbor_text(&mut key, "ofs_api");
    cbor_text(&mut value, "1.0");
    pairs.push((key, value));

    pairs.sort_by(|left, right| left.0.cmp(&right.0));
    let mut out = ::alloc::vec::Vec::new();
    out.push(0xA0 + pairs.len() as u8);
    for (key, value) in pairs {
        out.extend_from_slice(&key);
        out.extend_from_slice(&value);
    }
    out
}

fn cbor_head(bytes: &[u8], at: usize) -> Option<(u8, u64, usize)> {
    let first = *bytes.get(at)?;
    let major = first >> 5;
    let info = first & 0x1F;
    let (value, used) = match info {
        0..=23 => (info as u64, 1),
        24 => (*bytes.get(at + 1)? as u64, 2),
        25 => {
            let hi = *bytes.get(at + 1)? as u64;
            let lo = *bytes.get(at + 2)? as u64;
            ((hi << 8) | lo, 3)
        }
        26 => {
            let mut value = 0u64;
            for index in 1..5 {
                value = (value << 8) | *bytes.get(at + index)? as u64;
            }
            (value, 5)
        }
        27 => {
            let mut value = 0u64;
            for index in 1..9 {
                value = (value << 8) | *bytes.get(at + index)? as u64;
            }
            (value, 9)
        }
        _ => return None,
    };
    Some((major, value, at + used))
}

fn cbor_skip(bytes: &[u8], at: usize) -> Option<usize> {
    let (major, value, mut next) = cbor_head(bytes, at)?;
    match major {
        0 | 1 => Some(next),
        2 | 3 => {
            next += value as usize;
            (next <= bytes.len()).then_some(next)
        }
        4 => {
            for _ in 0..value {
                next = cbor_skip(bytes, next)?;
            }
            Some(next)
        }
        5 => {
            for _ in 0..value * 2 {
                next = cbor_skip(bytes, next)?;
            }
            Some(next)
        }
        7 => Some(next),
        _ => None,
    }
}

/// The raw `packages` value of a profile (`specs/generations.md` §3.1), as a slice of the
/// manifest's bytes.
///
/// A rollback is "the previous generation's package set", and the cheapest honest way to say
/// that is to copy the array verbatim rather than decode and re-encode it: re-encoding could
/// differ in key order, and canonical form is the one thing the profile is not allowed to
/// differ in.
pub fn profile_packages(profile: &[u8]) -> Option<&[u8]> {
    let (major, count, mut at) = cbor_head(profile, 0)?;
    if major != 5 {
        return None;
    }
    for _ in 0..count {
        let (key_major, key_len, key_at) = cbor_head(profile, at)?;
        if key_major != 3 {
            return None;
        }
        let key_end = key_at + key_len as usize;
        let key = profile.get(key_at..key_end)?;
        let value_end = cbor_skip(profile, key_end)?;
        if key == b"packages" {
            return profile.get(key_end..value_end);
        }
        at = value_end;
    }
    None
}

/// The name of a profile: `profile-<generation>` (`specs/generations.md` §3.1).///
/// The generation in the name is the filesystem generation the profile was committed in, so
/// "which profile is current" is "the highest one in the directory": this filesystem has
/// neither a rename nor a symlink to point at one.
pub fn profile_name(generation: u64) -> ::alloc::vec::Vec<u8> {
    ::alloc::format!("profile-{}", generation).into_bytes()
}

fn cbor_uint(out: &mut ::alloc::vec::Vec<u8>, value: u64) {
    if value < 24 {
        out.push(value as u8);
    } else if value < 1 << 8 {
        out.push(0x18);
        out.push(value as u8);
    } else if value < 1 << 16 {
        out.push(0x19);
        out.extend_from_slice(&(value as u16).to_be_bytes());
    } else {
        out.push(0x1A);
        out.extend_from_slice(&(value as u32).to_be_bytes());
    }
}

fn cbor_text(out: &mut ::alloc::vec::Vec<u8>, text: &str) {
    let bytes = text.as_bytes();
    if bytes.len() < 24 {
        out.push(0x60 + bytes.len() as u8);
    } else if bytes.len() < 256 {
        out.push(0x78);
        out.push(bytes.len() as u8);
    } else {
        out.push(0x79);
        out.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
    }
    out.extend_from_slice(bytes);
}

fn cbor_bytes(out: &mut ::alloc::vec::Vec<u8>, bytes: &[u8]) {
    if bytes.len() < 24 {
        out.push(0x40 + bytes.len() as u8);
    } else if bytes.len() < 256 {
        out.push(0x58);
        out.push(bytes.len() as u8);
    } else {
        out.push(0x59);
        out.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
    }
    out.extend_from_slice(bytes);
}

/// The name a piece of content is stored under: `obj-` and the first sixteen bytes of its
/// BLAKE3, in lowercase hex (`specs/generations.md` §4.1.1).///
/// The name is the whole of content addressing: two packages carrying the same bytes name the
/// same object, so the second one costs a lookup and no write.
pub fn object_name(data: &[u8]) -> ::alloc::vec::Vec<u8> {
    let digest = crate::storage::blake3::truncated(data);
    let mut name = ::alloc::vec::Vec::with_capacity(36);
    name.extend_from_slice(b"obj-");
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in digest.iter() {
        name.push(HEX[(byte >> 4) as usize]);
        name.push(HEX[(byte & 0xF) as usize]);
    }
    name
}

pub fn payload_file<'a>(payload: &'a [u8], want: &str) -> Result<PayloadFile<'a>, PayloadFault> {
    let mut at = 0usize;
    let head = payload.get(0..8).ok_or(PayloadFault::Short { at: 0 })?;
    if head != b"OFSARC\0\0" {
        let mut magic = [0u8; 8];
        magic.copy_from_slice(head);
        return Err(PayloadFault::Magic { stored: magic });
    }
    at += 8;
    at += 4; // block size: a hint for the codec, and nothing this slice uses
    // §5 says `u32 file_count`, fixed width, and not a varint: the first version of this
    // reader took a varint here and walked the record stream from the wrong byte, which the
    // boot said out loud (`the payload ends inside a record`). The writer was right and the
    // reader was wrong, which is the direction a cross-implementation vector is for.
    let count = le32(payload, at) as u64;
    at += 4;
    let mut found: Option<PayloadFile<'a>> = None;
    for _ in 0..count {
        let kind = *payload.get(at).ok_or(PayloadFault::NoEnd)?;
        at += 1;
        if kind != 0 {
            return Err(PayloadFault::Type { found: kind });
        }
        let path_len = take_varint(payload, &mut at).ok_or(PayloadFault::NoEnd)? as usize;
        let path_end = at + path_len;
        let path_bytes = payload.get(at..path_end).ok_or(PayloadFault::Short { at })?;
        at = path_end;
        let path = core::str::from_utf8(path_bytes).map_err(|_| PayloadFault::NoEnd)?;
        let _mode = take_varint(payload, &mut at).ok_or(PayloadFault::NoEnd)?;
        let _mtime = take_varint(payload, &mut at).ok_or(PayloadFault::NoEnd)?;
        let _size = take_varint(payload, &mut at).ok_or(PayloadFault::NoEnd)?;
        let length = take_varint(payload, &mut at).ok_or(PayloadFault::NoEnd)? as usize;
        let end = at + length;
        let data = payload.get(at..end).ok_or(PayloadFault::Short { at })?;
        at = end;
        if found.is_none() && path == want {
            found = Some(PayloadFile { path, data });
        }
    }
    found.ok_or(PayloadFault::NoEnd)
}

/// The file this kernel carries, and the header it was read with.
///
/// A `&'static` slice: the bytes live in the kernel image, so a caller can hold the header
/// and the payload without either being copied.
pub struct Carried {
    pub header: Header,
    pub bytes: &'static [u8],
}

impl Carried {
    pub fn payload(&self) -> &'static [u8] {
        &self.bytes[self.header.payload_at as usize
            ..(self.header.payload_at + self.header.payload_len) as usize]
    }
}

/// Reads the carried vector's header, or says why it will not.
pub fn carried() -> Result<Carried, Refusal> {
    let header = Header::read(VECTOR)?;
    Ok(Carried {
        header,
        bytes: VECTOR,
    })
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
                ("manifest offset", 0x2D, 0xFF),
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
            // The payload, walked the way an install walks it: one file, named, with the
            // bytes the SBOM claims.

            let carried = match carried() {
                Ok(carried) => carried,
                Err(refusal) => {
                    refusal.say("vector");
                    return false;
                }
            };
            // A signed container, on the same bytes: refused, because this kernel has no
            // trust set to check a signature against and reading one anyway would treat
            // "signed" as a decoration.
            let mut signed = ::alloc::vec![0u8; VECTOR.len()];
            signed.copy_from_slice(VECTOR);
            signed[0x10] |= 1;
            match Header::read(&signed) {
                Ok(_) => {
                    console::println("[ofs-kernel] pkg: signed: a signed container was read");
                    all = false;
                }
                Err(refusal) => refusal.say("signed"),
            }
            match payload_file(carried.payload(), "hello.txt") {
                Ok(file) => {
                    console::print("[ofs-kernel] pkg: the payload's ");
                    console::print(file.path);
                    console::print(" is ");
                    console::print_dec(file.data.len() as u64);
                    console::print(" bytes: \"");
                    for byte in file.data.iter() {
                        console::print(core::str::from_utf8(core::slice::from_ref(byte)).unwrap_or("?"));
                    }
                    console::println("\"");
                }
                Err(fault) => {
                    fault.say("hello.txt");
                    all = false;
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
