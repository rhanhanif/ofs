//! Kernel page tables.
//!
//! Until this point the kernel ran on the page tables the firmware left behind,
//! which is convenient but undefined: `ExitBootServices` does not promise that
//! they stay valid, and nothing stops the firmware from mapping only part of
//! what we need. From P1 on the kernel owns its page tables.
//!
//! Address space layout chosen here (documented so the rest of the kernel can
//! rely on it):
//!
//! ```text
//! 0xFFFF_FFFF_8000_0000 .. _kernel_end   the kernel image        RW, executable
//! 0xFFFF_8000_0000_0000 .. +physical_top direct map of all RAM   RW, NX
//! ```
//!
//! There is no identity map and no window for the boot info block, the memory map
//! or the loader's stack. Those were needed only while the kernel executed at its
//! physical address; the boot stub builds a direct map before it switches, and
//! everything the kernel reads from the firmware it reads through that
//! (`specs/higher-half.md` H10, H11).
//!
//! The consequence worth stating: nothing low is mapped, so a physical address used
//! as a pointer faults here instead of quietly working.
//!
//! All mappings are 2 MiB pages. That is coarse, but it keeps the table walk
//! short (three levels instead of four) and 2 MiB granularity is enough for a
//! kernel image, a direct map and MMIO.

use core::arch::asm;

use crate::bootinfo::{BootInfo, MMAP_USABLE};
use crate::console;

/// Base of the direct physical map ("higher half direct map").
pub const HHDM_BASE: u64 = 0xFFFF_8000_0000_0000;

const HUGE_PAGE_SIZE: u64 = 2 * 1024 * 1024;
const ENTRIES: usize = 512;

/// Upper bound for the direct map. Old hardware has at most a few GiB, and a
/// cap keeps the static table pool small; anything beyond it is not mapped.
const HHDM_MAX: u64 = 64 * 1024 * 1024 * 1024;
const MIN_HHDM: u64 = 4 * 1024 * 1024 * 1024;

const PRESENT: u64 = 1 << 0;
const WRITABLE: u64 = 1 << 1;
/// Reachable from ring 3. Only meaningful together with `PRESENT`, and only on a
/// leaf entry does clearing it deny access: the CPU requires the bit at every
/// level, so a leaf without it stays kernel-only however the parents are set.
const USER: u64 = 1 << 2;
const HUGE: u64 = 1 << 7;
const NX: u64 = 1 << 63;
/// Physical address bits of a 4 KiB page-table entry.
const ADDR_MASK: u64 = 0x000F_FFFF_FFFF_F000;
/// Physical address bits of a 2 MiB entry: bits 12..20 are the reserved size
/// field of a huge page and must be zero.
const HUGE_ADDR_MASK: u64 = 0x000F_FFFF_FFE0_0000;

const PDPT_POOL: usize = 8;
const PD_POOL: usize = 96;

extern "C" {
    static _kernel_end: u8;
}

#[repr(C, align(4096))]
struct PageTable {
    entries: [u64; ENTRIES],
}

const ZERO_TABLE: PageTable = PageTable {
    entries: [0; ENTRIES],
};

static mut PML4: PageTable = ZERO_TABLE;
static mut PDPTS: [PageTable; PDPT_POOL] = [ZERO_TABLE; PDPT_POOL];
static mut PDS: [PageTable; PD_POOL] = [ZERO_TABLE; PD_POOL];
static mut PDPT_USED: usize = 0;
static mut PD_USED: usize = 0;
static mut KERNEL_ENTRIES: u64 = 0;
static mut HHDM_ENTRIES: u64 = 0;

#[derive(Debug)]
enum MapError {
    OutOfTables,
}

fn align_down(value: u64, align: u64) -> u64 {
    value & !(align - 1)
}

fn align_up(value: u64, align: u64) -> u64 {
    align_down(value.saturating_add(align - 1), align)
}

