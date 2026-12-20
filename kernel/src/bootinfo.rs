//! Boot info block, as defined by specs/boot-protocol.md §2–§3.

pub const BOOT_MAGIC: u32 = 0x4F46_5342; // "OFSB"
pub const BOOT_VERSION: u16 = 0x0001;
pub const BOOT_INFO_SIZE: usize = 0xC0;

/// Memory map entry types, as defined by specs/boot-protocol.md §3. The whole set
/// is declared here so that every consumer compares against a name instead of a
/// literal; slices that do not need a type yet still see it documented.
pub const MMAP_USABLE: u32 = 1;
#[allow(dead_code)]
pub const MMAP_RESERVED: u32 = 2;
#[allow(dead_code)]
pub const MMAP_ACPI_RECLAIM: u32 = 3;
#[allow(dead_code)]
pub const MMAP_ACPI_NVS: u32 = 4;
#[allow(dead_code)]
pub const MMAP_UNUSABLE: u32 = 5;
#[allow(dead_code)]
pub const MMAP_BOOTLOADER: u32 = 6;
#[allow(dead_code)]
pub const MMAP_KERNEL: u32 = 7;
#[allow(dead_code)]
pub const MMAP_FRAMEBUFFER: u32 = 8;

#[repr(C)]
pub struct BootInfo {
    pub magic: u32,
    pub version: u16,
    pub flags: u16,
    pub size: u32,
    pub checksum: u32,
    pub mmap_ptr: u64,
    pub mmap_count: u32,
    pub mmap_entry_size: u32,
    pub fb_ptr: u64,
    pub fb_width: u32,
    pub fb_height: u32,
    pub fb_pitch: u32,
    pub fb_bpp: u32,
    pub fb_format: u32,
    pub fb_flags: u32,
    pub acpi_rsdp: u64,
    pub smbios_ptr: u64,
    pub cmdline_ptr: u64,
    pub cmdline_len: u32,
    pub boot_drive: u32,
    pub initrd_ptr: u64,
    pub initrd_len: u64,
    pub kernel_phys_base: u64,
    pub kernel_phys_end: u64,
    pub reserved: [u8; 64],
}

const _: () = assert!(core::mem::size_of::<BootInfo>() == BOOT_INFO_SIZE);

/// A single memory map descriptor. 48 bytes, matching the firmware stride.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MmapEntry {
    pub base: u64,
    pub length: u64,
    pub kind: u32,
    pub attr: u32,
    pub reserved: [u8; 24],
}

const _: () = assert!(core::mem::size_of::<MmapEntry>() == 48);

pub fn crc32c(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0x82F6_3B78 & mask);
        }
    }
    !crc
}

#[derive(Debug)]
pub enum BootInfoError {
    Magic(u32),
    Version(u16),
    Size(u32),
    Checksum,
}

impl BootInfo {
    /// Validates the block in place, per specs/boot-protocol.md §6.
    pub fn validate(&self) -> Result<(), BootInfoError> {
        if self.magic != BOOT_MAGIC {
            return Err(BootInfoError::Magic(self.magic));
        }
        if self.version > BOOT_VERSION {
            return Err(BootInfoError::Version(self.version));
        }
        if (self.size as usize) < BOOT_INFO_SIZE {
            return Err(BootInfoError::Size(self.size));
        }

        let mut bytes = [0u8; BOOT_INFO_SIZE];
        // SAFETY: `self` is valid for BOOT_INFO_SIZE bytes; the size field was
        // checked above and the caller obtained it from the loader.
        unsafe {
            core::ptr::copy_nonoverlapping(
                self as *const BootInfo as *const u8,
                bytes.as_mut_ptr(),
                BOOT_INFO_SIZE,
            );
        }
        let expected = self.checksum;
        bytes[0x0C..0x10].fill(0);
        if crc32c(&bytes) != expected {
            return Err(BootInfoError::Checksum);
        }
        Ok(())
    }

    pub fn iter_mmap(&self) -> MmapIter<'_> {
        MmapIter { info: self, index: 0 }
    }

    pub fn framebuffer_size(&self) -> u64 {
        (self.fb_pitch as u64).saturating_mul(self.fb_height as u64)
    }
}

pub struct MmapIter<'a> {
    info: &'a BootInfo,
    index: usize,
}

impl<'a> Iterator for MmapIter<'a> {
    type Item = MmapEntry;

    fn next(&mut self) -> Option<MmapEntry> {
        if self.index >= self.info.mmap_count as usize {
            return None;
        }
        let stride = self.info.mmap_entry_size as usize;
        let offset = self.index * stride;
        self.index += 1;
        // `mmap_ptr` is a physical address the loader wrote; the kernel has no
        // identity map any more, so it is reached through the direct map like
        // every other physical address (`specs/higher-half.md` H9, H10).
        //
        // SAFETY: the loader guarantees mmap_count descriptors of
        // mmap_entry_size bytes at mmap_ptr, and the direct map covers that RAM.
        Some(unsafe {
            let base = crate::mem::paging::phys_to_virt(self.info.mmap_ptr) as *const u8;
            core::ptr::read_unaligned(base.add(offset) as *const MmapEntry)
        })
    }
}
