//! ACPI table discovery: just enough to find the interrupt controllers.
//!
//! The bootloader records the RSDP it found (see `specs/boot-protocol.md`), and
//! this module walks RSDP -> XSDT/RSDT -> MADT. Every table is checksummed
//! before its contents are used: ACPI tables are firmware-provided memory that
//! nothing has validated, and they are read while the kernel has write access to
//! everything, so a bad length field is not a theoretical problem.
//!
//! Requirements: `specs/interrupts.md` R5, R6, R7.

use crate::console;
use crate::mem::paging;

/// "RSD PTR " as a little-endian `u64`: 'R','S','D',' ','P','T','R',' '.
const RSDP_SIGNATURE: u64 = 0x2052_5450_2044_5352;
/// "RSDT"
const RSDT_SIGNATURE: [u8; 4] = *b"RSDT";
/// "XSDT"
const XSDT_SIGNATURE: [u8; 4] = *b"XSDT";
/// "APIC" — the Multiple APIC Description Table.
const MADT_SIGNATURE: [u8; 4] = *b"APIC";

/// Largest table this code will walk. Anything bigger is a corrupted length, and
/// following it would read past the mapped frame.
const MAX_TABLE_BYTES: usize = 1024 * 1024;

/// One interrupt source override: an ISA IRQ that is not wired to its own GSI.
#[derive(Clone, Copy)]
pub struct IrqOverride {
    /// The global system interrupt this line actually reaches.
    pub gsi: u16,
    /// The MADT's flag word for polarity and trigger mode.
    pub flags: u16,
}

/// What the kernel needs from the MADT.
#[derive(Clone, Copy)]
pub struct ApicInfo {
    /// Physical base of the local APIC MMIO window, from the MADT header.
    pub lapic_base: u64,
    /// Number of `processor local APIC` entries with the enabled bit set.
    pub cpu_count: u16,
    /// APIC IDs of those entries, in the order the firmware listed them, so CPU
    /// `n` is `apic_ids[n]`. A dense 0-based CPU number is what every other table
    /// uses; the MADT's IDs are not dense and are not 0-based
    /// (`specs/smp.md` M9).
    pub apic_ids: [u8; 8],
    /// How many entries of `apic_ids` are real.
    pub apic_id_count: usize,
    /// Number of IO APIC entries.
    pub ioapic_count: u8,
    /// First IO APIC's MMIO base, or 0 when there is none.
    pub ioapic_base: u64,
    /// Global system interrupt number of that IO APIC's entry 0.
    pub ioapic_gsi_base: u32,
    /// MADT flags bit 0: the platform also has the legacy 8259 pair.
    pub pcat_compat: bool,
    /// Overrides for ISA IRQs 0..15, indexed by IRQ. A line with no override
    /// reaches its own number.
    pub overrides: [Option<IrqOverride>; 16],
}

impl ApicInfo {
    /// The GSI an ISA IRQ reaches, and the flags that came with it.
    ///
    /// Zero flags mean either "there is no override" or "the override conforms to
    /// the bus", and both read as ISA's convention downstream, so the two are
    /// deliberately not distinguished here.
    pub fn route_for(&self, irq: u8) -> (u32, u16) {
        match self.overrides.get(irq as usize).copied().flatten() {
            Some(entry) => (entry.gsi as u32, entry.flags),
            None => (irq as u32, 0),
        }
    }
}

#[derive(Debug)]
pub enum AcpiError {
    NoRsdp,
    BadRsdpChecksum,
    BadRsdpSignature,
    NoSdt,
    BadTableChecksum,
    NoMadt,
    BadMadtLength,
}

impl AcpiError {
    pub fn message(self) -> &'static str {
        match self {
            AcpiError::NoRsdp => "the bootloader did not report an ACPI RSDP",
            AcpiError::BadRsdpChecksum => "the ACPI RSDP checksum is wrong",
            AcpiError::BadRsdpSignature => "the ACPI RSDP signature is wrong",
            AcpiError::NoSdt => "no RSDT and no XSDT behind the RSDP",
            AcpiError::BadTableChecksum => "an ACPI table failed its checksum",
            AcpiError::NoMadt => "no MADT: this machine cannot tell us about its APICs",
            AcpiError::BadMadtLength => "the MADT length is implausible",
        }
    }
}