/// Turns a present page-table entry into a pointer to the table it names.
///
/// Every table is reached through the direct map, because an entry holds a
/// physical address and a pointer needs a virtual one. This used to be invisible:
/// the kernel ran at its physical address, so dereferencing an entry happened to
/// work until a table came from the frame allocator. Now it is the only way, and
/// the difference shows up as a page fault in ring 0 rather than as silence.
fn table_at(entry: u64) -> *mut PageTable {
    phys_to_virt(entry & ADDR_MASK) as *mut PageTable
}

fn table_entry(table: *mut PageTable, index: usize) -> *mut u64 {
    // `PageTable` is a single `repr(C)` array, so the table address is also the
    // address of its first entry.
    // SAFETY: callers keep `index < 512`.
    unsafe { (table as *mut u64).add(index) }
}

#[derive(Clone, Copy)]
enum Depth {
    Pdpt,
    Pd,
}

/// Returns the child table referenced by `slot`, allocating one from the matching
/// static pool when the slot is empty.
///
/// SAFETY: `slot` must point at a page-table entry we own.
unsafe fn ensure_table(slot: *mut u64, depth: Depth) -> Result<*mut PageTable, MapError> {
    let existing = *slot;
    if existing & PRESENT != 0 {
        // The entry holds a physical address; the table it names is reached
        // through the direct map, which the boot stub installed before this code
        // could run. Dereferencing the entry directly used to work because the
        // pools were at their own physical addresses, and that coincidence is
        // exactly what `specs/higher-half.md` H12 removes.
        return Ok(table_at(existing));
    }

    let base: *mut PageTable = unsafe {
        match depth {
            Depth::Pdpt => {
                if PDPT_USED >= PDPT_POOL {
                    return Err(MapError::OutOfTables);
                }
                let pool = (&raw mut PDPTS) as *mut PageTable;
                let table = pool.add(PDPT_USED);
                PDPT_USED += 1;
                table
            }
            Depth::Pd => {
                if PD_USED >= PD_POOL {
                    return Err(MapError::OutOfTables);
                }
                let pool = (&raw mut PDS) as *mut PageTable;
                let table = pool.add(PD_USED);
                PD_USED += 1;
                table
            }
        }
    };

    // USER on the intermediate levels is a gate, not a permission: the CPU
    // requires it at every level for a ring 3 access, but a leaf without it is
    // still kernel-only. Setting it here is what lets a user window reach its
    // leaves at all.
    //
    // The entry gets the pool page's *physical* address. The pools are statics in
    // the kernel image, whose virtual addresses are in the top half; writing one of
    // those into an entry would make the CPU translate a nonsense address.
    *slot = kernel_to_phys(base as u64) | PRESENT | WRITABLE | USER;
    Ok(base)
}

/// Maps one 2 MiB page. Overwrites any previous mapping of the same slot.
///
/// Both addresses must be 2 MiB aligned. The mask below has bits 12..20 clear, so
/// a physical address that was not aligned would have them silently dropped and
/// the entry would describe a different page than the caller asked for. Worse, if
/// the drop left a bit set the entry carries a reserved bit, and the CPU reports a
/// page fault on a mapping that looks present. Checking here turns both into a
/// message naming the problem.
fn map_huge(pml4: *mut PageTable, virt: u64, phys: u64, flags: u64) -> Result<(), MapError> {
    if virt & (HUGE_PAGE_SIZE - 1) != 0 || phys & (HUGE_PAGE_SIZE - 1) != 0 {
        crate::panic::panic_now("a 2 MiB page must be 2 MiB aligned at both ends");
    }
    let pml4_index = ((virt >> 39) & 0x1FF) as usize;
    let pdpt_index = ((virt >> 30) & 0x1FF) as usize;
    let pd_index = ((virt >> 21) & 0x1FF) as usize;

    // SAFETY: indices are masked to 9 bits, so they stay inside every table.
    unsafe {
        let pdpt = ensure_table(table_entry(pml4, pml4_index), Depth::Pdpt)?;
        let pd = ensure_table(table_entry(pdpt, pdpt_index), Depth::Pd)?;
        *table_entry(pd, pd_index) = (phys & HUGE_ADDR_MASK) | flags | PRESENT | HUGE;
    }
    Ok(())
}

