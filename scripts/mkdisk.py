#!/usr/bin/env python3
"""Writes the disk image the boot test attaches: a GPT disk with an OFSFS partition.

This is the host-side reference implementation of the two formats the kernel reads
(`specs/block.md` §5, `specs/ofsfs.md` §5). Until the kernel has a writer, it is the
only thing that produces them, and the test reads the image twice -- once from the
host here, and once from the kernel -- so that a disagreement between the two is a
failure and not a mystery.

The superblock's checksum field is written as zero, deliberately: the commit that
verifies the checksum (F5) writes it, and an image that carried a hash nothing had
checked would be a claim this repository cannot make yet.

Usage: scripts/mkdisk.py --path build/disk.img [--mib 16]
"""

import argparse
import struct
import uuid

# `6f66732d-6673-7631-0000-000000000001`: this project's own type GUID, registered
# nowhere and read only by this kernel (`specs/block.md` §6).
OFSFS_TYPE = uuid.UUID("6f66732d-6673-7631-0000-000000000001")
# A fixed filesystem UUID, so two runs produce the same image and a log line can be
# compared between them.
OFSFS_UUID = uuid.UUID("0f535953-0001-4000-8000-0f5359530001")
DISK_GUID = uuid.UUID("0f535953-0002-4000-8000-0f5359530002")

SECTOR = 512
BLOCK = 65536
GPT_ENTRIES = 128
GPT_ENTRY_SIZE = 128
# LBA 0 MBR, LBA 1 header, LBA 2..33 the entry array, so the first usable sector is
# 34: the number the GPT specification computes for 512-byte sectors.
FIRST_USABLE = 34


def crc32_table() -> list[int]:
    table = []
    for value in range(256):
        crc = value
        for _ in range(8):
            crc = (crc >> 1) ^ (0xEDB88320 if crc & 1 else 0)
        table.append(crc)
    return table


TABLE = crc32_table()


def crc32(data: bytes) -> int:
    crc = 0xFFFFFFFF
    for byte in data:
        crc = TABLE[(crc ^ byte) & 0xFF] ^ (crc >> 8)
    return crc ^ 0xFFFFFFFF


def protective_mbr(disk_sectors: int) -> bytes:
    """LBA 0: one entry of type 0xEE covering the disk, and the boot signature."""
    mbr = bytearray(SECTOR)
    entry = 446
    # Status 0x00: not bootable. The start CHS is 0/0/2, the conventional value for
    # LBA 1; an all-zero CHS is what some tools treat as an empty entry.
    mbr[entry] = 0x00
    mbr[entry + 1:entry + 4] = bytes([0x00, 0x02, 0x00])
    mbr[entry + 4] = 0xEE
    mbr[entry + 5:entry + 8] = bytes([0xFF, 0xFF, 0xFF])
    mbr[entry + 8:entry + 12] = struct.pack("<I", 1)
    # The entry covers the disk from LBA 1 onward, capped at what a 32-bit field
    # holds; the header's `alternate_lba` is what actually locates the backup.
    mbr[entry + 12:entry + 16] = struct.pack("<I", min(disk_sectors - 1, 0xFFFFFFFF))
    mbr[510:512] = b"\x55\xaa"
    return bytes(mbr)


def entry_array(first_lba: int, last_lba: int, unique: uuid.UUID) -> bytes:
    array = bytearray(GPT_ENTRIES * GPT_ENTRY_SIZE)
    base = 0
    array[base:base + 16] = OFSFS_TYPE.bytes_le
    array[base + 16:base + 32] = unique.bytes_le
    array[base + 32:base + 40] = struct.pack("<Q", first_lba)
    array[base + 40:base + 48] = struct.pack("<Q", last_lba)
    array[base + 48:base + 56] = struct.pack("<Q", 0)
    name = "OFSFS".encode("utf-16-le")
    array[base + 56:base + 56 + len(name)] = name
    return bytes(array)


def header(my_lba: int, alternate: int, first_usable: int, last_usable: int,
           disk_guid: uuid.UUID, entry_lba: int, entries: bytes) -> bytes:
    body = bytearray(92)
    body[0:8] = b"EFI PART"
    body[8:12] = struct.pack("<I", 0x00010000)
    body[12:16] = struct.pack("<I", 92)
    # body[16:20] is the CRC, zero while it is computed.
    body[20:24] = struct.pack("<I", 0)
    body[24:32] = struct.pack("<Q", my_lba)
    body[32:40] = struct.pack("<Q", alternate)
    body[40:48] = struct.pack("<Q", first_usable)
    body[48:56] = struct.pack("<Q", last_usable)
    body[56:72] = disk_guid.bytes_le
    body[72:80] = struct.pack("<Q", entry_lba)
    body[80:84] = struct.pack("<I", GPT_ENTRIES)
    body[84:88] = struct.pack("<I", GPT_ENTRY_SIZE)
    body[88:92] = struct.pack("<I", crc32(entries))
    body[16:20] = struct.pack("<I", crc32(bytes(body)))
    sector = bytearray(SECTOR)
    sector[:92] = body
    return bytes(sector)


