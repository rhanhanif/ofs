/*
 * Layout of an OFS user program, for this slice.
 *
 * Code and read-only data go at 0x400000; anything writable goes at 0x600000.
 * The gap is not decoration: the kernel maps memory in 2 MiB pages, and one page
 * cannot be both writable and read-only, so the two cannot share a page. Putting
 * them in different 2 MiB regions is what lets the loader give each one the
 * permission it asks for.
 *
 * 0x400000 .. 0x600000   code and read-only data  (user, executable)
 * 0x600000 .. 0x800000   data, bss                (user, writable, non-executable)
 * 0x800000 ..             stack, mapped by the kernel
 */

ENTRY(_start)

SECTIONS
{
    . = 0x400000;

    .text : {
        *(.text*)
    }

    .rodata : {
        *(.rodata*)
    }

    . = 0x600000;

    .data : {
        *(.data*)
    }

    .bss (NOLOAD) : {
        *(.bss*)
        *(COMMON)
    }

    /DISCARD/ : {
        *(.comment)
        *(.note*)
        *(.eh_frame*)
    }
}