/// Maps the kernel image: `[KERNEL_BASE + k]` for every `k` in `[0, size)`, at
/// `KERNEL_LMA + k`.
///
/// The image is executable, so unlike the direct map these pages are not `NX`.
fn map_kernel(pml4: *mut PageTable, size: u64) -> Result<u64, MapError> {
    let mut offset = 0;
    let mut count = 0;
    while offset < size {
        map_huge(
            pml4,
            crate::KERNEL_BASE + offset,
            crate::KERNEL_LMA + offset,
            PRESENT | WRITABLE | HUGE,
        )?;
        offset += HUGE_PAGE_SIZE;
        count += 1;
    }
    Ok(count)
}

/// Maps `[start, end)` physical memory at `HHDM_BASE + phys`.
fn map_direct(pml4: *mut PageTable, start: u64, end: u64) -> Result<u64, MapError> {
    let start = align_down(start, HUGE_PAGE_SIZE);
    let mut addr = start;
    let mut count = 0;
    while addr < end {
        map_huge(
            pml4,
            HHDM_BASE + addr,
            addr,
            PRESENT | WRITABLE | HUGE | NX,
        )?;
        addr += HUGE_PAGE_SIZE;
        count += 1;
    }
    Ok(count)
}

fn enable_nx() {
    const EFER: u32 = 0xC000_0080;
    const EFER_NXE: u32 = 1 << 11;
    // SAFETY: MSR 0xC0000080 is the extended feature register on every x86_64.
    unsafe {
        let mut efer: u32;
        asm!("rdmsr", in("ecx") EFER, out("eax") efer, out("edx") _, options(nostack));
        if efer & EFER_NXE == 0 {
            efer |= EFER_NXE;
            asm!("wrmsr", in("ecx") EFER, in("eax") efer, in("edx") 0u32, options(nostack));
        }
    }
}

/// Enables the per-CPU paging features every CPU needs: `CR0.WP` so a ring-0
/// write to a read-only user page faults (the copy-on-write check depends on it),
/// and `EFER.NXE` so the no-execute bits in the tables are legal.
///
/// The boot CPU calls this from `init`; an application processor calls it from
/// `ap_main`, because these are CPU state and the trampoline only sets what it
/// must set before paging comes on.
pub fn enable_cpu_features() {
    enable_nx();
    enable_write_protect();
}

fn enable_write_protect() {
    // SAFETY: toggling CR0.WP only changes permission enforcement.
    unsafe {
        let cr0: u64;
        asm!("mov {}, cr0", out(reg) cr0, options(nomem, nostack, preserves_flags));
        asm!("mov cr0, {}", in(reg) cr0 | (1 << 16), options(nomem, nostack, preserves_flags));
    }
}

pub fn kernel_end() -> u64 {
    // SAFETY: `_kernel_end` is a linker-script symbol; its address is the end of
    // the loaded image.
    (&raw const _kernel_end) as u64
}

/// Physical top of everything the kernel may touch, from the memory map.
fn physical_top(bi: &BootInfo) -> u64 {
    let mut top = 0u64;
    for entry in bi.iter_mmap() {
        let end = entry.base.saturating_add(entry.length);
        top = top.max(end);
    }
    top
}

