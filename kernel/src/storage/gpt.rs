//! The GUID partition table: the protective MBR, the two headers, the entries.
//!
//! Nothing here trusts a field it can check. The order of the checks is the
//! contract's (`specs/block.md` P1, P2): the MBR must be protective, the header's
//! own CRC must verify, the entry array's CRC must verify, and only then are the
//! entries read — and each of them is range-checked against the device before it is
//! used.

use crate::console;
use crate::storage::{BlockDevice, Partition};

/// `6f66732d-6673-7631-0000-000000000001`, in the mixed-endian byte order a GUID
/// occupies on a disk (`specs/block.md` §6).
pub const OFSFS_TYPE: [u8; 16] = [
    0x2d, 0x73, 0x66, 0x6f, 0x73, 0x66, 0x31, 0x76, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01,
];

/// Entries one table may hold. GPT in practice uses 128; a header that asks for
/// more than a 64 KiB block holds is refused (`specs/block.md` P3).
pub const MAX_ENTRIES: usize = 512;

pub struct Table {
    pub entries: ::alloc::vec::Vec<Partition>,
    /// The LBA of the header the entries came from: 1, or the last LBA when the
    /// primary header failed.
    pub header_lba: u64,
    pub entry_lba: u64,
    pub entry_count: u32,
    pub entry_size: u32,
}

/// Reads the table, and prints what it had to do to find it.
pub fn read(device: &mut dyn BlockDevice, sector: &mut [u8]) -> Result<Table, &'static str> {
    let lba_size = device.lba_size() as usize;
    let device_sectors = device.capacity();

    // --- the protective MBR (`specs/block.md` P1) -------------------------
    device
        .read(0, 1, sector)
        .map_err(|_| "the first sector could not be read")?;
    if sector[510] != 0x55 || sector[511] != 0xAA {
        return Err("no MBR signature: this disk has no partition table this kernel reads");
    }
    if sector[446 + 4] != 0xEE {
        return Err("the MBR's first entry is not protective, so this is not a GPT disk");
    }

    // --- the primary header, and then the backup --------------------------
    let mut primary = [0u8; 512];
    match read_header(device, 1, lba_size, device_sectors, &mut primary) {
        Ok(header) => {
            console::println("[ofs-kernel] gpt: primary header, crc ok");
            finish(header, 1, device_sectors)
        }
        Err(reason) => {
            console::print("[ofs-kernel] gpt: the primary header is unusable (");
            console::print(reason);
            console::println("), reading the backup");
            let last = device_sectors - 1;
            let mut backup = [0u8; 512];
            let header = read_header(device, last, lba_size, device_sectors, &mut backup)?;
            console::println("[ofs-kernel] gpt: backup header, crc ok");
            finish(header, last, device_sectors)
        }
    }
}

struct Header {
    entry_lba: u64,
    entry_count: u32,
    entry_size: u32,
    /// The array itself, already read and already verified: the CRC covers all of
    /// it, so the bytes that were checked are the bytes that are used.
    array: ::alloc::vec::Vec<u8>,
}

