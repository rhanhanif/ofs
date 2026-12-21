#!/usr/bin/env python3
"""Writes the disk image the boot test attaches: a GPT disk with an OFSFS partition.

This is the host-side reference implementation of the two formats the kernel reads
(`specs/block.md` §5, `specs/ofsfs.md` §5). Until the kernel has a writer, it is the
only thing that produces them, and the test reads the image twice -- once from the
host here, and once from the kernel -- so that a disagreement between the two is a
failure and not a mystery.

The superblock's checksum is written, and the writer refuses to write an image at all
unless its BLAKE3 implementation matches the published vectors: the kernel checks the
same digest on the other side (`specs/ofsfs.md` §6.1), and two implementations that
disagreed would produce images that never mount.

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

# --- BLAKE3, default hash mode (`specs/ofsfs.md` §6.1) ----------------------
#
# The kernel has its own implementation and this is the writer's; they are separate
# code on purpose, and both are asserted against the published vectors so that a
# disagreement is caught by a test rather than by a filesystem that will not mount.

IV = [0x6A09E667, 0xBB67AE85, 0x3C6EF372, 0xA54FF53A,
      0x510E527F, 0x9B05688C, 0x1F83D9AB, 0x5BE0CD19]
MSG_PERMUTATION = [2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8]
CHUNK_START = 1
CHUNK_END = 2
PARENT = 4
ROOT = 8


def _mix(state, a, b, c, d, mx, my):
    state[a] = (state[a] + state[b] + mx) & 0xFFFFFFFF
    state[d] = _rotr(state[d] ^ state[a], 16)
    state[c] = (state[c] + state[d]) & 0xFFFFFFFF
    state[b] = _rotr(state[b] ^ state[c], 12)
    state[a] = (state[a] + state[b] + my) & 0xFFFFFFFF
    state[d] = _rotr(state[d] ^ state[a], 8)
    state[c] = (state[c] + state[d]) & 0xFFFFFFFF
    state[b] = _rotr(state[b] ^ state[c], 7)


def _rotr(value, count):
    return ((value >> count) | (value << (32 - count))) & 0xFFFFFFFF


def _compress(cv, block, counter, block_len, flags):
    state = list(cv) + IV[:4] + [counter & 0xFFFFFFFF, counter >> 32, block_len, flags]
    m = list(block)
    for round_index in range(7):
        _mix(state, 0, 4, 8, 12, m[0], m[1])
        _mix(state, 1, 5, 9, 13, m[2], m[3])
        _mix(state, 2, 6, 10, 14, m[4], m[5])
        _mix(state, 3, 7, 11, 15, m[6], m[7])
        _mix(state, 0, 5, 10, 15, m[8], m[9])
        _mix(state, 1, 6, 11, 12, m[10], m[11])
        _mix(state, 2, 7, 8, 13, m[12], m[13])
        _mix(state, 3, 4, 9, 14, m[14], m[15])
        if round_index < 6:
            m = [m[i] for i in MSG_PERMUTATION]
    for index in range(8):
        state[index] ^= state[index + 8]
        state[index + 8] ^= cv[index]
    return state


def _words(data):
    return [int.from_bytes(data[i:i + 4], "little") for i in range(0, 64, 4)]


class _Output:
    def __init__(self, cv, block, counter, block_len, flags):
        self.cv, self.block = cv, block
        self.counter, self.block_len, self.flags = counter, block_len, flags

    def chaining_value(self):
        return _compress(self.cv, self.block, self.counter, self.block_len, self.flags)[:8]

    def root_bytes(self):
        words = _compress(self.cv, self.block, self.counter, self.block_len,
                          self.flags | ROOT)
        return b"".join(word.to_bytes(4, "little") for word in words[:8])


def _chunk_output(chunk, counter):
    block_count = 1 if not chunk else (len(chunk) + 63) // 64
    cv = list(IV)
    for index in range(block_count - 1):
        block = _words(chunk[index * 64:(index + 1) * 64])
        flags = CHUNK_START if index == 0 else 0
        cv = _compress(cv, block, counter, 64, flags)[:8]
    last = chunk[(block_count - 1) * 64:]
    padded = last + bytes(64 - len(last))
    flags = CHUNK_END | (CHUNK_START if block_count == 1 else 0)
    return _Output(cv, _words(padded), counter, len(last), flags)


def _parent_output(left, right):
    return _Output(list(IV), list(left) + list(right), 0, 64, PARENT)


def blake3(message: bytes) -> bytes:
    """The 32-byte default hash of `message`."""
    chunk_count = 1 if not message else (len(message) + 1023) // 1024
    stack = []
    for index in range(chunk_count - 1):
        cv = _chunk_output(message[index * 1024:(index + 1) * 1024], index).chaining_value()
        carried = index + 1
        while carried & 1 == 0:
            cv = _parent_output(stack.pop(), cv).chaining_value()
            carried >>= 1
        stack.append(cv)
    last_at = (chunk_count - 1) * 1024
    output = _chunk_output(message[last_at:], chunk_count - 1)
    while stack:
        output = _parent_output(stack.pop(), output.chaining_value())
    return output.root_bytes()


BLAKE3_VECTORS = [
    (0, "af1349b9f5f9a1a6a0404dea36dcc949"),
    (1024, "42214739f095a406f3fc83deb889744a"),
    (1025, "d00278ae47eb27b34faecf67b4fe263f"),
    (16384, "f875d6646de28985646f34ee13be9a57"),
    (31744, "62b6960e1a44bcc1eb1a611a8d6235b6"),
    (102400, "bc3e3d41a1146b069abffad3c0d44860"),
]


def blake3_self_test() -> None:
    """Asserts the published vectors before any block is written.

    The six lengths are the vector file's; the pattern is its input, `0..250`
    repeating. All six are checked here and four in the kernel
    (`specs/ofsfs.md` §6.1): the host may afford the two large ones and the boot
    would not notice the difference, and the 64 KiB superblock the kernel hashes is
    one length neither vector file covers, so it is the agreement of the two
    implementations that covers it.
    """
    pattern = bytes(index % 251 for index in range(102400))
    for length, expected in BLAKE3_VECTORS:
        actual = blake3(pattern[:length])[:16].hex()
        if actual != expected:
            raise SystemExit(
                f"mkdisk: BLAKE3 vector of {length} bytes is {actual}, "
                f"expected {expected}: the writer and the kernel would disagree"
            )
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


def superblock(partition_sectors: int, generation: int, *, version: int = 1,
               block_size: int = BLOCK, block_count: int | None = None,
               features: int = 0) -> bytes:
    """A 64 KiB block: the superblock of `specs/ofsfs.md` §5.

    The checksum covers the whole block with its own field zeroed, exactly as the
    kernel computes it before comparing (`specs/ofsfs.md` §6.1). The keyword arguments
    exist so that a damaged image can name a refusal by its own field — a version 2, a
    4096-byte block, a block count that is not the device's — with a checksum that
    still verifies. Otherwise the kernel would refuse the checksum and never reach the
    check the case was written for.
    """
    block = bytearray(BLOCK)
    # 0..16 stays zero while the digest is taken, and is filled in at the end.
    block[16:24] = b"OFSFS\r\n\x00"
    block[24:28] = struct.pack("<I", version)
    block[28:32] = struct.pack("<I", block_size)
    if block_count is None:
        block_count = partition_sectors * SECTOR // BLOCK
    block[32:40] = struct.pack("<Q", block_count)
    block[40:48] = struct.pack("<Q", generation)
    # No trees yet: every root is 0, which the format defines as an empty tree.
    for offset in (48, 56, 64, 72):
        block[offset:offset + 8] = struct.pack("<Q", 0)
    block[80:96] = OFSFS_UUID.bytes_le
    block[96:104] = struct.pack("<Q", features)
    block[104:112] = struct.pack("<Q", generation)
    block[0:16] = blake3(bytes(block))[:16]
    return bytes(block)


DAMAGE = ("none", "header-crc", "entries-crc", "signature", "no-protective-mbr",
          "no-primary-header", "entry-past-end",
          # The superblock: one copy damaged, both copies damaged, and one field that
          # the mount must refuse by name with its checksum intact.
          "superblock-primary-checksum", "superblock-both-checksums",
          "superblock-version", "superblock-block-size",
          "superblock-block-count", "superblock-features", "superblock-magic",
          "superblock-magic-stale")


def damage(image: bytearray, what: str, disk_sectors: int, first: int) -> None:
    """Makes one specific thing wrong, so the kernel's refusal of it can be seen.

    Each of these is a case `specs/block.md` P1/P2/P4 name as "must be refused", and
    a refusal no test has ever triggered is a branch whose behaviour is unknown.

    The superblock's cases are not here: they are built by `write_superblocks` below,
    because a damaged superblock needs a *valid checksum* over the damaged field and
    poking bytes after the fact would break the checksum instead.
    """
    if what == "none" or what.startswith("superblock-"):
        # The filesystem's cases are already in the image by the time this is called:
        # `write_superblocks` builds them with a valid checksum over the damaged field.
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


def write_superblocks(image: bytearray, partition_sectors: int, first: int, *,
                      generation: int, secondary_generation: int, damage: str) -> None:
    """Writes both copies of the superblock (`specs/ofsfs.md` §4: blocks 0 and 1).

    Both, always — a filesystem with one copy is a filesystem F2 cannot be tested on.
    The generations differ only when a case asks them to, and then the point is F2:
    the newer copy wins even when it is the secondary.

    A damaged case changes one field and recomputes the checksum, so that the refusal
    the case is named for is the one the kernel reaches. A case that left the checksum
    stale would be a checksum case wearing another case's name — which is how one of
    these was briefly written.
    """
    copies = [
        (0, generation, {}),
        (BLOCK // SECTOR, secondary_generation, {}),
    ]
    field = None
    if damage == "superblock-primary-checksum":
        # The primary corrupted *after* its checksum was taken: the block is internally
        # consistent and unsignable, which is the case a checksum exists for.
        copies[0] = (copies[0][0], copies[0][1], {"after": "age"})
    elif damage == "superblock-both-checksums":
        copies[0] = (copies[0][0], copies[0][1], {"after": "age"})
        copies[1] = (copies[1][0], copies[1][1], {"after": "age"})
    elif damage == "superblock-version":
        field = {"version": 2}
    elif damage == "superblock-block-size":
        field = {"block_size": 4096}
    elif damage == "superblock-block-count":
        # One block more than the device holds, which is the narrowest possible lie.
        field = {"block_count": partition_sectors * SECTOR // BLOCK + 1}
    elif damage == "superblock-features":
        # Bit 1: dedup, a feature this kernel does not implement and whose absence
        # would make its trees unreadable rather than merely slow.
        field = {"features": 2}

    for block_index, copy_generation, extra in copies:
        kwargs = {"generation": copy_generation}
        if field:
            kwargs.update(field)
        block = bytearray(superblock(partition_sectors, **kwargs))
        if damage == "superblock-magic-stale":
            # A magic byte damaged without the checksum being recomputed: a corrupt
            # sector, not a foreign filesystem. F1 puts the checksum first precisely so
            # that this is reported as damage and the other case, `superblock-magic`,
            # is reported as a block that is not a superblock. Two cases, two messages,
            # and the order is what makes the difference.
            block[16] ^= 0xFF
        if damage == "superblock-magic":
            # A checksum that verifies over a block that is not a superblock. The
            # magic changes and the checksum is recomputed, so F1's *order* is what
            # this case tests: the hash passes and the magic is what refuses it.
            block[16] ^= 0xFF
            block[0:16] = bytes(16)
            block[0:16] = blake3(bytes(block))[:16]
        if extra.get("after") == "age":
            # The generation changed after the checksum was taken.
            block[40] ^= 0xFF
        at = first * SECTOR + block_index * SECTOR
        image[at:at + BLOCK] = block


def main() -> int:
    blake3_self_test()
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--path", required=True)
    parser.add_argument("--mib", type=int, default=16)
    parser.add_argument("--partition-mib", type=int, default=8)
    parser.add_argument("--damage", choices=DAMAGE, default="none",
                        help="write the image with one thing deliberately wrong")
    parser.add_argument("--generation", type=int, default=1,
                        help="the primary superblock's generation")
    parser.add_argument("--secondary-generation", type=int, default=None,
                        help="the secondary's, defaulting to the primary's")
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
    secondary_generation = (arguments.secondary_generation
                            if arguments.secondary_generation is not None
                            else arguments.generation)
    write_superblocks(image, partition_sectors, first,
                      generation=arguments.generation,
                      secondary_generation=secondary_generation,
                      damage=arguments.damage)

    damage(image, arguments.damage, disk_sectors, first)

    with open(arguments.path, "wb") as handle:
        handle.write(image)

    print(f"mkdisk: {arguments.path}: {arguments.mib} MiB, GPT, "
          f"ofsfs {partition_sectors} sectors at lba {first}, "
          f"superblock generations {arguments.generation}/{secondary_generation}, "
          f"checksummed, damage {arguments.damage}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