/// Builds and installs the kernel page tables.
///
/// Two mappings and nothing else: the image in the top half, and the direct map of
/// physical memory. The boot info block, the memory map and the loader's stack are
/// reachable through the direct map like everything else, so they need no mapping
/// of their own (`specs/higher-half.md` H10, H11).
pub fn init(bi: &BootInfo) {
    let pml4 = (&raw mut PML4) as *mut PageTable;

    enable_nx();
    enable_write_protect();

    // --- the kernel image --------------------------------------------------
    // From KERNEL_BASE to the end of the loaded image, at the physical addresses
    // the loader used. The boot stub mapped a fixed 64 MiB of this; the real size
    // comes from the linker, so a kernel that grows is mapped without anybody
    // editing a constant.
    let size = kernel_end() - crate::KERNEL_BASE;
    let kernel_entries = map_kernel(pml4, size).unwrap_or_else(|_| out_of_tables());

    // The boot stub's guess must have covered the image, or the instructions that
    // got here would not have been mapped. Checking it names the problem instead of
    // leaving a silent dependency on a constant in another file.
    if size > crate::BOOT_MAPPED_BYTES {
        crate::panic::panic_now("the kernel image outgrew the boot stub's mapping");
    }

    // --- direct map -------------------------------------------------------
    let top = physical_top(bi)
        .max(bi.fb_ptr.saturating_add(bi.framebuffer_size()))
        .max(MIN_HHDM)
        .min(HHDM_MAX);
    let mut direct = map_direct(pml4, 0, top).unwrap_or_else(|_| out_of_tables());

    // A framebuffer above the cap would otherwise be unreachable; map just that
    // window so the console still works.
    let fb_end = bi.fb_ptr.saturating_add(bi.framebuffer_size());
    if bi.fb_ptr != 0 && fb_end > HHDM_MAX {
        direct += map_direct(pml4, align_down(bi.fb_ptr, HUGE_PAGE_SIZE), fb_end)
            .unwrap_or_else(|_| out_of_tables());
    }

    // SAFETY: single-threaded bring-up.
    unsafe {
        KERNEL_ENTRIES = kernel_entries;
        HHDM_ENTRIES = direct;
    }

    // --- switch -----------------------------------------------------------
    // `%cr3` wants the physical address of the top-level table. The table is a
    // static in the kernel image, whose virtual address is in the top half.
    // SAFETY: the new tables map the running code, the current stack and this
    // very function; every address used after the write is mapped.
    unsafe {
        asm!("mov cr3, {}", in(reg) kernel_to_phys(pml4 as u64), options(nostack, preserves_flags));
    }

    console::print("[ofs-kernel] paging: own tables at ");
    console::print_hex(kernel_to_phys(pml4 as u64));
    console::print(", kernel 2m pages ");
    console::print_dec(kernel_entries);
    console::print(", direct ");
    console::print_hex(HHDM_BASE);
    console::print("..");
    console::print_hex(HHDM_BASE + align_up(top, HUGE_PAGE_SIZE));
    console::print(" (");
    console::print_dec(direct);
    console::println(" pages)");

    // A frame allocated from the map must be readable through the direct map;
    // the frame allocator test in `mem::frame` relies on it, so verify here that
    // the lowest usable page is mapped.
    for entry in bi.iter_mmap() {
        if entry.kind == MMAP_USABLE && entry.length >= HUGE_PAGE_SIZE {
            let probe = HHDM_BASE + entry.base;
            // SAFETY: usable RAM, mapped by the direct map just installed.
            let value = unsafe { core::ptr::read_volatile(probe as *const u64) };
            console::print("[ofs-kernel] direct map probe at ");
            console::print_hex(probe);
            console::print(" reads ");
            console::print_hex(value);
            console::println("");
            break;
        }
    }
}

fn out_of_tables() -> u64 {
    crate::panic::panic_now("out of static page tables")
}

/// Maps an MMIO window into the direct map so the kernel can reach it.
///
/// Memory-mapped devices are not described by the firmware memory map, so the
/// direct map built in `init` stops below them: the local APIC, for instance,
/// sits at 4.17 GiB while the guaranteed region is the first 4 GiB. Callers map
/// the window they are about to touch and reach it through `phys_to_virt`.
///
/// Returns the number of 2 MiB pages added; a page that was already mapped is
/// counted too, because the window is mapped either way.
pub fn map_mmio(phys: u64, len: u64) -> u64 {
    let pml4 = (&raw mut PML4) as *mut PageTable;
    let start = align_down(phys, HUGE_PAGE_SIZE);
    let end = phys.saturating_add(len);

    let added = map_direct(pml4, start, end).unwrap_or_else(|_| out_of_tables());

    // SAFETY: single-threaded bring-up; the counter is only read for reporting.
    unsafe {
        HHDM_ENTRIES += added;
    }

    // The new entries were written while the CPU was running with the old
    // translations cached. A device register read right after this must not hit a
    // stale "not present" entry.
    flush_tlb();

    added
}

