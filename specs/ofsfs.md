# OFSFS: A Copy-on-Write Filesystem With Snapshots

**Version:** 0.1 · **Status:** draft · **Applies to:** `ofs-kernel` (`fs::ofsfs`),
`ofs-snap`, `ofs-store`, `scripts/mkdisk.py`

**Implementation state:** commit 1 of §9 landed — a mount that reads both
superblocks, runs F1's five checks in order, applies F2's generation rule, refuses
F3's unknown feature bits, and writes nothing (F4). Commit 2 (the tree walk) is next;
until it lands the mount prints four zero roots and stops, and nothing below the
superblock has been read by this kernel. §10 lists what no test in this slice can
prove.

## 1. Scope

Defines the on-disk format of OFSFS version 1: the superblock and its second copy,
the block layout, the checksum every block carries, the B-tree that names the
filesystem's objects, the free-space accounting, subvolumes, and snapshots.

It does not define the VFS, the system calls a program uses to reach a file, or the
package store on top of it. It defines what is on the medium and which sequences of
bytes a mount may trust.

## 2. Why

Three properties decide the design, and each one excludes a simpler format:

- **A snapshot must be free.** The system's promise is "you can always go back":
  every package transaction is a snapshot, every rollback is a pointer change. A
  format that copies anything to take a snapshot cannot make that promise on a
  2 GB laptop, so a snapshot MUST cost one tree insert and no data copy (F11).
- **A crash must not leave a half tree.** The machine is a laptop with a battery and
  a spinning disk; the power goes away mid-write regularly. A format that updates
  blocks in place needs a journal and a replay path, and a replay path is code that
  runs when the filesystem is already suspect. Copy-on-write removes the journal:
  the commit point is one block write, and everything reachable from the old root
  is still intact (F6, F15).
- **A corrupted block must be an error, not a plausible answer.** A filesystem that
  returns bytes from the wrong block passes every test that does not checksum, and
  then fails on a user's disk years later. Every block carries a checksum and a read
  verifies it before the bytes are used (F5).

The cost is honest and is stated here: every write touches a path to the root
(logarithmic), free space is only reclaimed after the snapshots that reference it
are gone (F13), and fragmentation is worse than a log-structured format's. The
laptop's disk is 5400 rpm; the number that matters is bytes written per package
install, and copy-on-write writes one path, not one copy of the tree.

## 3. Units and numbers

| Name | Value | Note |
|---|---|---|
| block size | 65536 bytes | fixed for version 1; the superblock records it and a mount MUST refuse another |
| superblock | blocks 0 and 1 | the two copies, F3 |
| first allocatable block | 2 | blocks 0 and 1 are never in the allocator |
| checksum | 16 bytes, truncated BLAKE3 over the block | F5 |
| key size | 24 bytes | F7 |
| smallest block a tree node needs | 1 | a node never spans blocks |
| snapshot cost | one tree insert | F11 |

A 64 KiB block holds 2730 directory entries of a 24-byte key and a 12-byte value,
or 1638 extents of 24 + 16 bytes, or 2730 internal node entries. Those are the
numbers that decide how deep a tree of a million files is: three levels, which is
the reason for the size.

## 4. Layout

```
block 0            primary superblock
block 1            secondary superblock
block 2 .. n       every other block, allocator's business:
                     tree nodes (inode, dirent, extent, xattr, free space)
                     file data blocks
```

A block is either a tree node or data, and nothing is both. A tree node's first 16
bytes are its checksum; data blocks are held by extents and carry no header. The
allocator records which blocks are in use; nothing records which are nodes, because
only the trees that name nodes matter and they are walked together (F14).

## 5. The superblock

Both copies have the same layout; little-endian throughout.

| Offset | Size | Field |
|---|---|---|
| 0 | 16 | checksum (truncated BLAKE3 over the block with these bytes zeroed, F5) |
| 16 | 8 | magic: `4F 46 53 46 53 0D 0A 00` (`OFSFS` and a newline, the last byte zero) |
| 24 | 4 | version: 1 |
| 28 | 4 | block size: 65536 |
| 32 | 8 | block count |
| 40 | 8 | generation: the transaction that wrote this superblock |
| 48 | 8 | root tree block number, 0 for an empty tree |
| 56 | 8 | subvolume tree block number |
| 64 | 8 | free-space tree block number |
| 72 | 8 | pending-free tree block number |
| 80 | 16 | filesystem UUID |
| 96 | 8 | features in use: bit 0 compression, bit 1 dedup, bit 2 writable snapshots |
| 104 | 8 | oldest live generation, the floor for deferred frees (F13) |