/// Reads a `u64` through the direct map. Physical memory is only reachable
/// through `HHDM_BASE` once the kernel owns its page tables.
fn read_u64(phys: u64) -> u64 {
    // SAFETY: callers derive `phys` from a validated table header inside mapped
    // RAM; the direct map covers physical memory up to the memory map's top.
    unsafe { core::ptr::read_unaligned(paging::phys_to_virt(phys) as *const u64) }
}

fn read_u32(phys: u64) -> u32 {
    // SAFETY: as `read_u64`.
    unsafe { core::ptr::read_unaligned(paging::phys_to_virt(phys) as *const u32) }
}

fn read_u16(phys: u64) -> u16 {
    // SAFETY: as `read_u64`. ACPI structures are packed, so a 2-byte field can sit
    // at an odd offset inside the table.
    unsafe { core::ptr::read_unaligned(paging::phys_to_virt(phys) as *const u16) }
}

fn read_u8(phys: u64) -> u8 {
    // SAFETY: as `read_u64`.
    unsafe { core::ptr::read_unaligned(paging::phys_to_virt(phys) as *const u8) }
}

fn read_bytes(phys: u64, out: &mut [u8]) {
    for (index, slot) in out.iter_mut().enumerate() {
        *slot = read_u8(phys + index as u64);
    }
}

/// Sums a byte range and returns true when the total is zero, which is what the
/// ACPI checksum rule says: the bytes of a valid table add up to 0 mod 256.
fn checksum_ok(phys: u64, length: usize) -> bool {
    let mut sum = 0u8;
    for index in 0..length {
        sum = sum.wrapping_add(read_u8(phys + index as u64));
    }
    sum == 0
}

/// Physical address of the system description table named in the RSDP.
///
/// Revision 0 describes an RSDT with 32-bit entries; revision 2 and later add
/// the XSDT with 64-bit entries. Firmware is known to report revision 2 with a
/// zero XSDT address, so a zero there falls back to the RSDT (R7).
fn system_description_table(rsdp: u64) -> Result<(u64, bool), AcpiError> {
    let mut signature = [0u8; 8];
    read_bytes(rsdp, &mut signature);
    if u64::from_le_bytes(signature) != RSDP_SIGNATURE {
        return Err(AcpiError::BadRsdpSignature);
    }

    // The checksum covers the first 20 bytes on every revision.
    if !checksum_ok(rsdp, 20) {
        return Err(AcpiError::BadRsdpChecksum);
    }

    let revision = read_u8(rsdp + 15);
    if revision >= 2 {
        let length = read_u32(rsdp + 20) as usize;
        let xsdt = read_u64(rsdp + 24);
        if xsdt != 0 && (20..=MAX_TABLE_BYTES).contains(&length) && checksum_ok(rsdp, length) {
            return Ok((xsdt, true));
        }
    }

    let rsdt = read_u32(rsdp + 16) as u64;
    if rsdt == 0 {
        return Err(AcpiError::NoSdt);
    }
    Ok((rsdt, false))
}

/// Physical address of the MADT.
fn find_madt(rsdp: u64) -> Result<u64, AcpiError> {
    let (sdt, use_64_bit) = system_description_table(rsdp)?;

    let mut signature = [0u8; 4];
    read_bytes(sdt, &mut signature);
    if signature != RSDT_SIGNATURE && signature != XSDT_SIGNATURE {
        return Err(AcpiError::NoSdt);
    }

    let length = read_u32(sdt + 4) as usize;
    if !(36..=MAX_TABLE_BYTES).contains(&length) {
        return Err(AcpiError::BadTableChecksum);
    }
    if !checksum_ok(sdt, length) {
        return Err(AcpiError::BadTableChecksum);
    }

    let entry_size = if use_64_bit { 8 } else { 4 };
    let mut offset = 36usize;
    while offset + entry_size <= length {
        let address = if use_64_bit {
            read_u64(sdt + offset as u64)
        } else {
            read_u32(sdt + offset as u64) as u64
        };
        if address != 0 {
            read_bytes(address, &mut signature);
            if signature == MADT_SIGNATURE {
                return Ok(address);
            }
        }
        offset += entry_size;
    }

    Err(AcpiError::NoMadt)
}

