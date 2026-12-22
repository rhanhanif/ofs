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
               features: int = 0,
               oldest_live: int | None = None,
               roots: tuple[int, int, int, int] = (0, 0, 0, 0)) -> bytes:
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
    # The four roots, in the superblock's order: root tree, subvolume tree,
    # free-space tree, pending-free tree (`specs/ofsfs.md` §5). Zero is an empty
    # tree, which is why a filesystem with nothing in it is a legal filesystem.
    for offset, root in zip((48, 56, 64, 72), roots):
        block[offset:offset + 8] = struct.pack("<Q", root)
    block[80:96] = OFSFS_UUID.bytes_le
    block[96:104] = struct.pack("<Q", features)
    # F13's floor. An image whose subvolume records all say generation 1 leaves it at 1;
    # a case that wants the drain to happen at boot names a later floor, which is what an
    # operator does when the snapshot it was waiting for is gone.
    block[104:112] = struct.pack(
        "<Q", generation if oldest_live is None else oldest_live)
    block[0:16] = blake3(bytes(block))[:16]
    return bytes(block)


# --- the trees (`specs/ofsfs.md` §7) ------------------------------------------------
#
# The image carries real trees and not four zero roots, because a walk of four empty
# trees proves only that a function was called. The root tree is three levels deep —
# one root, two internal children, three leaves — so a walk that handles leaves and
# nothing else fails here, and a walk that assumes depth 1 fails on the first child.
#
# Blocks are named rather than numbered at the point of use: an image whose layout is
# spelled once is an image whose damage cases can point at "the leaf" and mean it.
BLOCK_ROOT = 2
BLOCK_INTERNAL_A = 3
BLOCK_INTERNAL_B = 4
BLOCK_LEAF_1 = 5
BLOCK_LEAF_2 = 6
BLOCK_LEAF_3 = 7
BLOCK_SUBVOLUME = 8
BLOCK_FREE = 9
BLOCK_DATA_HELLO = 10
BLOCK_DATA_README = 11
BLOCK_EXTENT_HELLO = 12
BLOCK_EXTENT_README = 13
BLOCK_DATA_SPARSE = 14
BLOCK_EXTENT_SPARSE = 15
FIRST_FREE_BLOCK = 16

INODE_ROOT_DIR = 1
INODE_HELLO = 2
INODE_README = 3
INODE_DOCS = 4
INODE_SPARSE = 5

HELLO = b"Hello from OFSFS.\n"
README = b"The trees are real, and the walk counts them.\n"
# Two blocks, the second of them a hole: three bytes at the front, then 65536 bytes of
# "this block is zeroes" written down as a hole, then three more. Its size is 65539,
# and the extents tile it, because §7.4 F19 says a gap is an error and a hole is a fact.
SPARSE = b"OFS"