/// Temporarily identity-maps the 2 MiB page that contains `phys`.
///
/// An application processor starts in real mode below 1 MiB, and the last thing
/// its trampoline does is turn paging on. The instruction after that one is still
/// executing below 1 MiB, and this kernel maps nothing low, so without this the
/// first fetch after `CR0.PG` faults. The map exists only while APs are being
/// started and is removed by `unmap_low` once the last one is out of the
/// trampoline (`specs/smp.md` M11).
///
/// Returns the 2 MiB base that was mapped, which `unmap_low` wants back.
pub fn map_low(phys: u64) -> u64 {
    let base = align_down(phys, HUGE_PAGE_SIZE);
    let pml4 = (&raw mut PML4) as *mut PageTable;
    // Executable on purpose: the trampoline is code, and the identity map is the
    // only place it is mapped.
    if map_huge(pml4, base, base, PRESENT | WRITABLE | HUGE).is_err() {
        out_of_tables();
    }
    flush_tlb();
    base
}

/// Removes the identity map `map_low` installed.
pub fn unmap_low(base: u64) {
    assert!(base & (HUGE_PAGE_SIZE - 1) == 0, "unmap_low wants a 2 MiB base");
    let pml4 = (&raw mut PML4) as *mut PageTable;
    // SAFETY: `map_low` created all three levels on the way to this entry.
    unsafe {
        let pdpt = table_at(*table_entry(pml4, 0));
        let pd = table_at(*table_entry(pdpt, 0));
        *table_entry(pd, ((base >> 21) & 0x1FF) as usize) = 0;
    }
    flush_tlb();
}

/// Maps one 2 MiB page at `virt` to the physical page `phys`.
///
/// Both must be 2 MiB aligned; `frame::alloc_huge_zeroed` is what produces a
/// physical page that satisfies this. The virtual address is a slot the caller
/// owns, so nothing is overwritten. The page is writable and non-executable.
pub fn map_2m(virt: u64, phys: u64) {
    let pml4 = (&raw mut PML4) as *mut PageTable;
    if map_huge(pml4, virt, phys, PRESENT | WRITABLE | HUGE | NX).is_err() {
        out_of_tables();
    }
    flush_tlb();
}

/// True when every 2 MiB page covering `[start, end)` is mapped and reachable
/// from ring 3.
///
/// A pointer can be inside the user window and still point at nothing. Without
/// this check the kernel would dereference it at ring 0, take a page fault there,
/// and panic — turning a program's bad pointer into a dead machine.
pub fn user_pages_present(start: u64, end: u64) -> bool {
    walk_user_pages(start, end, false)
}

/// True when every page covering `[start, end)` is mapped, reachable from ring 3,
/// **and** writable.
///
/// A write to a present but read-only user page is the same trap as a write to an
/// unmapped one: `CR0.WP` makes the ring 0 store fault, and a kernel fault is a
/// panic. A syscall that writes into a caller's buffer therefore has to ask the
/// strict question, not the lenient one.
pub fn user_pages_writable(start: u64, end: u64) -> bool {
    walk_user_pages(start, end, true)
}

