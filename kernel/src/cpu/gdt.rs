//! Global descriptor table, task state segment and the IST stacks.
//!
//! The kernel keeps its own GDT from the very first instruction it controls. The
//! firmware's GDT works, but it is neither documented nor guaranteed to survive
//! `ExitBootServices`, and the TSS is required before we can take a double fault
//! on a known-good stack.
//!
//! Selector layout (fixed; the syscall/sysret setup in P1 depends on it):
//!
//! | selector | contents                                  |
//! |----------|-------------------------------------------|
//! | `0x00`   | null                                      |
//! | `0x08`   | ring 0 code, 64-bit                       |
//! | `0x10`   | ring 0 data                               |
//! | `0x18`   | ring 3 data (selector `0x1B`)             |
//! | `0x20`   | ring 3 code (selector `0x23`)             |
//! | `0x28`   | TSS (16-byte system descriptor)           |

use core::arch::asm;

pub const KERNEL_CODE: u16 = 0x08;
pub const KERNEL_DATA: u16 = 0x10;
/// Ring 3 data selector (used once user mode exists).
#[allow(dead_code)]
pub const USER_DATA: u16 = 0x18;
/// Ring 3 code selector (used once user mode exists).
#[allow(dead_code)]
pub const USER_CODE: u16 = 0x20;
pub const TSS_SELECTOR: u16 = 0x28;

const GDT_ENTRIES: usize = 7;

/// IST index (1-based in the TSS, 0 means "no IST") for each stack.
const IST_DOUBLE_FAULT: u8 = 1;
const IST_NMI: u8 = 2;
const IST_MACHINE_CHECK: u8 = 3;

const IST_STACK_SIZE: usize = 16 * 1024;

#[repr(C, packed)]
struct DescriptorTablePointer {
    limit: u16,
    base: u64,
}

#[repr(C, packed)]
struct TaskStateSegment {
    reserved0: u32,
    rsp: [u64; 3],
    reserved1: u64,
    ist: [u64; 7],
    reserved2: u64,
    reserved3: u16,
    iomap_base: u16,
}

const _: () = assert!(core::mem::size_of::<TaskStateSegment>() == 104);

static mut TSS: TaskStateSegment = TaskStateSegment {
    reserved0: 0,
    rsp: [0; 3],
    reserved1: 0,
    ist: [0; 7],
    reserved2: 0,
    reserved3: 0,
    // No I/O permission bitmap: the offset must be past the TSS limit.
    iomap_base: 104,
};

#[repr(C, align(16))]
struct Stack([u8; IST_STACK_SIZE]);

static mut IST_STACKS: [Stack; 3] = [
    Stack([0; IST_STACK_SIZE]),
    Stack([0; IST_STACK_SIZE]),
    Stack([0; IST_STACK_SIZE]),
];

static mut GDT: [u64; GDT_ENTRIES] = [0; GDT_ENTRIES];

/// 64-bit code segment: present, ring `dpl`, long mode (L=1), 4 KiB granularity.
const fn code_descriptor(dpl: u64) -> u64 {
    let access = 0x9A | (dpl << 5);
    (0xF << 48) | (access << 40) | (0xA << 52) | 0xFFFF
}

/// 64-bit data segment: present, ring `dpl`, writable. L must be 0 for data.
const fn data_descriptor(dpl: u64) -> u64 {
    let access = 0x92 | (dpl << 5);
    (0xF << 48) | (access << 40) | (0xC << 52) | 0xFFFF
}

fn tss_descriptor(base: u64, limit: u32) -> (u64, u64) {
    let limit = limit as u64;
    let low = (limit & 0xFFFF)
        | ((base & 0xFFFF) << 16)
        | (((base >> 16) & 0xFF) << 32)
        // Access: present, type 0x9 = available 64-bit TSS.
        | (0x89 << 40)
        | (((limit >> 16) & 0xF) << 48)
        | (((base >> 24) & 0xFF) << 56);
    let high = base >> 32;
    (low, high)
}

fn tss() -> *mut TaskStateSegment {
    // SAFETY: the TSS is a single static and only mutated during init.
    &raw mut TSS
}

/// Sets the ring 0 stack the CPU switches to when it takes an interrupt from
/// ring 3. Unused until user mode exists, but the field must be sane.
pub fn set_kernel_stack(top: u64) {
    // SAFETY: exclusive access during bring-up.
    unsafe {
        (*tss()).rsp[0] = top;
    }
}

pub fn init() {
    let tss_base = tss() as u64;
    let tss_limit = core::mem::size_of::<TaskStateSegment>() as u32 - 1;

    // SAFETY: every pointer below refers to a static in this module; there is no
    // concurrency during bring-up.
    unsafe {
        let stacks = &raw mut IST_STACKS;
        for i in 0..3 {
            let base = (*stacks)[i].0.as_mut_ptr() as u64;
            (*tss()).ist[i] = base + IST_STACK_SIZE as u64;
        }

        let gdt = &raw mut GDT;
        (*gdt)[0] = 0;
        (*gdt)[1] = code_descriptor(0);
        (*gdt)[2] = data_descriptor(0);
        (*gdt)[3] = data_descriptor(3);
        (*gdt)[4] = code_descriptor(3);
        let (low, high) = tss_descriptor(tss_base, tss_limit);
        (*gdt)[5] = low;
        (*gdt)[6] = high;

        let pointer = DescriptorTablePointer {
            limit: (core::mem::size_of::<[u64; GDT_ENTRIES]>() - 1) as u16,
            base: gdt as u64,
        };
        asm!("lgdt [{}]", in(reg) &raw const pointer, options(nostack, preserves_flags));

        // Reload CS with a far return: there is no `mov cs, ...`.
        asm!(
            "push {selector}",
            "lea {target}, [rip + 2f]",
            "push {target}",
            "retfq",
            "2:",
            selector = in(reg) KERNEL_CODE as u64,
            target = out(reg) _,
            options(preserves_flags),
        );
        asm!(
            "mov ds, {0:x}",
            "mov es, {0:x}",
            "mov ss, {0:x}",
            "mov fs, {0:x}",
            "mov gs, {0:x}",
            in(reg) KERNEL_DATA,
            options(nostack, preserves_flags),
        );
        asm!("ltr {0:x}", in(reg) TSS_SELECTOR, options(nostack, preserves_flags));
    }

    crate::console::print("[ofs-kernel] gdt loaded, tss at ");
    crate::console::print_hex(tss_base);
    crate::console::println(" with 3 ist stacks of 16 KiB");
}

/// IST index to program into an interrupt gate, exposed for the IDT.
pub fn ist_for(vector: usize) -> u8 {
    match vector {
        2 => IST_NMI,
        8 => IST_DOUBLE_FAULT,
        18 => IST_MACHINE_CHECK,
        _ => 0,
    }
}
