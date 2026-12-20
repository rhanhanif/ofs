/* OFS kernel link script.
 *
 * Physical load address is 1 MiB, which keeps the image clear of the real-mode
 * and VGA regions and inside the first 4 GiB identity map that the firmware
 * leaves behind. The bootloader copies PT_LOAD segments to p_paddr, so the
 * image must be non-PIE and its virtual addresses must equal its physical
 * addresses for now (see specs/boot-protocol.md).
 */

ENTRY(_start)

SECTIONS
{
    . = 0x100000;

    .text : ALIGN(4096)
    {
        KEEP(*(.text.entry))
        *(.text .text.*)
    }

    .rodata : ALIGN(4096)
    {
        *(.rodata .rodata.*)
    }

    .data : ALIGN(4096)
    {
        *(.data .data.*)
    }

    .bss : ALIGN(4096)
    {
        *(COMMON)
        *(.bss .bss.*)
    }

    /DISCARD/ :
    {
        *(.eh_frame)
        *(.note .note.*)
        *(.comment)
    }

    _kernel_end = .;
}