def superblock(partition_sectors: int, generation: int) -> bytes:
    """A 64 KiB block: the superblock of `specs/ofsfs.md` §5, checksum zeroed."""
    block = bytearray(BLOCK)
    # 0..16 is the checksum, left zero: see the module docstring.
    block[16:24] = b"OFSFS\r\n\x00"
    block[24:28] = struct.pack("<I", 1)
    block[28:32] = struct.pack("<I", BLOCK)
    block[32:40] = struct.pack("<Q", partition_sectors * SECTOR // BLOCK)
    block[40:48] = struct.pack("<Q", generation)
    # No trees yet: every root is 0, which the format defines as an empty tree.
    for offset in (48, 56, 64, 72):
        block[offset:offset + 8] = struct.pack("<Q", 0)
    block[80:96] = OFSFS_UUID.bytes_le
    block[96:104] = struct.pack("<Q", 0)
    block[104:112] = struct.pack("<Q", generation)
    return bytes(block)


DAMAGE = ("none", "header-crc", "entries-crc", "signature", "no-protective-mbr",
          "no-primary-header", "entry-past-end")


def damage(image: bytearray, what: str, disk_sectors: int) -> None:
    """Makes one specific thing wrong, so the kernel's refusal of it can be seen.

    Each of these is a case `specs/block.md` P1/P2/P4 name as "must be refused", and
    a refusal no test has ever triggered is a branch whose behaviour is unknown.
    """
    if what == "none":
        return
    last_lba = disk_sectors - 1
    if what == "header-crc":
        # One byte of the primary header's signature changed without the CRC being
        # recomputed: the CRC must catch it before any field is believed.
        image[SECTOR + 30] ^= 0xFF
        return
    if what == "entries-crc":
        # A type GUID changed in the entry array: the array's own CRC is what says so.
        image[2 * SECTOR + 5] ^= 0xFF
        return
    if what == "signature":
        image[SECTOR:SECTOR + 8] = b"EFI PARX"
        return
    if what == "no-protective-mbr":
        # An MBR whose first entry is an ordinary 0x83 Linux partition: this is not a
        # GPT disk, and a reader that believed the header anyway would be reading a
        # sector that happens to look like one.
        image[446 + 4] = 0x83
        return
    if what == "no-primary-header":
        # The primary header zeroed, so only the backup can be used. This is the case
        # F2/P2 exists for, and the one that must *succeed* by falling back.
        image[SECTOR:2 * SECTOR] = bytes(SECTOR)
        return
    if what == "entry-past-end":
        # The one used entry claims to run past the last sector. The kernel must skip
        # it and say so, not clamp it into a partition that is not there.
        at = 2 * SECTOR + 40
        image[at:at + 8] = struct.pack("<Q", last_lba + 1000)
        # The array changed, so its CRC has to be recomputed or the earlier check
        # would be the one that fires and this case would never be reached.
        entries = bytes(image[2 * SECTOR:2 * SECTOR + GPT_ENTRIES * GPT_ENTRY_SIZE])
        header = bytearray(image[SECTOR:SECTOR + SECTOR])
        header[88:92] = struct.pack("<I", crc32(entries))
        header[16:20] = b"\x00\x00\x00\x00"
        header[16:20] = struct.pack("<I", crc32(bytes(header[:92])))
        image[SECTOR:2 * SECTOR] = header
        return
    raise SystemExit(f"mkdisk: unknown damage {what}")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--path", required=True)
    parser.add_argument("--mib", type=int, default=16)
    parser.add_argument("--partition-mib", type=int, default=8)
    parser.add_argument("--damage", choices=DAMAGE, default="none",
                        help="write the image with one thing deliberately wrong")
    arguments = parser.parse_args()

    disk_sectors = arguments.mib * 1024 * 1024 // SECTOR
    last_lba = disk_sectors - 1
    # The backup entry array sits just below the backup header, which is the last
    # sector; `last_usable` is what is left between them and the primary copies.
    backup_entry_lba = last_lba - (GPT_ENTRIES * GPT_ENTRY_SIZE // SECTOR)
    last_usable = backup_entry_lba - 1

    partition_sectors = arguments.partition_mib * 1024 * 1024 // SECTOR
    first = FIRST_USABLE
    last = first + partition_sectors - 1
    if last > last_usable:
        raise SystemExit("the partition does not fit the disk")

    entries = entry_array(first, last, uuid.UUID("0f535953-0003-4000-8000-0f5359530003"))

    image = bytearray(disk_sectors * SECTOR)
    image[0:SECTOR] = protective_mbr(disk_sectors)
    image[SECTOR:2 * SECTOR] = header(1, last_lba, FIRST_USABLE, last_usable,
                                      DISK_GUID, 2, entries)
    image[2 * SECTOR:2 * SECTOR + len(entries)] = entries
    image[backup_entry_lba * SECTOR:backup_entry_lba * SECTOR + len(entries)] = entries
    image[last_lba * SECTOR:(last_lba + 1) * SECTOR] = header(
        last_lba, 1, FIRST_USABLE, last_usable, DISK_GUID, backup_entry_lba, entries)
    # The filesystem, at the partition's first sector, so a read that forgot the
    # offset reads the MBR's zeroes instead of a magic that happens to match.
    block = superblock(partition_sectors, 1)
    image[first * SECTOR:first * SECTOR + BLOCK] = block

    damage(image, arguments.damage, disk_sectors)

    with open(arguments.path, "wb") as handle:
        handle.write(image)

    print(f"mkdisk: {arguments.path}: {arguments.mib} MiB, GPT, "
          f"ofsfs {partition_sectors} sectors at lba {first}, "
          f"superblock generation 1, checksum not written, "
          f"damage {arguments.damage}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