fn walk_user_pages(start: u64, end: u64, require_writable: bool) -> bool {
    if end <= start {
        return true;
    }
    // The address space that is loaded, which is not necessarily the kernel's:
    // with one table per process, validating a pointer against the kernel's
    // tables would say "mapped" for a page the running process cannot touch.
    // `%cr3` holds a physical address; a pointer needs the direct map. With the
    // kernel's own tables both numbers were the same, which hid the difference.
    let pml4 = table_at(current_pml4());
    let mut addr = page_base(start);
    while addr < end {
        let pml4_index = ((addr >> 39) & 0x1FF) as usize;
        let pdpt_index = ((addr >> 30) & 0x1FF) as usize;
        let pd_index = ((addr >> 21) & 0x1FF) as usize;

        // SAFETY: every index is masked to 9 bits, so each read stays inside its
        // table. A not-present entry short-circuits before the next level is read.
        let mapped = unsafe {
            let pml4e = *table_entry(pml4, pml4_index);
            if pml4e & (PRESENT | USER) != (PRESENT | USER) {
                false
            } else {
                let pdpt = table_at(pml4e);
                let pdpte = *table_entry(pdpt, pdpt_index);
                if pdpte & (PRESENT | USER) != (PRESENT | USER) {
                    false
                } else {
                    let pd = table_at(pdpte);
                    let pde = *table_entry(pd, pd_index);
                    if pde & (PRESENT | USER) != (PRESENT | USER) {
                        false
                    } else if pde & HUGE != 0 {
                        // A huge leaf, which is how the kernel maps itself and the
                        // direct map; no user window has one any more.
                        leaf_matches(pde, require_writable)
                    } else {
                        let pt = table_at(pde);
                        let pte = *table_entry(pt, pt_index(addr));
                        if pte & (PRESENT | USER) != (PRESENT | USER) {
                            false
                        } else {
                            leaf_matches(pte, require_writable)
                        }
                    }
                }
            }
        };

        if !mapped {
            return false;
        }
        addr += PAGE_SIZE;
    }
    true
}

/// Whether a leaf entry is usable, and writable when the caller needs that.
fn leaf_matches(leaf: u64, require_writable: bool) -> bool {
    !require_writable || leaf & WRITABLE != 0
}

/// Empties the TLB.
///
/// A mapping written into the tables is invisible to the CPU until the cached
/// translation for that page is dropped. Reloading CR3 with its own value is the
/// blunt way to do that, and correct on every x86_64 without counting pages.
fn flush_tlb() {
    // SAFETY: reloading CR3 with its own value only invalidates TLB entries.
    //
    // `nomem` is deliberately absent. Reloading CR3 has no memory *operand*, but it
    // does publish every page-table store made before it, so it must act as a
    // compiler barrier: with `nomem` the optimiser is free to hoist a later store
    // into the window it was just mapped, and the result is a page fault on a page
    // that is present in the tables.
    unsafe {
        let cr3: u64;
        asm!("mov {}, cr3", out(reg) cr3, options(nostack, preserves_flags));
        asm!("mov cr3, {}", in(reg) cr3, options(nostack, preserves_flags));
    }
}

// --- Page-table primitives for per-process address spaces -------------------
//
// A process's tables are allocated from the frame allocator, so they live above
// the kernel image and are reached through the direct map, not by their identity.
// These helpers are the only place outside this module that may read or write a
// page-table entry, so the bit layout stays in one file.
//
// Requirements: `specs/scheduler.md` S1, S2.

/// Flags an entry may carry, as the caller spells them.
pub const ENTRY_PRESENT: u64 = PRESENT;
pub const ENTRY_WRITABLE: u64 = WRITABLE;
pub const ENTRY_USER: u64 = USER;
/// No-execute: what every page that is not code carries.
pub const ENTRY_NX: u64 = NX;
/// Present, writable and user: what a pointer to a child table carries.
pub const ENTRY_TABLE: u64 = PRESENT | WRITABLE | USER;

/// One 4 KiB page.
pub const PAGE_SIZE: u64 = 4096;

/// Physical address of the kernel's own top-level table.
///
/// Physical, not virtual: every caller either loads it into `%cr3` or walks it with
/// [`table_get`], and both want the number the CPU wants.
pub fn kernel_pml4() -> u64 {
    kernel_to_phys((&raw mut PML4) as u64)
}

/// Reads entry `index` of the table at physical address `table`.
///
/// Both the kernel's tables and a process's are reached the same way: the argument
/// is physical and the direct map turns it into something a load can use.
pub fn table_get(table: u64, index: usize) -> u64 {
    assert!(index < ENTRIES, "page-table index out of range");
    // SAFETY: the direct map covers every frame the allocator hands out, and the
    // kernel's own tables are inside it too.
    unsafe { core::ptr::read_volatile((phys_to_virt(table) as *const u64).add(index)) }
}

