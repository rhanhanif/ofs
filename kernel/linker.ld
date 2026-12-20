/* OFS kernel link script.
 *
 * The kernel is linked in the top 2 GiB of the address space and loaded at a
 * 2 MiB-aligned physical address. Both ends are 2 MiB aligned on purpose: the
 * kernel is mapped with 2 MiB pages, and a mapping is only congruent if the
 * virtual and physical bases agree modulo the page size.
 *
 * The entry point is the *physical* address of the first byte, not its linked
 * address, because at that moment nothing maps the linked one. The boot stub that
 * lives there builds the first page table and jumps to the high half; see
 * specs/higher-half.md.
 *
 * `AT(...)` on every output section keeps the physical layout contiguous while the
 * virtual addresses are in the top half.
 */

ENTRY(_start_physical)

KERNEL_BASE   = 0xFFFFFFFF80000000;
KERNEL_LMA    = 0x0000000000200000;
KERNEL_OFFSET = KERNEL_BASE - KERNEL_LMA;

SECTIONS
{
    . = KERNEL_BASE;

    .text : AT(ADDR(.text) - KERNEL_OFFSET)
    {
        KEEP(*(.text.boot))
        *(.text .text.*)
    }

    .rodata : AT(ADDR(.rodata) - KERNEL_OFFSET)
    {
        *(.rodata .rodata.*)
    }

    .data : AT(ADDR(.data) - KERNEL_OFFSET)
    {
        *(.data .data.*)
    }

    .bss : AT(ADDR(.bss) - KERNEL_OFFSET)
    {
        *(COMMON)
        *(.bss .bss.*)
        . = ALIGN(4096);
    }

    /DISCARD/ :
    {
        *(.eh_frame)
        *(.note .note.*)
        *(.comment)
    }

    _kernel_end = .;
}

/* What the ELF header must name: the loaders copy to p_paddr and jump to e_entry. */
_start_physical = KERNEL_LMA;
