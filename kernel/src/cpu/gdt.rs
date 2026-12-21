//! Global descriptor table, task state segment and the IST stacks.
//!
//! The kernel keeps its own GDT from the very first instruction it controls. The
//! firmware's GDT works, but it is neither documented nor guaranteed to survive
//! `ExitBootServices`, and the TSS is required before we can take a double fault
//! on a known-good stack.
//!
//! There is one GDT, one TSS and one set of IST stacks **per CPU**. The selector
//! numbers are identical on every CPU — code and data descriptors do not differ —
//! but the TSS descriptor's base is a physical address, so two CPUs cannot share
//! one descriptor and still have their own `rsp0` (`specs/smp.md` M12).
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

use crate::cpu::percpu::MAX_CPUS;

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

const EMPTY_TSS: TaskStateSegment = TaskStateSegment {
    reserved0: 0,
    rsp: [0; 3],
    reserved1: 0,
    ist: [0; 7],
    reserved2: 0,
    reserved3: 0,
    // No I/O permission bitmap: the offset must be past the TSS limit.
    iomap_base: 104,
};

static mut TSSES: [TaskStateSegment; MAX_CPUS] = [EMPTY_TSS; MAX_CPUS];

#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct Stack([u8; IST_STACK_SIZE]);

const EMPTY_STACK: Stack = Stack([0; IST_STACK_SIZE]);

static mut IST_STACKS: [[Stack; 3]; MAX_CPUS] = [[EMPTY_STACK; 3]; MAX_CPUS];

static mut GDTS: [[u64; GDT_ENTRIES]; MAX_CPUS] = [[0; GDT_ENTRIES]; MAX_CPUS];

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

/// Sets the ring 0 stack this CPU switches to when it takes an interrupt from
/// ring 3. Per CPU: two CPUs in ring 3 at once must land on two stacks.
pub fn set_kernel_stack(top: u64) {
    let cpu = crate::cpu::percpu::this() as usize;
    // SAFETY: the running CPU writes its own TSS.
    unsafe {
        let tsses = &raw mut TSSES;
        (*tsses)[cpu].rsp[0] = top;
    }
}

/// Builds and loads CPU 0's descriptors. Reports, as every boot step does.
pub fn init() {
    init_for(0);
    crate::console::print("[ofs-kernel] gdt loaded, tss at ");
    crate::console::print_hex(tss_base(0));
    crate::console::println(" with 3 ist stacks of 16 KiB");
}

/// Address of CPU `cpu`'s TSS. Per CPU because `rsp0` is: two CPUs in ring 3
/// at once must land on two different stacks (`specs/smp.md` M12).
pub fn tss_base(cpu: usize) -> u64 {
    assert!(cpu < MAX_CPUS, "gdt: cpu index out of range");
    // SAFETY: the array is a static and `cpu` is in range.
    core::ptr::addr_of_mut!(TSSES) as u64 + (cpu * core::mem::size_of::<TaskStateSegment>()) as u64
}

/// Top of the IST stack CPU `cpu`'s TSS actually points at, for `slot` 0..3.
///
/// Reads the TSS rather than recomputing the address, so the self test checks
/// what `init_for` wired into the hardware structures and not what the helper
/// would have computed (`specs/smp.md` M12).
pub fn ist_stack_top(cpu: usize, slot: usize) -> u64 {
    assert!(cpu < MAX_CPUS, "gdt: cpu index out of range");
    assert!(slot < 3, "gdt: ist slot out of range");
    // SAFETY: the array is a static and both indices are in range.
    unsafe {
        let tsses = &raw const TSSES;
        (*tsses)[cpu].ist[slot]
    }
}

/// Builds and loads the descriptor tables for one CPU.
///
/// Identical selectors on every CPU, different TSS base: an AP calls this before
/// it takes its first interrupt (`specs/smp.md` M12).
pub fn init_for(cpu: usize) {
    assert!(cpu < MAX_CPUS, "gdt: cpu index out of range");
    let base = tss_base(cpu);
    let limit = core::mem::size_of::<TaskStateSegment>() as u32 - 1;

    // SAFETY: every pointer below refers to a static in this module. The boot CPU
    // prepares an AP's block before that AP exists; an AP writes only its own.
    unsafe {
        let stacks = &raw mut IST_STACKS;
        let tsses = &raw mut TSSES;
        for i in 0..3 {
            let stack = (*stacks)[cpu][i].0.as_mut_ptr() as u64;
            (*tsses)[cpu].ist[i] = stack + IST_STACK_SIZE as u64;
        }

        let gdts = &raw mut GDTS;
        let gdt = &mut (*gdts)[cpu];
        gdt[0] = 0;
        gdt[1] = code_descriptor(0);
        gdt[2] = data_descriptor(0);
        gdt[3] = data_descriptor(3);
        gdt[4] = code_descriptor(3);
        let (low, high) = tss_descriptor(base, limit);
        gdt[5] = low;
        gdt[6] = high;

        let pointer = DescriptorTablePointer {
            limit: (core::mem::size_of::<[u64; GDT_ENTRIES]>() - 1) as u16,
            base: gdt.as_ptr() as u64,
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

    // Loading the selector above cleared this CPU's `%gs` base: in long mode a
    // `mov gs` reloads the descriptor and zeroes the base until the MSR is
    // written again. Putting the per-CPU base back here, after the reload, is
    // what makes `init_for` leave `%gs` pointing at this CPU's block no matter
    // what the caller did before (`specs/smp.md` M12).
    crate::cpu::percpu::set_base(cpu);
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