/// Writes entry `index` of the table at physical address `table`.
pub fn table_set(table: u64, index: usize, value: u64) {
    assert!(index < ENTRIES, "page-table index out of range");
    // SAFETY: as `table_get`; the caller owns the table it names.
    unsafe { core::ptr::write_volatile((phys_to_virt(table) as *mut u64).add(index), value) }
}

/// Builds a 4 KiB leaf entry for the physical page `phys`.
pub fn page_entry(phys: u64, flags: u64) -> u64 {
    (phys & ADDR_MASK) | flags | PRESENT
}

/// The physical address an entry points at.
pub const fn entry_addr(entry: u64) -> u64 {
    entry & ADDR_MASK
}

/// Index into the page directory of the 2 MiB page containing `virt`.
pub const fn pd_index(virt: u64) -> usize {
    ((virt >> 21) & 0x1FF) as usize
}

/// Index into a page table of the 4 KiB page containing `virt`.
pub const fn pt_index(virt: u64) -> usize {
    ((virt >> 12) & 0x1FF) as usize
}

/// Base address of the 4 KiB page containing `address`.
///
/// A page is the unit the window is made of (`specs/cow.md` §3.1); a frame is the
/// physical thing a page maps, which is why the allocator's functions say frame
/// and the address helpers say page.
pub const fn page_base(address: u64) -> u64 {
    address & !(PAGE_SIZE - 1)
}

/// Loads `cr3`, which switches address space and flushes the TLB.
///
/// SAFETY: the caller must pass a table that maps the code, stack and data it is
/// about to use.
pub unsafe fn load_cr3(cr3: u64) {
    asm!("mov cr3, {}", in(reg) cr3, options(nostack, preserves_flags));
}

/// Flushes the TLB for the address space that is loaded.
///
/// Called after a mapping is written into the space that is running, which is the
/// case for every fill and every copy: the CPU may have cached the not-present
/// translation that the write just replaced.
pub fn flush_tlb_current() {
    flush_tlb();
}

/// Physical address of the table the CPU is currently using.
pub fn current_pml4() -> u64 {
    let cr3: u64;
    // SAFETY: reading %cr3 has no side effects.
    unsafe { asm!("mov {}, cr3", out(reg) cr3, options(nomem, nostack, preserves_flags)) };
    cr3 & ADDR_MASK
}

/// Base address of the 2 MiB slot containing `address`.
///
/// The window is three slots, and the microarchitecture's own name for a 2 MiB
/// mapping is a huge page; this kernel calls it a slot wherever an address is
/// involved, because it is also the unit of permissions in the loader.
pub const fn slot_base(address: u64) -> u64 {
    address & !(HUGE_PAGE_SIZE - 1)
}

/// Translates a physical address to the direct map.
pub const fn phys_to_virt(phys: u64) -> u64 {
    HHDM_BASE + phys
}

/// Translates a direct-map address back to physical memory.
pub const fn virt_to_phys(virt: u64) -> u64 {
    virt - HHDM_BASE
}

/// Translates a kernel-image address back to physical memory.
///
/// The kernel is not in the direct map: it is linked at `KERNEL_BASE` and loaded
/// at `KERNEL_LMA`, a fixed distance apart. Two translations exist because the two
/// mappings exist, and mixing them is the mistake this slice is about.
pub const fn kernel_to_phys(virt: u64) -> u64 {
    virt - crate::KERNEL_OFFSET
}

/// Kernel-image pages mapped, and direct-map pages mapped.
///
/// Neither number counts an identity mapping: there is none. The first is the 2 MiB
/// pages the image occupies in the top half, and a boot that prints anything else
/// has mapped something it was not asked to.
pub fn stats() -> (u64, u64) {
    // SAFETY: plain reads of counters written once during init.
    unsafe { (KERNEL_ENTRIES, HHDM_ENTRIES) }
}