The rest of the block MUST be zero.

F1. A mount MUST verify, in this order: the checksum, the magic, the version, the
    block size, and then that `block_count` matches the device it was given. A
    filesystem whose block size is not 64 KiB MUST be refused with `ENOTSUP` and a
    line naming both numbers; a version other than 1 MUST be refused the same way.

F2. A mount MUST read both copies and MUST use the one with the higher `generation`
    whose checksum verifies. When only one verifies, the mount MUST say which and
    MUST go on: one bad copy is a medium problem, not a filesystem problem, and
    refusing to mount a filesystem that has a good copy is the behaviour that turns
    a recoverable disk into an unrecoverable one.

F3. A mount MUST refuse a filesystem that sets a feature bit this kernel does not
    implement. A newer filesystem read by an older kernel is a filesystem whose
    trees the older kernel will misread, and the checksums will happily verify.

F4. A mount MUST be possible with the medium write-disabled (F16) and MUST NOT write
    anything, including a "last mounted" stamp, on a read-only mount.

### 5.1 What a mount says, and in which order

The order is the contract (F1), and the lines are how a boot proves the order was
followed. A copy is named `primary` (block 0) or `secondary` (block 1); nothing in
this document calls them "good" or "bad", because which one that is only becomes
known after the checks run.

For each copy, in order primary then secondary, one of:

```
ofsfs: primary superblock verifies, generation 7
ofsfs: primary superblock: its checksum does not match, so it carries no field worth reading
ofsfs: primary superblock: its magic is 4f46534653460d00, not a superblock
ofsfs: primary superblock: version 2, and this kernel reads version 1
ofsfs: primary superblock: blocks of 4096 bytes, and this kernel reads 65536
ofsfs: primary superblock: it claims 512 blocks, and the device holds 256
ofsfs: primary superblock: it uses feature bit 1, which this kernel does not implement
```

Then exactly one of:

```
ofsfs: using the primary, generation 7 (the secondary says 6)
ofsfs: using the secondary, generation 6 (the primary does not verify)
ofsfs: neither copy verifies, so there is nothing to mount
```

and, when a copy was used:

```
ofsfs: mounted read-only, 64 KiB blocks, 256 blocks, uuid 0f535953-0001-4000-8000-0f5359530001
```

Two rules the lines exist to keep visible:

- A copy that fails any check contributes no field to the mount. In particular a
  copy whose checksum fails is not asked for its generation, because a generation
  read out of an unverified block is a number a damaged sector chose.
- `version`, `blocks of` and `feature bit` are refusals of the *filesystem*, not of
  the copy, and they are still reported per copy: a mount that said only "refused"
  would leave a reader unable to tell a wrong kernel from a damaged disk.

## 6. Every block carries its own answer

