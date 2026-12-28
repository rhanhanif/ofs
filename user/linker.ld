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

/*
 * The two load segments are named explicitly so both GNU ld and LLD lay them out
 * the same way: one RX segment for code and read-only data, one RW segment for
 * writable data. Without PHDRS, LLD splits .text and .rodata into separate LOAD
 * segments that share a 2 MiB slot but carry different permissions, which the
 * kernel's loader rejects (it maps one 2 MiB slot with one permission set).
 */
PHDRS
{
    text PT_LOAD FLAGS(5); /* PF_R | PF_X */
    data PT_LOAD FLAGS(6); /* PF_R | PF_W */
}

SECTIONS
{
    . = 0x400000;

    .text : {
        *(.text*)
    } :text

    .rodata : {
        *(.rodata*)
    } :text

    . = 0x600000;

    .data : {
        *(.data*)
    } :data

    /* The `.bss` starts a page above `.data`, at a fixed address, for two reasons.
     * A program's writable memory is what its segments declare, and nothing else:
     * a page that no segment covers is not mapped, so an address the program has
     * not declared is a fault rather than a page of zeroes that hides the bug.
     * And the fixed address is what lets two images agree on one number -- exec's
     * marker lives in the first word of `.bss`, so both the program and the image
     * it becomes find it at the same place. */
    . = 0x601000;

    .bss (NOLOAD) : {
        *(.bss*)
        *(COMMON)
    } :data

    /DISCARD/ : {
        *(.comment)
        *(.note*)
        *(.eh_frame*)
    }
}