/// Reads and verifies one header.
fn read_header(
    device: &mut dyn BlockDevice,
    at: u64,
    lba_size: usize,
    device_sectors: u64,
    buffer: &mut [u8; 512],
) -> Result<Header, &'static str> {
    device
        .read(at, 1, &mut buffer[..lba_size.min(512)])
        .map_err(|_| "the header sector could not be read")?;
    if &buffer[0..8] != b"EFI PART" {
        return Err("no EFI PART signature");
    }
    let header_size = u32::from_le_bytes([buffer[12], buffer[13], buffer[14], buffer[15]]) as usize;
    if header_size != 92 {
        return Err("the header size is not 92");
    }
    let stored_crc = u32::from_le_bytes([buffer[16], buffer[17], buffer[18], buffer[19]]);
    // The CRC is computed over the header with its own field zeroed, and over the
    // declared size only: the rest of the sector is not part of the header.
    let mut copy = [0u8; 92];
    copy.copy_from_slice(&buffer[..92]);
    copy[16..20].fill(0);
    if crc32(&copy) != stored_crc {
        return Err("the header's CRC does not match");
    }

    let entry_lba = u64::from_le_bytes(buffer[72..80].try_into().unwrap());
    let entry_count = u32::from_le_bytes(buffer[80..84].try_into().unwrap());
    let entry_size = u32::from_le_bytes(buffer[84..88].try_into().unwrap());
    let entries_crc = u32::from_le_bytes(buffer[88..92].try_into().unwrap());

    if entry_count == 0 || entry_count as usize > MAX_ENTRIES {
        return Err("the header asks for an entry count this kernel will not read");
    }
    if entry_size < 128 || entry_size % 8 != 0 {
        return Err("the header's entry size is not a whole number of 128-byte entries");
    }
    let bytes = entry_count as u64 * entry_size as u64;
    if bytes > 64 * 1024 {
        return Err("the entry array does not fit one block");
    }
    if entry_lba + (bytes / lba_size as u64) >= device_sectors {
        return Err("the entry array runs past the end of the device");
    }

    // The array is read in one go: its CRC covers all of it, and a table read in
    // pieces has no moment at which the CRC means anything.
    let mut array = ::alloc::vec![0u8; bytes as usize];
    device
        .read(entry_lba, (bytes / lba_size as u64) as u16, &mut array)
        .map_err(|_| "the entry array could not be read")?;
    if crc32(&array) != entries_crc {
        return Err("the entry array's CRC does not match");
    }

    Ok(Header {
        entry_lba,
        entry_count,
        entry_size,
        array,
    })
}

fn finish(header: Header, header_lba: u64, device_sectors: u64) -> Result<Table, &'static str> {
    let mut entries = ::alloc::vec::Vec::new();
    for index in 0..header.entry_count as usize {
        let at = index * header.entry_size as usize;
        let entry = &header.array[at..at + 128];
        let mut type_guid = [0u8; 16];
        type_guid.copy_from_slice(&entry[0..16]);
        if type_guid == [0u8; 16] {
            continue;
        }
        let first_lba = u64::from_le_bytes(entry[32..40].try_into().unwrap());
        let last_lba = u64::from_le_bytes(entry[40..48].try_into().unwrap());
        // `specs/block.md` P4: an entry that runs past the device is reported and
        // skipped, never clamped.
        if last_lba < first_lba || last_lba >= device_sectors {
            console::print("[ofs-kernel] gpt: entry ");
            console::print_dec(index as u64);
            console::print(" runs to ");
            console::print_dec(last_lba);
            console::print(", past the device's ");
            console::print_dec(device_sectors);
            console::println(" sectors, skipped");
            continue;
        }
        entries.push(Partition {
            index: index as u32,
            first_lba,
            last_lba,
            type_guid,
        });
    }

    Ok(Table {
        entries,
        header_lba,
        entry_lba: header.entry_lba,
        entry_count: header.entry_count,
        entry_size: header.entry_size,
    })
}

/// Prints a GUID the way `uuid` prints one: the first three fields are little
/// endian on the disk and big endian in the text.
pub fn print_guid(guid: &[u8; 16]) {
    let parts: [(usize, usize, bool); 5] = [
        (0, 4, true),
        (4, 6, true),
        (6, 8, true),
        (8, 10, false),
        (10, 16, false),
    ];
    for (index, (start, end, reversed)) in parts.iter().enumerate() {
        // A GUID's text form is 8-4-4-4-12: a dash before every field but the first.
        if index > 0 {
            console::print("-");
        }
        if *reversed {
            for byte in guid[*start..*end].iter().rev() {
                console::print_hex_byte(*byte);
            }
        } else {
            for byte in &guid[*start..*end] {
                console::print_hex_byte(*byte);
            }
        }
    }
}

/// CRC-32 as the EFI specification defines it: the reflected polynomial
/// `0xEDB88320`, initial value all ones, final inversion.
pub fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for byte in bytes {
        crc ^= *byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}