F5. A tree node's first 16 bytes MUST be `BLAKE3(block with those 16 bytes
    zeroed)[0..16]`, where the hash covers the whole 64 KiB block. A read of a tree
    node MUST verify it before any byte of it is used, and a mismatch MUST fail the
    read with `EIO` and a line naming the block, the generation it claims and the
    checksum it carries. A filesystem MUST NOT return data from a block it could
    not verify.

Data blocks carry no header: their checksum is the extent's business, and version 1
does not checksum data. That is stated as a limitation in §10, not as a design
choice: the monotonic-cost answer is one checksum per block of *metadata*, which is
what turns a corrupted tree into an error instead of a wild pointer.

### 6.1 The hash, exactly

BLAKE3 is a published function with a published vector file; what this filesystem
fixes is how it is used, because a hash asked for the wrong length, or reached for in
the wrong mode, is a different function that agrees with itself and with nothing else.

- The message is the whole 64 KiB block with the 16 checksum bytes replaced by zero —
  in that order, so a writer computes the digest of a block whose checksum field reads
  zero and then stores it. A reader zeroes the field, hashes, and compares.
- The digest is the default 32-byte output. The field keeps its first 16 bytes, in
  digest order. The truncation is the requirement and not a convenience: 128 bits is
  what version 1 buys, and §10 says what that does and does not defend against.
- Only the default hash mode is used. `keyed_hash` and `derive_key` are not part of
  this filesystem.
- **Both sides implement it.** The kernel verifies, `scripts/mkdisk.py` writes. Each
  MUST pass the published vectors before it is trusted with a block, and each is
  asserted on its own run: the host's when it writes an image, the kernel's at boot.
  Two implementations that disagree are a repository whose tests pass and whose
  filesystems do not mount.

The vectors below are from `BLAKE3-team/BLAKE3`'s `test_vectors.json`, whose inputs are
a repeating `0, 1, 2, … 250` byte pattern of the given length:

| Input length | `BLAKE3(input)[0..16]` |
|---|---|
| 0 | `af1349b9f5f9a1a6a0404dea36dcc949` |
| 1024 (exactly one chunk) | `42214739f095a406f3fc83deb889744a` |
| 1025 (one byte into the second chunk) | `d00278ae47eb27b34faecf67b4fe263f` |
| 16 384 (sixteen chunks) | `f875d6646de28985646f34ee13be9a57` |
| 31 744 (a ragged left subtree) | `62b6960e1a44bcc1eb1a611a8d6235b6` |
| 102 400 (deeper than any block here) | `bc3e3d41a1146b069abffad3c0d44860` |

The first two are what a mistake in the compression function breaks. The last three are
what a mistake in the tree breaks, and a hash that agrees only on short inputs is
exactly the failure a mount cannot detect: it would refuse every real filesystem, or
worse, accept none of them and report a corrupt disk.

F6. A block that is written MUST be written once: the medium MUST NOT be told to
    overwrite a block that is reachable from any live root. The only exception is
    the two superblock blocks, which are the commit point (F15).

## 7. The trees

Keys are 24 bytes: `object: u64`, `type: u32`, `pad: u32`, `offset: u64`, compared
in that order, little-endian, which makes the on-disk order the in-memory order and
the comparison a byte comparison of the first 24 bytes.

| Type | `offset` | Value | Names |
|---|---|---|---|
| 0 | 0 | inode, F8 | one per object |
| 1 | name hash (FNV-1a 64) | dirent, F9 | one per directory entry |
| 2 | logical block index | extent, F7 | one per run of data |
| 3 | attribute index | xattr | later |
| 4 | run start | free-space run | the allocator's own tree |

Node header, in every tree node:

| Offset | Size | Field |
|---|---|---|
| 0 | 16 | checksum |
| 16 | 1 | kind: 1 internal, 2 leaf |
| 17 | 1 | level: 0 for a leaf, one more for each parent |
| 18 | 2 | item count |
| 20 | 4 | reserved, zero |
| 24 | 8 | generation that wrote this node |
| 32 | — | items |

A leaf item is `key[24]`, `value_len: u32`, `pad: u32`, `value[value_len]`. An
internal item is `key[24]`, `child: u64`, where `child`'s subtree holds every key
greater than or equal to this key and less than the next item's key.

F7. An extent's value is `phys: u64`, `blocks: u32`, `flags: u32` with bit 0
    "compressed", bit 1 "shared by dedup", bit 2 "hole". A hole MUST read as zeroes
    and MUST NOT have blocks allocated. The first slice that writes files writes
    every extent uncompressed and unshared, and a mount MUST refuse flags it does not
    implement (F3 makes that structural: the feature bit is what enables them).

F8. An inode's value is `mode: u32`, `uid: u32`, `gid: u32`, `links: u32`,
    `size: u64`, `atime: u64`, `mtime: u64`, `ctime: u64`, `data_root: u64`,
    `generation: u64`. `data_root` is 0 for a file with no data, and otherwise the
    root block of the extent tree keyed by this inode's object number.

F9. A directory's entries are leaves of type 1 keyed by the 64-bit FNV-1a hash of
    the name; the value is `child: u64`, `ftype: u32`, `name_len: u32`,
    `name[name_len]`. Two names with the same hash MUST both be stored, with the
    later one's key offset bumped by one until it is free, and the comparison of two
    entries with the same hash MUST fall back to the name bytes so that iteration is
    stable. `readdir` MUST return entries in key order and MUST NOT promise
    alphabetical order — the order is the hash's, and a caller that needs sorting
    sorts.

F10. Every tree MUST be descended from a root named in the superblock: the root
    subvolume's tree, the subvolume tree, the free-space tree and the pending-free
    tree. A mount MUST walk all four and verify every node it meets (F14), because a
    tree that is not walked is a tree whose checksums are not checked.

## 8. Subvolumes, snapshots, and free space

F11. The subvolume tree is keyed by name; its value is `root: u64`,
    `generation: u64`, `flags: u32` (bit 0 read-only), `parent_uuid: 16 bytes`.
    A **snapshot** MUST be one insert: a new name whose `root` is the current root of
    the source subvolume and whose `generation` is the source's generation at that
    moment. No data block MUST be copied, and the number of blocks written for a
    snapshot MUST be the depth of the subvolume tree.

F12. A read-only snapshot MUST be mounted read-only and MUST NOT be made writable in
    place. "Activate" MUST create a new subvolume record pointing at the same root
    and MUST leave the snapshot alone, so that a second activation of the same
    snapshot is a second, independent branch.

F13. Free space is the free-space tree, keyed by run start, value `blocks: u32`. A
    block freed by a transaction whose generation is newer than the oldest live
    generation MUST go into the pending-free tree keyed by that generation and MUST
    NOT be handed out again until every snapshot older than it is gone; the check is
    "no live subvolume has a generation at or below this one". A mount MUST report
    the pending set's size, because a filesystem whose free space is smaller than its
    `block_count` minus its reachable blocks is a fact the operator has to see.

F14. Reachability is the definition of in use. A block is in use if it is reachable
    from any live subvolume root, from the subvolume tree, from the free-space tree,
    or from the pending-free tree; the free-space tree MUST agree with that set, and
    the check that it does is `fsck`'s central test, not the mount's.

## 9. Commit, and what arrives when

F15. A commit MUST allocate and write every new block bottom-up, then write the new
    root, then write one superblock copy, flush, write the second copy, flush. A
    crash before the first superblock write leaves the old generation mounted; a
    crash between the two copies leaves one copy at the new generation and one at the
    old, and F2 picks the new one, whose tree was fully written before either copy.
    A commit MUST therefore never expose a root whose descendants are not on the
    medium, and MUST never leave the two copies disagreeing in a way that reaches a
    partial tree.

F16. A mount MUST be read-only when the device is read-only or when the caller says
    so, and a read-only mount MUST NOT write, flush, or touch the free-space tree.

The format above arrives in four commits, each with the markers its part of the
contract needs:

1. **Mount and identify.** Landed. Read both superblocks, verify checksums and the
   fields, refuse the cases F1–F3 name, and print generation, block count, UUID and
   the oldest live generation. Nothing is walked, and nothing is written. The test
   image is written by `scripts/mkdisk.py`, which is the only implementation of this
   format until the kernel's own writer exists, and its output is checked against
   this document by reading it twice: once from the host, once from the kernel —
   including the checksum, which both sides compute from the same published BLAKE3
   definition and neither from the other's code (§6.1).

   The refusals are exercised by fifteen images booted under SeaBIOS, one per case,
   each asserted twice: the line that names the problem, and that the boot went on to
   finish. F1's *order* needed two of them rather than an argument: a magic byte
   damaged without its checksum being recomputed is a bad sector and says so, and the
   same byte with a recomputed checksum is a foreign filesystem and says that instead.
   One case is not a refusal: a secondary copy at a higher generation must be the one
   used, which is F2 from the side where doing nothing looks like working.
2. **Walk.** Descend the four trees from the superblock, verify every node's
   checksum and generation, count nodes and items per type, and print the count. A
   deliberately corrupted copy of the block at a known level MUST fail the walk with
   a line naming the block.
3. **Read a file.** Descend to an inode, read its extents, and print the bytes of a
   small file the image contains. This is where F7's hole and F9's dirent order first
   mean something.
4. **Write, snapshot, rollback.** The allocator, the commit path, snapshots and
   deferred frees; the acceptance line's "install, reboot, still present" and
   "instant snapshot and rollback" are this commit and the store on top of it.

## 10. What this document cannot reach

- **Data checksums.** Version 1 checksums metadata only. A flipped bit inside a
  file's data block is returned as data. The format reserves the flag (F7 bit 1 is
  dedup, and a data-checksum feature bit is free in F5's table), and the cost of
  adding it — one 16-byte hash per data block, and a scrub that reads every block —
  belongs to the slice that has a scrub.
- **Compression and dedup.** Specified as feature bits and refused at mount when set
  (F3). Implementing them without a measurement of what they buy on this hardware
  would be a guess, and the guess is the wrong kind to bake into a disk format.
- **Concurrency.** One writer, under the kernel lock. A second writer, a
  transaction log, and per-inode locking are the slice that needs them; the format
  does not change for them because COW's commit point is already one block.
- **Power loss, for real.** F15 is argued and tested by cutting a host-side image
  between transactions, not by pulling a battery. The difference is that a real
  loss can reorder writes the device had accepted; virtio-blk with a flush between
  the two superblock writes is the best this slice can do, and `fsck` after an
  unclean image is what the acceptance line measures.