/// Walks the MADT and reports the interrupt controllers.
pub fn apic_info(rsdp: u64) -> Result<ApicInfo, AcpiError> {
    if rsdp == 0 {
        return Err(AcpiError::NoRsdp);
    }

    let madt = find_madt(rsdp)?;

    let length = read_u32(madt + 4) as usize;
    if !(44..=MAX_TABLE_BYTES).contains(&length) {
        return Err(AcpiError::BadMadtLength);
    }
    // The MADT is checksummed on its own; nothing below is trusted otherwise.
    if !checksum_ok(madt, length) {
        return Err(AcpiError::BadTableChecksum);
    }

    let lapic_base = read_u32(madt + 36) as u64;
    let flags = read_u32(madt + 40);

    let mut info = ApicInfo {
        lapic_base,
        cpu_count: 0,
        apic_ids: [0; 8],
        apic_id_count: 0,
        ioapic_count: 0,
        ioapic_base: 0,
        ioapic_gsi_base: 0,
        pcat_compat: flags & 1 != 0,
        overrides: [None; 16],
    };

    // The interrupt controller structure list starts at offset 44. Every entry
    // begins with a type byte and a length byte, and the length includes the two.
    let mut offset = 44usize;
    while offset + 2 <= length {
        let kind = read_u8(madt + offset as u64);
        let entry_length = read_u8(madt + offset as u64 + 1) as usize;
        if entry_length < 2 {
            // A zero-length entry would loop forever.
            break;
        }
        match kind {
            // Processor local APIC: flags bit 0 is "enabled".
            0 if entry_length >= 8 => {
                let entry_flags = read_u32(madt + offset as u64 + 4);
                if entry_flags & 1 != 0 {
                    info.cpu_count = info.cpu_count.saturating_add(1);
                    if info.apic_id_count < info.apic_ids.len() {
                        info.apic_ids[info.apic_id_count] =
                            read_u8(madt + offset as u64 + 3);
                        info.apic_id_count += 1;
                    }
                }
            }
            // IO APIC: id, reserved, 32-bit MMIO address, global system interrupt base.
            1 if entry_length >= 12 => {
                if info.ioapic_count == 0 {
                    info.ioapic_base = read_u32(madt + offset as u64 + 4) as u64;
                    info.ioapic_gsi_base = read_u32(madt + offset as u64 + 8);
                }
                info.ioapic_count = info.ioapic_count.saturating_add(1);
            }
            // Interrupt source override: bus, source IRQ, global system interrupt,
            // flags. The bus byte is 0 for ISA, which is the only bus whose
            // numbering this kernel has an opinion about.
            2 if entry_length >= 10 => {
                let bus = read_u8(madt + offset as u64 + 2);
                let source = read_u8(madt + offset as u64 + 3) as usize;
                if bus == 0 && source < info.overrides.len() {
                    info.overrides[source] = Some(IrqOverride {
                        gsi: read_u32(madt + offset as u64 + 4) as u16,
                        flags: read_u16(madt + offset as u64 + 8),
                    });
                }
            }
            _ => {}
        }
        offset += entry_length;
    }

    Ok(info)
}

/// Prints what was found. Called once during bring-up so the serial log states
/// the machine's interrupt topology instead of leaving it to be guessed.
pub fn report(info: &ApicInfo) {
    console::print("[ofs-kernel] acpi: madt lapic ");
    console::print_hex(info.lapic_base);
    console::print(" cpus ");
    console::print_dec(info.cpu_count as u64);
    console::print(" ioapics ");
    console::print_dec(info.ioapic_count as u64);
    console::print(if info.pcat_compat {
        " pcat-compat"
    } else {
        " no-legacy-pic"
    });
    console::println("");

    // R23: the overrides, printed because a line that is not where its number says
    // is the kind of thing that is discovered late and blamed on the device.
    let mut irq = 0;
    while irq < info.overrides.len() {
        if let Some(entry) = info.overrides[irq] {
            console::print("[ofs-kernel] acpi: irq ");
            console::print_dec(irq as u64);
            console::print(" -> gsi ");
            console::print_dec(entry.gsi as u64);
            console::print(" flags ");
            console::print_hex(entry.flags as u64);
            console::println("");
        }
        irq += 1;
    }
}
