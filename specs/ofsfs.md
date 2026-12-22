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

and, when a copy was used, the four trees are walked (§7.2) and only then:

```
ofsfs: mounted read-only, 64 KiB blocks, 256 blocks, uuid 0f535953-0001-4000-8000-0f5359530001
```

That order is the point of the word: "mounted" is printed after the trees have been
walked and every node has been verified, so a log that says it is a filesystem whose
metadata was checked and not one whose superblock happened to be readable. A walk that
fails prints its reason and `the trees did not walk, so there is nothing to mount`,
and the mount line never appears.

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
| 4 | run start | free-space run, §8 | the allocator's own tree |
| 5 | name hash (FNV-1a 64) | subvolume record, F11 | one per subvolume or snapshot |

The type is what decides how a value is read, and it is in every key, so no tree's
values are ambiguous on their own. Which keys a tree holds is the tree's business:

| Tree | `object` | Types |
|---|---|---|
| root (the root subvolume's tree) | inode number | 0, 1, 2, 3 |
| subvolumes | 0 | 5 |
| free space | 0 | 4 |
| pending free | generation | 4 |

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

The vector that holds the writer to this, in both directions: a leaf of two extents
(`(1,2,0)` → `phys 10, 1 block` and `(1,2,1)` → a hole with flags bit 2), generation 7, is
128 bytes with checksum `16875adba41edd5e` — and `scripts/mkdisk.py` computes that number
from its own code, so a kernel whose encoder drifted prints a different one.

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
    sorts. A key is also a **claim about the name**: an entry's offset MUST NOT be
    less than the hash of the name it stores, and an entry found at `h + b` for `b > 0`
    MUST store a name whose hash is exactly `h`, because a bumped key belongs to that
    name's chain and not to a name of its own. A reader that accepts either violation
    is reading an entry no lookup could find, or returning a file nobody named.

F10. Every tree MUST be descended from a root named in the superblock: the root
    subvolume's tree, the subvolume tree, the free-space tree and the pending-free
    tree. A mount MUST walk all four and verify every node it meets (F10a), because a
    tree that is not walked is a tree whose checksums are not checked. A root of 0 is
    an empty tree, and an empty tree is not a failure.

### 7.1 What a walk verifies, and what it says

F10 makes the walk a requirement, so the walk needs a contract of its own: "descend
the tree" is not a check, and a traversal that believed every `child` and every
`level` would count the nodes of a tree that no longer exists.

F10a. A walk MUST verify, for every node it reaches, all of:

    - the checksum (F5), before any byte of the node is used;
    - `kind` against `level`: 2 is a leaf at level 0, 1 is internal at level > 0;
    - `level` against the depth it was reached at: a child of a node at level `n` is
      at level `n - 1`, so a node whose level disagrees is either a block reached
      through the wrong pointer or a tree that has been cut;
    - the item count: every item MUST be inside the block, so that no key, no
      `child` and no value is read past byte 65536;
    - the keys in a node are strictly increasing, and every key's `pad` is zero;
    - the range: every key reachable through item `i` of an internal node MUST be
      at least item `i`'s key and less than item `i+1`'s, which is what makes the
      tree searchable and what a damaged `child` breaks;
    - the node's `generation` is not newer than the generation of the superblock
      that names the tree's root: a node cannot be written by a transaction that
      has not committed yet;
    - no block is reached twice **within one tree**. Two trees MAY share blocks —
      that is what a snapshot is (F11, F12) — so the rule is per tree and not per
      filesystem. A block reached twice in one tree is a cycle, and a walk without
      this rule does not terminate.

F10b. A walk MUST refuse a leaf item whose value is shorter than the fixed part of
    its type, and an inode, extent or free-run item whose value is longer, because
    a value of the wrong length is a value a reader would read past or short:

    | Type | Fixed part | Rule |
    |---|---|---|
    | 0 inode | 64 bytes (F8: four `u32`, six `u64`) | exactly 64 |
    | 1 dirent | 16 bytes plus the name (F9) | at least 16 |
    | 2 extent | 16 bytes (F7) | exactly 16 |
    | 4 free run | 4 bytes (F13) | exactly 4 |
    | 5 subvolume | 36 bytes plus the name (F11) | at least 36 |

    A type this kernel does not implement is refused by name, in the same spirit as
    F3: type 3 (xattr) is reserved and a tree that holds one is a tree whose keys
    this kernel would walk past while claiming to have counted every item.

F10c. A walk MUST count, per tree: the nodes it reached and the items it found, by
    type. The counts are what a boot prints (§7.2), and the only thing that makes
    "the walk passed" more than "no panic happened".

### 7.2 What a walk says

One line per tree, in the superblock's order — root, subvolumes, free space,
pending free — and then one line for the whole walk:

```
ofsfs: tree root: 3 nodes, 4 items (2 inode, 1 dirent, 1 extent)
ofsfs: tree subvolumes: 1 node, 1 item (1 subvolume)
ofsfs: tree free space: 1 node, 1 item (1 free run)
ofsfs: tree pending free: empty
ofsfs: 4 trees, 5 nodes, 6 items, every node's checksum verified
```

Only types with at least one item are named: a line that listed `0 extent` for every
tree would be a line whose length depends on the type table and not on the disk.

When a node fails a check, the walk stops and names the tree, the block and the
check, and nothing below it is counted:

```
ofsfs: tree root: block 6: its checksum does not match, so it carries no field worth reading: 8575f17362dd35273cf2fb9d25bbd200 stored, 3cbb6e524e3229e14a15a49269f8ca77 computed
ofsfs: tree root: block 5: kind 3, and a node is 1 (internal) or 2 (leaf)
ofsfs: tree root: block 3: level 2, and it was reached at level 1
ofsfs: tree root: block 5: keys are not in order at item 1
ofsfs: tree root: block 5: item 1 does not fit in the block
ofsfs: tree root: block 5: a key outside the range its parent gave it
ofsfs: tree root: block 5: generation 9, and the superblock that names it is 1
ofsfs: tree root: block 3: already reached in this tree, so it is not a tree
ofsfs: tree root: block 5: an inode is 60 bytes, and the format says 64
ofsfs: tree root: block 7: type 3, an attribute, which this kernel does not implement
ofsfs: tree free space: block 9: an inode in the free space tree, which does not hold one
ofsfs: tree root: block 5: beyond the last block, and the filesystem holds 128 blocks
```

The checksum line is the length it is because the two digests are the whole of what a
reader can be told: a stored value that disagrees with a computed one is a damaged
sector, and printing only "mismatch" would leave the reader unable to tell a bad byte
from a bad function.

### 7.3 Which image holds each check, and what removing it did

A check that no disk can reach is a check that has not been written, so each of
F10a's rules has an image built to break exactly it — damaged, then sealed, so the
checksum verifies and the rule named in the image's name is the one that fires:

| Rule (F10a) | Image | Without the check |
|---|---|---|
| the checksum (F5) | `tree-leaf-checksum` | the parse shifts and a *different* rule refuses: `keys are not in order at item 1`, which is the wrong diagnosis of a bad sector |
| `kind` is 1 or 2 | `tree-kind` | mounts, `6 nodes, 6 items` |
| `kind` agrees with `level` | `tree-kind-level` | `item 1 has a key with a non-zero pad` — a leaf read as internal |
| `level` is the parent's minus one | `tree-level` | mounts, `6 nodes, 6 items` |
| every item is inside the block | `tree-count-past-end` | **panics**: the walk reads past its own buffer |
| a value is inside the block | `tree-item-past-end` | mounts, `6 nodes, 6 items (3 inode, 3 dirent)` |
| keys strictly increase | `tree-key-order` | mounts |
| a key's pad is zero | `tree-key-pad` | mounts |
| a key is inside its parent's range | `tree-range` | mounts |
| a node's generation is not newer | `tree-generation` | mounts, a tree from generation 9 under a superblock of 1 |
| no block twice in one tree | `tree-cycle`, `tree-shared-block` | `3 nodes, 0 items ()` |
| a type this kernel implements | `tree-xattr` | mounts, `1 xattr` |
| a type the tree holds | `tree-wrong-tree` | mounts, `1 inode` in the free-space tree |
| a value is long enough | `tree-value-length` | mounts a 60-byte inode |

Two of those rows are the reason the images are built the way they are and not more
conveniently. The cycle image — a child pointing back at its ancestor — does *not*
reach the visited rule, because the level rule objects first, so the visited rule
needed a second image where the levels agree: one empty leaf reached by two children,
which is inside any range and at the right level, and is therefore only visible as a
block counted twice. And `tree-count-past-end` was first written with 2047 items whose
`object` field counted up, which made the keys *descend*: keys are compared as bytes
(§7), so 256 sorts below 255. The image refused, for the wrong rule, and the counter
had to move to the bytes that sort the way the test meant.



```
ofsfs: the trees did not walk, so there is nothing to mount
```

### 7.4 Finding a key, and reading what it names

The walk proves a tree is a tree. It does not answer a question, and a filesystem is a
thing you ask questions of. This is the second half of the same contract: the rules a
*lookup* obeys, so that a read is never served from a block the walk would have
refused.

F17. A lookup for key `k` in a tree MUST verify every node it touches with the same
    checks as F10a — the checksum before any byte, the kind against the level, the
    level against the depth it was reached at, the item bounds, the keys in order, the
    pad, the range it was given, and the generation — and MUST refuse with `EIO` and
    the §7.2 line when one fails. It MUST descend by the range rule: the child for `k`
    is the child of the last item whose key is less than or equal to `k`. A lookup
    touches one node per level and never the same block twice, because the level
    strictly decreases. The line MUST name the tree the block was found in — `root` for
    the tree a path starts from, `data` for a file's extents — because the one thing the
    sentence is for is saying where on the disk the damage is.

F18. A path is components separated by `/`; the root directory is inode 1. Resolving
    one component MUST read the parent's inode, MUST refuse it unless its `mode`'s
    file-type bits say directory, and MUST search the parent's type-1 entries for the
    name: the key is the name's FNV-1a 64, and an entry whose name bytes differ MUST
    be passed over by the next key — F9's collision rule — and never resolved by hash
    alone. A component with no entry MUST fail with `ENOENT` naming the component.
    `.` and `..` are not resolved in this version and MUST be refused with `ENOTSUP`
    rather than guessed, because a wrong `..` is a wrong file.

F19. A file's bytes are its extents, keyed in the inode's data tree by logical block
    index (`data_root` of F8, 0 meaning no data). The extents MUST tile every block of
    the file, and a gap MUST fail with `EIO` naming the block that is missing: an
    extent tree is not allowed to be sparse by omission, because "there was no entry
    here" and "this block is zeroes" are different facts and only one of them is
    written down. An extent with bit 2 set is a **hole**: it MUST read as zeroes and
    MUST have `phys` 0. Bits 0 and 1 (compressed, shared) MUST be refused by name —
    F3 is what makes that structural, and this is the local refusal that says which
    extent. An extent MUST NOT cover more blocks than remain between it and the file's
    last block: overtiling is refused like a gap, because an 18-byte file whose extent
    claims five blocks is a file making a claim about blocks that are not its own — and
    because `blocks` is a number the disk chooses, a bound here is also what keeps a
    bad sector from becoming an allocation of the size it names. A read that starts at
    or past the file's last block MUST return short and not an error: `size` is the
    caller's to respect.

F20. A directory's entries are read as type-1 items in key order, which is the hash's
    order and not the alphabet's. A listing MUST NOT be sorted, and a caller that
    needs order sorts.

F21. A dirent's `ftype` MUST agree with the file-type bits of the `mode` of the inode it
    names: the entry says what the child is and the child says what it is, and two
    answers that differ mean one of them is a lie about a file the reader is about to
    open. A `size` of 0 and `data_root` of 0 MUST both be accepted for an empty file.

F22. A read of a path component that resolves to something that is not a directory MUST
    be refused with `ENOTDIR` before the next component is looked up; a read of an inode
    whose `mode` is not a regular file MUST be refused with `EISDIR` rather than treated
    as a file of `size` 0, because a directory has no bytes and "no bytes" is what an
    error must not look like.

F23. An inode's `size` MUST NOT exceed the capacity of the filesystem it lives in
    (`block_count × 65536` bytes), and a read MUST refuse a bigger one by name before
    its extents are read. `size` is a number a damaged disk chooses as freely as any
    other, and this is the same argument F19 makes one level down about an extent's
    `count`: a reader that sized a buffer from the claim before the extents had proved
    it would turn a bad sector into a request for however many terabytes the sector
    felt like. A file of `size` 0 is empty and passes, and so does a file whose extents
    tile it exactly.

What a boot says, once it can ask (`specs/block.md` §7's markers):

```
ofsfs: /hello.txt: inode 2, a regular file, 18 bytes, 1 extent
ofsfs: /hello.txt reads "Hello from OFSFS.\n"
ofsfs: /: inode 1, a directory of 4 names, in key order: "readme.txt", "hello.txt", "docs", "sparse.bin"
ofsfs: /docs: inode 4, a directory of 0 names
ofsfs: /sparse.bin: inode 5, a regular file, 65539 bytes, 2 extents and 1 hole
ofsfs: /sparse.bin: bytes 0..3 are 4f4653, bytes 65536..65539 are 000000, and those 3 are the hole
ofsfs: /nope.txt: no entry named "nope.txt" in inode 1
ofsfs: /hello.txt/x: inode 2 is a regular file, and a path needs a directory here
ofsfs: /..: ".." is not resolved in this version, and a guess would be a wrong file
ofsfs: /docs: inode 4 is a directory, and only a regular file has bytes to read
```

Names are printed quoted and escaped, because a name is bytes: a name with a space in it
is two words otherwise, and a name with a newline in it is two lines. The last three
lines are refusals asked for on purpose on a healthy disk — `a/b` through a file, `..`,
and a directory's bytes — for the reason `specs/block.md` B4 gives: a boot that never
asks for a refusal is a boot that never proves the check exists.

The names in the listing are printed in the order the tree holds them, and that order
is worth reading twice: `"readme.txt", "hello.txt", "docs", "sparse.bin"`. Not the alphabet,
and not `fnv1a64`'s numeric order either — the hash is stored little-endian and keys
are compared as bytes, so the *low* byte decides first: `readme.txt` hashes to
`0xe0ef565cf9e08821`, whose first stored byte is `21`, and that is smaller than
`hello.txt`'s `2d`. The same trap made an image fake its own test twice (§7.3), which
is why the order is stated here as bytes and not as a number. A boot that printed the
names sorted would be printing an order it invented.

### 7.5 Which image holds each read-path check, and what removing it did

Seventeen rules, seventeen breaks, each one booted with the check deleted. Three of them
have no image: F22's refusals are asked for on a healthy disk, so removing the check
does not unmake a refusal — it lets a question through that should never have been
answered, and the answer is the proof.

| Rule | Image | Without the check |
| --- | --- | --- |
| F17: every block a lookup touches is verified by `walk::load` | `read-node-checksum` | `block 12: type 253, which no version of this format defines` — the damaged block is parsed and an unrelated rule refuses it, so a bad sector is reported as a foreign node type and the checksum is never mentioned |
| F19: extents tile the file front to back | `read-out-of-order` | the read **succeeds and is wrong**: `bytes 0..3 are 48656c` (`Hel`, from the hello block) and `bytes 65536..65539 are 546865`. An extent at index 1 is used as if it covered block 0 |
| F19: the extents reach the file's last block | `read-gap` | `ofsfs: /hello.txt: inode 2, a regular file, 18 bytes, 0 extents` and `reads ""` — an 18-byte file that hands back nothing, with its size still saying otherwise |
| F19: an extent covers at least one block | `read-empty-extent` | `no extent covers block 0` — a non-extent accepted, and the end-of-file rule objects instead |
| F19: flags are refused by name | `read-flag` | the compressed extent is read as plain: `reads "Hello from OFSFS.\n"`, a file this kernel cannot decode declared readable |
| F19: a hole has `phys` 0 | `read-hole-phys` | the bytes are identical. The check is a statement about the disk and not about the read, so without it a disk that claims a hole sits at block 10 is never mentioned |
| F19: an extent lies inside the filesystem | `read-beyond` | `extent 0 could not read its block 1000` — the partition layer refuses the read, and the file reports a device error instead of the filesystem's size |
| F19: an extent covers no more blocks than the file has left | `read-overrun` | `ofsfs: /hello.txt reads "Hello from OFSFS.\n"` and `inode 2, a regular file, 18 bytes, 1 extent`: an 18-byte file whose extent claims five blocks is read as if the claim were true. The image's count is five and not four billion on purpose — a count that size is caught by the filesystem-bound check, which adds it to `phys`, so it is not this rule's image |
| F23: a size fits in the read path | `read-oversize` | **`PANIC: <non-static panic message>`**, located at `library/alloc/src/alloc.rs:699` — a terabyte inode reaches `Vec::with_capacity` and the allocator gives up. The panic cannot even print the number it refused: this kernel's handler prints static messages, and the allocator's is formatted. This is the fourth check whose absence is a crash and not a sentence, and the only one where the crash arrives before the file's bytes are looked at |
| F17: a fault names the tree the block was found in | `read-wrong-type` | `block 12: an inode in the **root** tree, which does not hold one`: the sentence names the tree a path starts from instead of the file's extent tree, so the one line that says where the damage is says the wrong place |
| F9: a bumped key names a name with that hash | `read-name-hash` | `no entry named "hello.txt" in inode 1` — the entry at the name's hash is named `hello.txT`, the lookup walks past it, and absence is reported |
| F9: a listed entry is one a lookup can find | `read-scan-hash` | the listing prints `"sparse.bin"` and the next question answers `no entry named "sparse.bin" in inode 1`: the directory names a file no lookup can reach |
| F21: `ftype` agrees with the inode's `mode` | `read-ftype` | nothing: `/hello.txt reads "Hello from OFSFS.\n"` while its entry calls it a directory |
| F9: a name is inside its value | `read-name-length` | **`PANIC: <non-static panic message>`**: a 25-byte dirent claiming a 64-byte name reads past its value. The second check whose absence is a crash and not a sentence |
| F22: a path goes through directories | none, `/hello.txt/x` | `inode 2 is a regular file` becomes `no entry named "x" in inode 2`: a regular file searched as if it were a directory |
| F22: `..` is not guessed | none, `/..` | `no entry named ".." in inode 1` — and a directory that happened to hold such a name would return it, which is the wrong file the rule exists to prevent |
| F22: only a regular file has bytes | none, `/docs` | `inode 4 is a directory, and only a regular file has bytes to read` becomes `read 0 bytes out of a directory`: a directory handed over as an empty file |

## 8. Subvolumes, snapshots, and free space

F11. The subvolume tree's keys are type 5 with `object` 0 and `offset` the FNV-1a
    64 hash of the name; the value is `root: u64`, `generation: u64`,
    `flags: u32` (bit 0 read-only), `name_len: u32`, `parent_uuid: 16 bytes`,
    `name[name_len]`. The name is in the value and not in the key for the same
    reason a dirent's is: a 24-byte key cannot hold one, and F9's collision rule
    applies here too.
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

F13c. A commit that replaces a tree MUST put the blocks it orphaned into the pending-free
     tree, keyed by its own generation, and MUST NOT return them to the free-space tree in
     that transaction. It MAY release pending runs whose generation is below the floor —
     the higher of what the live subvolume records say and the superblock's `oldest_live` —
     and it MUST report what it released and what still waits.

F14. Reachability is the definition of in use. A block is in use if it is reachable
    from any live subvolume root, from the subvolume tree, from the free-space tree,
    or from the pending-free tree; the free-space tree MUST agree with that set, and
    the check that it does is `fsck`'s central test, not the mount's.

### 8.1 What the allocator verifies before it hands anything out

The walk checks a free-space tree's nodes and its value lengths; it does not check what
the numbers in those values *mean*, because a tree of runs is a tree of intervals and an
interval can be wrong in ways a checksum cannot see. F14 defers "does this set match what
is reachable" to `fsck`, which is a different question: reachability needs the whole
filesystem. What the allocator can and must check before it allocates anything is smaller
and cheaper, and losing it hands the same block to two owners.

F13a. A free run MUST BE a non-empty range inside the allocator's own space: `start` at
     least 2, `blocks` at least 1, and `start + blocks` at most `block_count`. The runs
     MUST NOT overlap each other. A mount that is asked to allocate MUST refuse a
     free-space tree whose runs violate any of those, naming the run, what it claims and
     the reason, and MUST decline to allocate — a filesystem whose free space is
     self-contradictory is one whose next write corrupts it.

F13b. A run in the pending-free tree MUST NOT overlap a run in the free-space tree. The
     two are different answers to "may this block be handed out": the free-space tree
     says yes now, the pending tree says "yes, once the snapshot that pins it is gone".
     A block in both is a block that will be handed out twice — once by this transaction
     and once when the pending run drains — so the overlap is refused.

The mount reports the pending set's size (F13) and the allocator reports the free space
in the same order it reads it: the free-space tree first, then the pending tree, then the
allocation questions. A boot asks them in this order, and each line is a statement about
the numbers the line above established:

```
ofsfs: free space: 112 blocks in 1 run, the first at 16
ofsfs: pending free: 0 blocks in 0 runs, so nothing waits for a snapshot
ofsfs: the allocator handed out block 16, and 111 blocks remain
ofsfs: the allocator handed out blocks 17..22, and 106 blocks remain in 1 run
ofsfs: a 107-block request is refused, and 106 blocks are free
ofsfs: the allocator handed out blocks 22..128, and the free space is empty
```

The last two are the point of asking rather than asserting: first-fit with splitting is
arithmetic, and the arithmetic is only observable if a run is cut, a request is refused,
and the tree is emptied. The refusals of F13a and F13b read:

```
ofsfs: free space: the run at 30 is 0 blocks, and a run is at least one block
ofsfs: free space: the run at 1 of 8 blocks starts inside the superblock's own blocks
ofsfs: free space: the run at 120 of 16 blocks ends at 136, past block 128
ofsfs: free space: the run at 20 of 8 blocks starts before the run at 16 ends at 24
ofsfs: free space: the run at 40 of 8 blocks is free and pinned at once, so it would be handed out twice
```

and any of them is followed by `ofsfs: the free space does not add up, so nothing is
allocated`, which is what stops a commit that would otherwise trust it.

Each of the five was then removed and the image that exists to break it booted against
the hole. The results are the argument for the rule, and two of them are worse than a
wrong sentence:

| Break | What the run said |
|---|---|
| a run is at least one block | `free space: 0 blocks in 1 run, the first at 30`, then `a one-block request was refused on a filesystem with free space`: an empty run is counted as free space and cannot be used, which is the shape of a number that is not one |
| a run stays out of the superblock's own blocks | `free space: 8 blocks in 1 run, the first at 1` and **`the allocator handed out block 1`** — the secondary superblock's own block, handed to the next write |
| a run ends inside the filesystem | `the allocator handed out blocks 126..136, and the free space is empty`: a sixteen-block run at 120 on a filesystem of 128 blocks is spent to the end of a filesystem that is not there |
| runs do not overlap | sixteen blocks in two runs of eight that share four: first-fit hands out `17..22`, which contains block 20 that the second run also claims, and the list can no longer be emptied — `the whole free space could not be handed out` is what double counting looks like from the caller's side |
| a block is not free and pinned | no refusal, and the free space reported as sixteen blocks when eight of them are pinned: the allocator would hand out a block that the pending set is holding for a snapshot that still exists |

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
2. **Walk.** Landed. Descend the four trees from the superblock, verify every node's
   checksum and generation, count nodes and items per type, and print the count. A
   deliberately corrupted copy of the block at a known level MUST fail the walk with
   a line naming the block.

   One thing this commit had to add to the format: F10 says the trees are walked, and
   "walked" is not a check. F10a–F10c are what the commit implements, and each check
   they ask of a node has an image that only it can refuse — built wrong and then
   sealed, so the checksum verifies and the check named in the test is the one that
   fires. Without that discipline the interesting cases are unreachable and the walk's
   refusals would be code no disk ever takes. Eighteen tree images: seventeen that
   refuse, and one that must not — an empty tree, which F10 defines as legal and which
   the walk still has to count around.

   The image is no longer four zero roots. `scripts/mkdisk.py` writes a root tree three
   levels deep — one root, two internal nodes, three leaves — holding four inodes (a
   directory, two files, a subdirectory) and two dirents; a subvolume tree naming the
   root subvolume; and a free-space tree with one run. A walk that handled leaves only,
   or that assumed depth 1, fails on it, which is what makes the counts in §7.2 a
   measurement and not a claim. The image also carries two data blocks and the two
   extent blocks that name them, which this commit writes and does not descend: an
   inode's data is its own tree (F8), and following one is commit 3's job. A host-side
   reader written from §7.1 alone agreed with the writer before the kernel was asked,
   and the kernel then printed the same counts — 6 nodes and 6 items in the root tree,
   1 and 1 in each of the other two.
3. **Read a file.** Landed. F17–F23, and what they cost: a lookup descends by the
   range rule and verifies every node it touches with the walk's own two functions, so
   there is one definition of what a node must satisfy and not two; a path is resolved
   one component at a time by the name's hash with the name bytes as F9's tie-break; a
   file's bytes are its extents, tiled, with a hole reading as zeroes and a gap refused;
   a listing comes out in the tree's order, which is the hash's.

   The image grew a fourth file to make the hole a tested thing rather than a described
   one: 65 539 bytes, one data block and one hole, so the boot prints the three bytes
   before the hole, the three after it, and the hole's own three zeroes. Two checks
   came out of writing it: F9's `ftype` has to agree with the inode's `mode` (two
   answers about one file, and one of them is a lie), and a key is a claim about the
   name — an entry keyed below its own name's hash is an entry no lookup could find.
   Both are refused by name, and both have an image.

   A read is also bounded by what it can hold, and that bound is F23: an inode's `size` is
   four bytes a damaged disk rewrites as freely as any other, and the reader sized its
   buffer from it before an extent had proved anything, so a terabyte inode was a
   terabyte allocation. A size larger than the filesystem's capacity — and, in this
   implementation, larger than the arena — is refused by name. Removing that check does
   not make a wrong read, it makes an allocator panic, and the panic cannot even print
   the number: the fourth check in this project whose absence is a crash.

   Fourteen disks hold the read path: eight that damage what a file is made of (a gap, an
   extent out of order, an extent covering more blocks than the file has, an inode that
   claims a terabyte, a compressed extent, a hole with a block, an extent of no blocks,
   an extent pointing past the filesystem), four that damage what a name is made of (a
   key that lies about its name, an entry keyed below its hash, an `ftype` that
   disagrees, a `name_len` that runs past its value), one that puts an inode in a file's
   extent tree so the sentence has to name the right tree, and one bad sector under the
   extent tree, damaged after the block was sealed, which is what proves the read
   verifies what the walk verifies.
4. **Write, snapshot, rollback.** The allocator, the commit path, snapshots and
   deferred frees; the acceptance line's "install, reboot, still present" and
   "instant snapshot and rollback" are this commit and the store on top of it.

   Started in two parts. The block encoder is first: `ofsfs::write` builds a leaf in a
   64 KiB buffer, refuses a pad that is not zero, keys that are not increasing, and items
   that do not fit, and seals it with F5's checksum. The vector in §7 — 128 bytes,
   `16875adba41edd5e` — is computed by `scripts/mkdisk.py` as well, so the two
   implementations of the layout are compared and not just each one against itself.

   Then the commit path, with a snapshot as its first transaction (F11, F15): the new
   subvolume leaf and the new free-space leaf are built in memory, both blocks are taken
   from the allocator, written, and only then does the superblock name them — primary,
   flush, secondary, flush. The snapshot costs two blocks here because the free-space tree
   changes in the same transaction; a filesystem that recorded an allocation in the
   subvolume tree and not in the free space would offer the same block to the next writer,
   which is what the allocator refuses one layer down.

   The two-boot test is the acceptance line's "still present": one disk, booted twice, and
   the second boot must mount generation 2 and read `subvolumes: 1 node, 2 items`. That
   test found the commit's first bug, and it was a good one: the free-space leaf was built
   from the runs read *before* its own block was taken, so the leaf recorded block 17 as
   free while living in block 17. A single boot cannot see that — the in-memory free space
   was right — and the second boot printed `111 blocks in 1 run, the first at 17` where the
   honest answer is `110 blocks ... at 18`.

   A file, next: `create_file` writes one data block, the file's extent leaf, an inode, a
   dirent in the root directory, and the free-space leaf — four blocks, one commit — and
   the boot reads the file back through the read path after a second mount
   (`/written.txt reads 41 bytes`). The root tree is rebuilt whole rather than path-copied:
   every node is a fresh block, which is what makes the commit copy-on-write, and it costs
   the tree's height in blocks per insert instead of one. A rebuild also collapses what the
   image built deep on purpose — eleven items fit in one leaf, so the three-level tree
   becomes one node, and the second mount says `3 nodes, 14 items` where the image's own
   mount said `8 nodes, 11 items`. Legal, cheaper, and the reason a real filesystem
   path-copies instead.

   Two bugs, both found by running it:

   - The second commit used the superblock the first one was given, so both wrote
     generation 2 and the snapshot's roots — read before the file existed — silently undid
     the file. `Tx::finish` now returns the superblock it committed, and the caller that
     wants a second transaction builds on that one.
   - The kernel outgrew the BIOS image's 2 MiB by carrying 1.6 MB of debug sections the
     loader never reads. The image now gets a stripped copy (643 KB); the target binary
     keeps its symbols.

   And a rollback, which is the snapshot's other half (F12): the root subvolume's record is
   pointed at the snapshot's root and generation, which is one insert into the subvolume
   tree and nothing else — no block is copied and none is deleted, and the blocks the file
   used stay reachable from the snapshot that named them before it was written. The boot
   asks the three in the order that makes the last one mean something: the snapshot is
   generation 2, the file generation 3, and the rollback generation 4, after which the
   second mount reads `6 nodes, 9 items` and the read path says
   `/written.txt: no entry named "written.txt" in inode 1`. A snapshot taken after the file
   would have made every one of those assertions true for the wrong reason.

   The second boot starts from the rolled-back filesystem and does the three again —
   `generation 5 committed`, a rollback at 6 — which is what makes the persistence test a
   statement about the disk and not about a cache.

   Deferred frees arrived with it. A rebuild leaves the previous tree untouched and
   unreachable, so those blocks are garbage the moment the commit lands — but a snapshot
   taken before it can still reach them, so they go into the pending-free tree keyed by the
   freeing generation (F13c) instead of back on the free list. The drain releases a run only
   when its generation is below the floor, and the floor is the higher of two statements:
   what the live subvolume records say, and the superblock's `oldest_live`. An image whose
   records all say generation 1 and whose `oldest_live` is 1 never releases anything —
   correct, and the state the boot's own image is in. An image that names `oldest_live: 5`
   releases the six blocks the file's commit orphaned, printed as `6 pending blocks came
   back at generation 4, and 0 still wait for a snapshot`.

   The two snapshot syscalls (`specs/syscall-ofs.md` F24, F25) are the first callers that
   reach the filesystem from outside the kernel's own tests, and they found what the tests
   could not: an id that was the generation the commit would write rather than the one the
   record stores (so a snapshot could not be found again), a duplicate name reported as
   success because the commit path treats it as a no-op, and — one level up, and the one that
   mattered — a self test that committed three generations and left the mount naming the
   first of them, so the test after it rebuilt from that generation and replaced them. The
   log said so plainly, once someone read the numbers in order: generations going backwards.

   Two of the commit's own rules were broken and run, and one of them honestly shows
   nothing:

   | Break | What the run said |
   |---|---|
   | the "already in this directory" check removed | the commit builds a dirent whose key equals an existing one, and the *encoder* refuses it: `write: item 2 is not after the item before it`. The write is still refused and the boot still says `the file did not commit` — what the check buys is the sentence, which names the file and not an item index |
   | F15's block order reversed, so a parent can land before its children | **no difference**: both boots commit, both mount, the file reads back. The rule is about the order of writes to the medium, and a harness that cannot cut the power between two of them cannot see it — which is `§10`'s "power loss, for real", stated as a measurement and not as a doubt |

   Then the part everything else has to trust: the allocator (§8.1). It reads the free-space and pending-free trees as runs, checks what
   the numbers in them claim (F13a, F13b), and answers four allocation questions whose
   answers have to agree with each other. Five images hold the refusals to it, and the
   breaks that removed each check are recorded in §8.1: the boundary rule's absence hands
   out `blocks 126..136` on a filesystem of 128 blocks, and the superblock rule's absence
   hands out block 1, which is the secondary superblock. Nothing is written yet — the
   tree that records an allocation is the commit path's, and an allocator that updated
   the free space before the commit would be the one thing COW exists to avoid.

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
- **A streaming read.** `read_window(path, inode, offset, length)` exists and is asked at
  boot — five bytes at offset 6, three bytes inside a hole, and a window past the end that
  is empty rather than an error — so a caller that knows what it wants is no longer bounded
  by the file. What does not exist is the interface above it: nothing yet keeps an offset
  between two calls, and the boot's own read is still whole-file, which is why the paragraph
  below still describes it. This slice's reader hands back a whole file in one `Vec` when it
  is asked for the whole file, so what that call can read is bounded by the arena and not by
  the file: the kernel's heap has an
  upper bound of 256 MiB and a boot holds other things in it, which is why the refusal
  F23 prints is the smaller of the filesystem's capacity and that bound. A file larger
  than the arena is refused by name, honestly, instead of being read in pieces. A window
  (`read(file, offset, length)`) is what removes the limit, and it belongs to the commit
  that gives the VFS a `read(2)` rather than to this one.
- **Power loss, for real.** F15 is argued and tested by cutting a host-side image
  between transactions, not by pulling a battery. The difference is that a real
  loss can reorder writes the device had accepted; virtio-blk with a flush between
  the two superblock writes is the best this slice can do, and `fsck` after an
  unclean image is what the acceptance line measures.