def fnv1a64(data: bytes) -> int:
    """The name hash of `specs/ofsfs.md` F9: 64-bit FNV-1a, offset basis 0xcbf29ce484222325."""
    value = 0xCBF29CE484222325
    for byte in data:
        value ^= byte
        value = (value * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
    return value


def key(object_: int, type_: int, offset: int) -> bytes:
    """A 24-byte key: object, type, pad, offset, little-endian (`specs/ofsfs.md` §7)."""
    return struct.pack("<QIIQ", object_, type_, 0, offset)


def key_with_pad(object_: int, type_: int, pad: int, offset: int) -> bytes:
    """A key whose pad is not zero: `tree-key-pad` is the only caller."""
    return struct.pack("<QIIQ", object_, type_, pad, offset)


def _seal(block: bytearray) -> bytes:
    """Fills in the checksum over the block with its own field zeroed (§6.1)."""
    block[0:16] = bytes(16)
    block[0:16] = blake3(bytes(block))[:16]
    return bytes(block)


def leaf(generation: int, items: list[tuple[bytes, bytes]]) -> bytes:
    """A leaf node: kind 2, level 0, items of `key`, `value_len`, `pad`, `value`."""
    block = bytearray(BLOCK)
    block[16] = 2
    block[17] = 0
    block[18:20] = struct.pack("<H", len(items))
    block[24:32] = struct.pack("<Q", generation)
    at = 32
    for item in items:
        item_key, value = item[0], item[1]
        # A third element lies about the length on purpose: `tree-item-past-end` is the
        # case that needs a value whose bytes fit and whose declared length does not.
        declared = item[2] if len(item) > 2 else len(value)
        if at + 32 + len(value) > BLOCK:
            raise SystemExit("mkdisk: a leaf does not fit in a block")
        block[at:at + 24] = item_key
        block[at + 24:at + 28] = struct.pack("<I", declared)
        # at+28..32 stays zero: the pad.
        block[at + 32:at + 32 + len(value)] = value
        # The advance follows the declared length, so a lying item has to be the last
        # one in its node -- which is the only shape `tree-item-past-end` needs.
        at += 32 + declared
    return _seal(block)


def internal(generation: int, level: int, items: list[tuple[bytes, int]]) -> bytes:
    """An internal node: kind 1, the level, and items of `key`, `child`."""
    block = bytearray(BLOCK)
    block[16] = 1
    block[17] = level
    block[18:20] = struct.pack("<H", len(items))
    block[24:32] = struct.pack("<Q", generation)
    at = 32
    for item_key, child in items:
        if at + 32 > BLOCK:
            raise SystemExit("mkdisk: an internal node does not fit in a block")
        block[at:at + 24] = item_key
        block[at + 24:at + 32] = struct.pack("<Q", child)
        at += 32
    return _seal(block)


def inode(mode: int, size: int, data_root: int, generation: int,
          links: int = 1) -> bytes:
    """F8's value: four `u32`, six `u64`, 64 bytes."""
    return struct.pack("<IIIIQQQQQQ", mode, 0, 0, links, size,
                       1_700_000_000, 1_700_000_000, 1_700_000_000,
                       data_root, generation)


def dirent(child: int, ftype: int, name: bytes) -> bytes:
    """F9's value: `child`, `ftype`, `name_len`, `name`."""
    return struct.pack("<QII", child, ftype, len(name)) + name


def extent(phys: int, blocks: int, flags: int = 0) -> bytes:
    """F7's value: `phys`, `blocks`, `flags`."""
    return struct.pack("<QII", phys, blocks, flags)


def subvolume(root: int, generation: int, name: bytes, flags: int = 0) -> bytes:
    """F11's value: `root`, `generation`, `flags`, `name_len`, `parent_uuid`, `name`."""
    return (struct.pack("<QQII", root, generation, flags, len(name))
            + bytes(16) + name)


def free_run(blocks: int) -> bytes:
    """F13's value: `blocks`."""
    return struct.pack("<I", blocks)


def _replace(chunks, wanted_key: bytes, new_value: bytes) -> None:
    """Replaces the value of the item at `wanted_key`, wherever in the leaves it is.

    The damage cases address items by key and not by index, because an index is a
    property of how this image happens to be split and a key is a property of the
    format: adding a file to the image must not silently move a case to another item.
    """
    for chunk in chunks:
        for index, (item_key, value) in enumerate(chunk):
            if item_key == wanted_key:
                chunk[index] = (item_key, new_value)
                return
    raise SystemExit(f"mkdisk: no item at key {wanted_key.hex()}")


def root_tree_items(generation: int) -> list[tuple[bytes, bytes]]:
    """Every item of the root tree, in key order — which is byte order (§7)."""
    items = [
        (key(INODE_ROOT_DIR, 0, 0),
         inode(0o040755, 0, 0, generation, links=4)),
        (key(INODE_ROOT_DIR, 1, fnv1a64(b"hello.txt")),
         dirent(INODE_HELLO, 1, b"hello.txt")),
        (key(INODE_ROOT_DIR, 1, fnv1a64(b"readme.txt")),
         dirent(INODE_README, 1, b"readme.txt")),
        (key(INODE_ROOT_DIR, 1, fnv1a64(b"docs")),
         dirent(INODE_DOCS, 2, b"docs")),
        (key(INODE_ROOT_DIR, 1, fnv1a64(b"sparse.bin")),
         dirent(INODE_SPARSE, 1, b"sparse.bin")),
        (key(INODE_HELLO, 0, 0),
         inode(0o100644, len(HELLO), BLOCK_EXTENT_HELLO, generation)),
        (key(INODE_README, 0, 0),
         inode(0o100644, len(README), BLOCK_EXTENT_README, generation)),
        (key(INODE_DOCS, 0, 0),
         inode(0o040755, 0, 0, generation, links=2)),
        (key(INODE_SPARSE, 0, 0),
         inode(0o100644, BLOCK + len(SPARSE), BLOCK_EXTENT_SPARSE, generation)),
    ]
    return sorted(items, key=lambda item: item[0])


def write_trees(image: bytearray, first: int, generation: int, damage: str) -> dict:
    """Writes the four trees, the data they name, and returns the superblock's roots."""
    items = root_tree_items(generation)
    # Three items per leaf, so the split is the tree's and not a special case, and so
    # that nine items reach the third level of a three-level tree.
    leaves = [items[0:3], items[3:6], items[6:9]]

    if damage == "tree-value-length":
        # The first inode whose value is four bytes short: the checksum still verifies,
        # because the block was built this way, and F10b is the only check that can see
        # it. Found by role and not by index, so that adding an item to the image does
        # not silently move the case to a dirent.
        for chunk in leaves:
            for index, (item_key, value) in enumerate(chunk):
                if struct.unpack_from("<I", item_key, 8)[0] == 0:
                    chunk[index] = (item_key, bytes(bytearray(value)[:60]))
                    break
            else:
                continue
            break

    blocks = {
        BLOCK_LEAF_1: leaf(generation, leaves[0]),
        BLOCK_LEAF_2: leaf(generation, leaves[1]),
        BLOCK_LEAF_3: leaf(generation, leaves[2]),
        BLOCK_SUBVOLUME: leaf(generation, [
            (key(0, 5, fnv1a64(b"root")), subvolume(BLOCK_ROOT, generation, b"root")),
        ]),
        BLOCK_FREE: leaf(generation, [
            (key(0, 4, FIRST_FREE_BLOCK),
             free_run(128 - FIRST_FREE_BLOCK)),
        ]),
        BLOCK_EXTENT_HELLO: leaf(generation, [
            (key(INODE_HELLO, 2, 0), extent(BLOCK_DATA_HELLO, 1)),
        ]),
        BLOCK_EXTENT_README: leaf(generation, [
            (key(INODE_README, 2, 0), extent(BLOCK_DATA_README, 1)),
        ]),
        # The sparse file's data tree: logical block 0 is three bytes of data, logical
        # block 1 is a hole with `phys` 0 and flag bit 2 set (F7, F19).
        BLOCK_EXTENT_SPARSE: leaf(generation, [
            (key(INODE_SPARSE, 2, 0), extent(BLOCK_DATA_SPARSE, 1)),
            (key(INODE_SPARSE, 2, 1), extent(0, 1, 4)),
        ]),
    }
    blocks[BLOCK_INTERNAL_A] = internal(generation, 1, [
        (leaves[0][0][0], BLOCK_LEAF_1),
        (leaves[1][0][0], BLOCK_LEAF_2),
    ])
    blocks[BLOCK_INTERNAL_B] = internal(generation, 1, [
        (leaves[2][0][0], BLOCK_LEAF_3),
    ])
    blocks[BLOCK_ROOT] = internal(generation, 2, [
        (leaves[0][0][0], BLOCK_INTERNAL_A),
        (leaves[2][0][0], BLOCK_INTERNAL_B),
    ])

    # Data blocks: no header, and therefore no checksum (§6).
    blocks[BLOCK_DATA_HELLO] = HELLO.ljust(BLOCK, b"\x00")
    blocks[BLOCK_DATA_README] = README.ljust(BLOCK, b"\x00")
    blocks[BLOCK_DATA_SPARSE] = SPARSE.ljust(BLOCK, b"\x00")

    # The cases that a walk must refuse, each built with a valid checksum so that the
    # check the case is named for is the one that fires. A case that left the checksum
    # stale would be a checksum case wearing another case's name.
    if damage == "tree-key-order":
        swapped = [leaves[0][1], leaves[0][0]]
        blocks[BLOCK_LEAF_1] = leaf(generation, swapped)
    elif damage == "tree-level":
        blocks[BLOCK_INTERNAL_A] = internal(generation, 2, [
            (leaves[0][0][0], BLOCK_LEAF_1),
            (leaves[1][0][0], BLOCK_LEAF_2),
        ])
    elif damage == "tree-generation":
        blocks[BLOCK_LEAF_1] = leaf(generation + 8, leaves[0])
    elif damage == "tree-kind":
        # The root, not a leaf: a wrong kind at level 0 is caught by the rule that says a
        # leaf sits at level 0, and a case caught by the wrong rule proves the wrong
        # thing. At level 2 nothing else looks at the kind before this check does.
        block = bytearray(blocks[BLOCK_ROOT])
        block[16] = 3
        block[0:16] = bytes(16)
        block[0:16] = blake3(bytes(block))[:16]
        blocks[BLOCK_ROOT] = bytes(block)
    elif damage == "tree-shared-block":
        # One empty leaf reached by two children of the same parent: the levels agree,
        # the ranges agree (an empty node is inside any range) and every checksum
        # verifies. Only "no block twice in one tree" can see it, and without that rule
        # the block is counted twice and the tree is a lie.
        blocks[BLOCK_LEAF_2] = leaf(generation, [])
        blocks[BLOCK_ROOT] = internal(generation, 1, [
            (key(INODE_ROOT_DIR, 0, 0), BLOCK_LEAF_2),
            (key(INODE_HELLO, 0, 0), BLOCK_LEAF_2),
        ])
    elif damage == "tree-count-past-end":
        # An internal node that claims 2048 items with 2047 of them in the block: the last
        # item starts at byte 65536. The keys ascend so no other rule can object first,
        # and the case exists because a count is a number the node chose.
        block = bytearray(BLOCK)
        block[16] = 1
        block[17] = 2
        block[18:20] = struct.pack("<H", 2048)
        block[24:32] = struct.pack("<Q", generation)
        at = 32
        for index in range(2047):
            # Keys are compared as bytes, not as numbers (§7): 256 sorts below 255
            # because the low byte comes first. The counter therefore goes in the two
            # most significant bytes of the key, where byte order and numeric order
            # agree, and the items ascend for real.
            item = bytearray(24)
            item[0] = (index + 1) >> 8
            item[1] = (index + 1) & 0xFF
            block[at:at + 24] = item
            block[at + 24:at + 32] = struct.pack("<Q", BLOCK_LEAF_1)
            at += 32
        blocks[BLOCK_ROOT] = _seal(block)
    elif damage == "tree-xattr":
        # Type 3 is a type this format defines and this kernel does not implement, so a
        # walk must refuse it by name rather than step over it while counting the rest.
        # The item is appended to the last leaf, whose range is the parent's and is
        # therefore wide enough for any key: the case has to fail on the type and not on
        # the range, or it would be testing the wrong check.
        blocks[BLOCK_LEAF_3] = leaf(generation, leaves[2] + [
            (key(INODE_SPARSE, 3, 0), b"user.ofs.test\x00\x01"),
        ])
    elif damage == "tree-item-past-end":
        # A dirent whose declared length runs off the end of the block. A dirent is the
        # type whose length is a minimum and not a fixed number, so the length rule has
        # nothing to say about a value this long: the only check that can refuse it is
        # the one that bounds the item, which is exactly the check being tested.
        blocks[BLOCK_LEAF_3] = leaf(generation, leaves[2] + [
            (key(INODE_SPARSE + 1, 1, fnv1a64(b"past-end")),
             dirent(INODE_README, 1, b"past-end"), 0xFFFF0000),
        ])
    elif damage == "tree-key-pad":
        # The pad is the only part of a key that carries no meaning, so a key with one is
        # a key whose bytes are not the bytes that were written.
        blocks[BLOCK_LEAF_2] = leaf(generation, [
            (key_with_pad(INODE_ROOT_DIR, 1, 1, fnv1a64(b"readme.txt")),
             leaves[1][0][1]),
            leaves[1][1],
        ])
    elif damage == "tree-range":
        # A leaf whose first key is below the key its parent routed to it: the tree is
        # then not searchable, because a lookup would have gone to the leaf before this
        # one and stopped. Every checksum verifies and every key is in order, so only
        # the range check can see it.
        blocks[BLOCK_LEAF_2] = leaf(generation, [
            (key(INODE_ROOT_DIR, 1, 0), leaves[1][0][1]),
            leaves[1][1],
        ])
    elif damage == "tree-past-end":
        # A child that names a block the filesystem does not have. The walk must refuse
        # it before asking the device for it, because "read block 999" is a request the
        # partition layer would answer by reading a neighbouring filesystem's data.
        blocks[BLOCK_INTERNAL_B] = internal(generation, 1, [
            (leaves[2][0][0], 999),
        ])
    elif damage == "tree-empty-internal":
        # An internal node with no items: it routes to nothing, so a walk that trusted it
        # would report a tree with fewer leaves than the file it was asked about.
        blocks[BLOCK_INTERNAL_B] = internal(generation, 1, [])
    elif damage == "tree-kind-level":
        # A leaf block that declares itself internal while sitting at level 0. The kind
        # and the level have to agree with each other before either is believed.
        block = bytearray(blocks[BLOCK_LEAF_2])
        block[16] = 1
        block[0:16] = bytes(16)
        block[0:16] = blake3(bytes(block))[:16]
        blocks[BLOCK_LEAF_2] = bytes(block)
    elif damage == "read-gap":
        # The file's extent tree is a leaf with no items: the inode still says 18 bytes
        # and its extents no longer tile it. "There is no entry here" is not "this block
        # is zeroes" (F19), so the read has to refuse rather than hand back an empty
        # file -- an empty read would look like a file whose blocks were never written.
        blocks[BLOCK_EXTENT_HELLO] = leaf(generation, [])
    elif damage == "read-out-of-order":
        # The sparse file's only extent sits at logical block 1: the extents no longer
        # tile the file from the front, and the check that says so compares each extent's
        # index with the block the previous ones brought the reader to. Without it the
        # read *succeeds* with block 10's bytes where the file's first three should be.
        # Two blocks and not one: a single-block extent at index 1 is refused a moment
        # later by the end-of-file gap check, which would prove the wrong rule.
        blocks[BLOCK_EXTENT_SPARSE] = leaf(generation, [
            (key(INODE_SPARSE, 2, 1), extent(BLOCK_DATA_HELLO, 2)),
        ])
    elif damage == "read-flag":
        # An extent that says it is compressed (F7's bit 0). Nothing in this kernel
        # decompresses, so a reader that ignored the flag would hand back the compressed
        # bytes as if they were the file's.
        blocks[BLOCK_EXTENT_HELLO] = leaf(generation, [
            (key(INODE_HELLO, 2, 0), extent(BLOCK_DATA_HELLO, 1, 1)),
        ])
    elif damage == "read-hole-phys":
        # A hole that names a block. F7 says a hole has none, and a reader that read the
        # block anyway would print its neighbour's bytes where the file's zeroes are.
        blocks[BLOCK_EXTENT_SPARSE] = leaf(generation, [
            (key(INODE_SPARSE, 2, 0), extent(BLOCK_DATA_SPARSE, 1)),
            (key(INODE_SPARSE, 2, 1), extent(BLOCK_DATA_HELLO, 1, 4)),
        ])
    elif damage == "read-empty-extent":
        # An extent that covers no blocks: it neither tiles a block nor is a hole, so a
        # reader that accepted it would advance by nothing and loop, or skip a block and
        # pretend the file was short.
        blocks[BLOCK_EXTENT_HELLO] = leaf(generation, [
            (key(INODE_HELLO, 2, 0), extent(BLOCK_DATA_HELLO, 0)),
        ])
    elif damage == "read-beyond":
        # An extent that names a block the filesystem does not have. The read must refuse
        # it before asking the partition layer, which would answer with a neighbouring
        # filesystem's block.
        blocks[BLOCK_EXTENT_HELLO] = leaf(generation, [
            (key(INODE_HELLO, 2, 0), extent(1000, 1)),
        ])
    elif damage == "read-overrun":
        # An extent covering five blocks for a file of one. Five and not four billion
        # on purpose: a count that big is caught by the filesystem-bound check, which
        # adds it to `phys`, so this image has to stay inside the filesystem for the
        # overtiling rule to be the only one that can fire. An 18-byte file whose extent
        # claims five blocks of data is a claim about somebody else's blocks.
        blocks[BLOCK_EXTENT_HELLO] = leaf(generation, [
            (key(INODE_HELLO, 2, 0), extent(BLOCK_DATA_HELLO, 5)),
        ])
    elif damage == "read-oversize":
        # An inode claiming a terabyte on a filesystem of 128 blocks. Nothing else in
        # the image is wrong: the extents still tile exactly the 18 bytes the read wants,
        # so every extent rule passes and the size is the only lie. A reader that sized
        # its buffer from the inode before proving the file could be that big would ask
        # the allocator for the terabyte first.
        _replace(leaves, key(INODE_HELLO, 0, 0),
                 inode(0o100644, 1 << 40, BLOCK_EXTENT_HELLO, generation))
        for index, chunk in enumerate(leaves):
            blocks[[BLOCK_LEAF_1, BLOCK_LEAF_2, BLOCK_LEAF_3][index]] = leaf(generation, chunk)
    elif damage == "read-wrong-type":
        # An inode in a file's extent tree. The read path refuses it by name of the
        # *tree it was found in*, which is `data` and not `root`: a sentence that said
        # "root" would name a tree the block does not belong to.
        blocks[BLOCK_EXTENT_HELLO] = leaf(generation, [
            (key(INODE_HELLO, 2, 0), extent(BLOCK_DATA_HELLO, 1)),
            (key(INODE_README, 0, 0), inode(0o100644, 5, 0, generation)),
        ])
    elif damage == "read-name-hash":
        # The root's entry for hello.txt, at the offset its hash says, but named
        # `hello.txT`: F9's key is a claim about the name, and a lookup that answered
        # with the entry anyway would return a file the user did not name.
        _replace(leaves, key(INODE_ROOT_DIR, 1, fnv1a64(b"hello.txt")),
                 dirent(INODE_HELLO, 1, b"hello.txT"))
        for index, chunk in enumerate(leaves):
            blocks[[BLOCK_LEAF_1, BLOCK_LEAF_2, BLOCK_LEAF_3][index]] = leaf(generation, chunk)
    elif damage == "read-scan-hash":
        # A dirent keyed below its own name's hash: no lookup could find it, because a
        # lookup would go to the offset the name hashes to. A listing that printed it
        # would be printing an entry the filesystem can never return.
        # `sparse.bin` and not `docs`: `docs` is the first item of its leaf, so its key
        # is the one its parent routes by, and lowering it leaves the range the walk
        # checks before the read path is ever reached. A case refused by the walk would
        # prove the walk's rule and not this one.
        old = key(INODE_ROOT_DIR, 1, fnv1a64(b"sparse.bin"))
        low = key(INODE_ROOT_DIR, 1, fnv1a64(b"sparse.bin") - 1)
        for chunk in leaves:
            for index, (item_key, value) in enumerate(chunk):
                if item_key == old:
                    chunk[index] = (low, value)
        for index, chunk in enumerate(leaves):
            blocks[[BLOCK_LEAF_1, BLOCK_LEAF_2, BLOCK_LEAF_3][index]] = leaf(generation, chunk)
    elif damage == "read-ftype":
        # The entry says its child is a directory and the inode says a regular file. F9's
        # `ftype` is a second opinion, and a reader that believed the entry would treat a
        # file as a directory -- or the other way round, which is worse.
        _replace(leaves, key(INODE_ROOT_DIR, 1, fnv1a64(b"hello.txt")),
                 dirent(INODE_HELLO, 2, b"hello.txt"))
        for index, chunk in enumerate(leaves):
            blocks[[BLOCK_LEAF_1, BLOCK_LEAF_2, BLOCK_LEAF_3][index]] = leaf(generation, chunk)
    elif damage == "read-name-length":
        # A dirent of 25 bytes that says its name is 64: the read of the name would run
        # past the value into whatever followed it in the block.
        short = struct.pack("<QII", INODE_HELLO, 1, 64) + b"hello.txt"
        _replace(leaves, key(INODE_ROOT_DIR, 1, fnv1a64(b"hello.txt")), short)
        for index, chunk in enumerate(leaves):
            blocks[[BLOCK_LEAF_1, BLOCK_LEAF_2, BLOCK_LEAF_3][index]] = leaf(generation, chunk)
    elif damage == "read-node-checksum":
        # The extent tree's only leaf, damaged after it was sealed: a bad sector under a
        # file. The read path must verify the node before using its bytes, and the line
        # must name the file that needed the block and not just the block.
        block = bytearray(blocks[BLOCK_EXTENT_HELLO])
        block[40] ^= 0xFF
        blocks[BLOCK_EXTENT_HELLO] = bytes(block)
    elif damage == "free-empty-run":
        # A run of no blocks: a key that says "free here" and a value that says nothing.
        # An allocator that accepted it would hand out a block and advance by zero.
        blocks[BLOCK_FREE] = leaf(generation, [
            (key(0, 4, 30), free_run(0)),
        ])
    elif damage == "free-inside-superblock":
        # A run that starts at block 1: the secondary superblock's own block, offered as
        # free space. Blocks 0 and 1 are never in the allocator (§3).
        blocks[BLOCK_FREE] = leaf(generation, [
            (key(0, 4, 1), free_run(8)),
        ])
    elif damage == "free-past-end":
        # A run that ends past the last block: an allocation from it writes outside the
        # filesystem, which the partition layer would refuse and the allocator must not
        # ask for in the first place.
        blocks[BLOCK_FREE] = leaf(generation, [
            (key(0, 4, 120), free_run(16)),
        ])
    elif damage == "free-overlap":
        # Two runs that share four blocks: the allocator would hand the same block to two
        # owners, and both writes would verify.
        blocks[BLOCK_FREE] = leaf(generation, [
            (key(0, 4, 16), free_run(8)),
            (key(0, 4, 20), free_run(8)),
        ])
    elif damage == "free-pending-overlap":
        # A block that is free now and pinned by the pending set at the same time: the
        # answer to "may I hand this out" cannot be both (F13b).
        blocks[BLOCK_FREE] = leaf(generation, [
            (key(0, 4, 16), free_run(8)),
            (key(0, 4, 40), free_run(8)),
        ])
        # The pending tree needs a block of its own. 100 is past both runs above, so
        # this image's free space says nothing about it and the overlap is the only
        # thing wrong -- which is what makes F13b the check that fires.
        blocks[100] = leaf(generation, [
            (key(generation, 4, 40), free_run(8)),
        ])
    elif damage == "tree-cycle":
        # The second internal node points back at the first, so the tree reaches
        # `BLOCK_INTERNAL_A` twice. A walk without a visited set does not terminate,
        # which is why this case exists rather than being argued about.
        blocks[BLOCK_INTERNAL_B] = internal(generation, 1, [
            (leaves[2][0][0], BLOCK_INTERNAL_A),
        ])

    for block_number, block in blocks.items():
        at = first * SECTOR + block_number * BLOCK
        image[at:at + BLOCK] = block

    if damage == "tree-wrong-tree":
        # An inode in the free-space tree: every checksum verifies, every key is in
        # order, and the tree is still not one this kernel can read, because F10b's
        # type rule is the only thing that says which values a tree may hold.
        blocks[BLOCK_FREE] = leaf(generation, [
            (key(0, 0, 0), inode(0o100644, 0, 0, generation)),
        ])
        at = first * SECTOR + BLOCK_FREE * BLOCK
        image[at:at + BLOCK] = blocks[BLOCK_FREE]
    if damage == "tree-leaf-checksum":
        # One byte of a leaf changed after its checksum was taken: the medium, not the
        # format. F5's whole subject, at a known level of the tree.
        at = first * SECTOR + BLOCK_LEAF_2 * BLOCK
        image[at + 32 + 24] ^= 0xFF

    roots = (BLOCK_ROOT, BLOCK_SUBVOLUME, BLOCK_FREE, 0)
    if damage == "free-pending-overlap":
        roots = (BLOCK_ROOT, BLOCK_SUBVOLUME, BLOCK_FREE, 100)
    if damage == "tree-empty":
        # A zero root is an empty tree and not a failure (F10): the free-space tree is
        # the one a reader can afford to lose, so that is the one emptied.
        roots = (BLOCK_ROOT, BLOCK_SUBVOLUME, 0, 0)
    return {"roots": roots}


DAMAGE = ("none", "header-crc", "entries-crc", "signature", "no-protective-mbr",
          "no-primary-header", "entry-past-end",
          # The superblock: one copy damaged, both copies damaged, and one field that
          # the mount must refuse by name with its checksum intact.
          "superblock-primary-checksum", "superblock-both-checksums",
          "superblock-version", "superblock-block-size",
          "superblock-block-count", "superblock-features", "superblock-magic",
          "superblock-magic-stale",
          # The trees: one per check a walk has to make, plus the empty tree that has
          # to succeed. `tree-leaf-checksum` is the only one written after the block's
          # checksum was taken; the rest are built wrong and sealed, so that the check
          # named in the case is the check that fires.
          "tree-leaf-checksum", "tree-value-length", "tree-key-order", "tree-level",
          "tree-generation", "tree-kind", "tree-cycle", "tree-empty",
          "tree-xattr", "tree-wrong-tree", "tree-item-past-end", "tree-key-pad",
          "tree-range", "tree-past-end", "tree-empty-internal", "tree-kind-level",
          "tree-shared-block", "tree-count-past-end",
          "read-gap", "read-flag", "read-hole-phys", "read-empty-extent", "read-beyond",
          "read-out-of-order", "read-overrun", "read-oversize", "read-wrong-type",
          "read-name-hash", "read-scan-hash", "read-ftype", "read-name-length",
          "read-node-checksum",
          # The allocator: F13a's four ways a run can be wrong and F13b's one overlap.
          # Each is built wrong and sealed, so the walk still accepts the tree and the
          # allocator's own check is the one that fires.
          "free-empty-run", "free-inside-superblock", "free-past-end", "free-overlap",
          "free-pending-overlap")


def damage(image: bytearray, what: str, disk_sectors: int, first: int) -> None:
    """Makes one specific thing wrong, so the kernel's refusal of it can be seen.

    Each of these is a case `specs/block.md` P1/P2/P4 name as "must be refused", and
    a refusal no test has ever triggered is a branch whose behaviour is unknown.

    The superblock's cases are not here: they are built by `write_superblocks` below,
    because a damaged superblock needs a *valid checksum* over the damaged field and
    poking bytes after the fact would break the checksum instead.
    """
    if (what == "none" or what.startswith("superblock-") or what.startswith("tree-")
            or what.startswith("read-") or what.startswith("free-")):
        # The filesystem's cases are already in the image by the time this is called:
        # `write_trees` and `write_superblocks` build them, each with a valid checksum
        # over the damaged field, because a case that left a checksum stale would be a
        # checksum case wearing another case's name.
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
                      generation: int, secondary_generation: int,
                      roots: tuple[int, int, int, int], damage: str,
                      oldest_live: int | None = None) -> None:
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
        kwargs = {"generation": copy_generation, "roots": roots}
        if oldest_live is not None:
            kwargs["oldest_live"] = oldest_live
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
    parser.add_argument("--oldest-live", type=int, default=None,
                        help="F13's floor: the oldest generation a snapshot still pins")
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
    # The trees first: the superblock names their roots, and a root that points at a
    # block the writer had not decided on yet is the source of a whole class of bug.
    trees = write_trees(image, first, arguments.generation, arguments.damage)
    write_superblocks(image, partition_sectors, first,
                      generation=arguments.generation,
                      secondary_generation=secondary_generation,
                      roots=trees["roots"],
                      damage=arguments.damage,
                      oldest_live=arguments.oldest_live)

    damage(image, arguments.damage, disk_sectors, first)

    with open(arguments.path, "wb") as handle:
        handle.write(image)

    print(f"mkdisk: {arguments.path}: {arguments.mib} MiB, GPT, "
          f"ofsfs {partition_sectors} sectors at lba {first}, "
          f"superblock generations {arguments.generation}/{secondary_generation}, "
          f"roots {trees['roots']}, checksummed, damage {arguments.damage}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
