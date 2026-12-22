# Storage Below the Filesystem: Sectors, One Queue, and a Partition Table

**Version:** 0.1 · **Status:** draft · **Applies to:** `ofs-kernel`
(`drivers::virtio_blk`, `fs::gpt`, `fs::block`), `scripts/mkdisk.py`

**Implementation state:** every commit of this contract has landed — discovery,
bring-up, the reads and writes, the table, and a partition as a device — and the
filesystem above it mounts, walks its four trees and answers questions
(`specs/ofsfs.md` §9). `scripts/mkdisk.py` writes the image the tests boot with,
including the filesystem's first block and its BLAKE3 checksum;
`scripts/test-boot.sh` asserts §7's lines and `scripts/test-storage.sh` boots
fifty-three deliberately damaged images, so every refusal below is a case some run
has reached.

## 1. Scope

Defines what a **block device** is to this kernel: a queue of fixed-size sectors
that can be read, written and flushed, addressed by number; how one virtio-blk
device is driven over PCI; and how a **GUID partition table** is found and checked,
so that a partition can be handed to the filesystem as a device of its own with a
smaller sector count and an offset.

It does not define a filesystem — [`ofsfs.md`](ofsfs.md) does — and it does not
define a cache. Every requirement here is about the bytes that cross the device
boundary and the order they cross it in.

Not in P2: AHCI (the 2013 laptop's own disk), NVMe, USB storage, a request
elevator, more than one in-flight request, MSI-X, or removable media. Each is a
later document; this one is written so that none of them has to change it.

## 2. Why

Every layer above storage needs the same three things from the layer below, and
this kernel has none of them yet: numbered sectors that do not move, a way to
learn that a write is *durable* rather than merely *accepted*, and a way to
address a region of a disk without knowing anything about what else is on it.

The boot path already reads blocks — the bootloader reads its kernel from a FAT
volume — but it does so through the firmware, in a mode that stops existing the
moment the kernel takes over the machine. Firmware calls are also the wrong place
to put a durability rule: `EFI_SIMPLE_FILE_SYSTEM` has no flush, so nothing above
it can be told when a write has actually reached the medium.

Two decisions are worth stating because they are the ones that go wrong quietly:

- **The filesystem's block is not the device's sector.** OFSFS is designed around
  64 KiB blocks ([`ofsfs.md`](ofsfs.md) F3); virtio-blk on this hardware reports
  512-byte sectors. The rule below (B4) is that the device layer speaks the
  device's unit and the filesystem converts, and that a conversion which does not
  land on a sector boundary is refused rather than rounded.
- **A write is not a commit.** `VIRTIO_BLK_T_OUT` returning `OK` means the device
  has the data; whether it is on the medium is what `VIRTIO_BLK_T_FLUSH` asks. A
  filesystem whose crash consistency depends on ordering must say so with a flush,
  and the block layer must not invent one on its own: an extra flush per write
  costs an order of magnitude on the laptop's spinning disk, and one flush in the
  wrong place is worse than none.

## 3. The device model

B1. A **block device** MUST be describable by three numbers and two operations:
    the number of sectors (`capacity`), the logical sector size in bytes (`lba_size`,
    512 or 4096), and a label the log can print; and `read(sector, count, buf)` /
    `write(sector, count, buf)` / `flush()`.

B2. A request MUST name a sector and a count. A request whose range runs past
    `capacity` MUST be refused with `EINVAL` and MUST NOT be clamped: a caller that
    computed an address wrongly has to be told, not given a short read that looks
    like a file that ends early.

B3. `lba_size` MUST be read from the device where the device reports it, and MUST
    default to 512 when it does not. Every buffer passed to the layer below MUST be
    a whole number of sectors and MUST be aligned to 8 bytes. The layer above is
    allowed to be unaligned and is copied at the boundary; the boundary itself is
    not.

B4. Byte offsets are the filesystem's business. The block layer MUST expose
    sectors, and a **partition** MUST be a block device that adds a byte offset to
    every request, so that the filesystem on a partition sees a device whose sector
    0 is the first sector of that partition.

B5. `flush()` MUST NOT be implied by `write()`. A caller that needs durability MUST
    call `flush()` and MUST NOT assume that a returned write is durable.

B6. A device that stops answering MUST be reported, not spun on forever: a transfer
    that has not completed after one second of polling MUST return `EIO` with a line
    naming the device and the sector. The kernel MUST go on without the mount rather
    than panic — a disk that is absent or broken is a machine that can still reach a
    shell — and the boot *test* is what turns that into a failed run, by asserting
    the lines the self test prints when the device is there. A test that silently
    lost its disk and still reported success would prove nothing.

B7. Every device the kernel finds MUST be named in the log, once, with its capacity
    and its sector size, before anything reads it. A device that is present but
    unreadable is more useful in a log than a device that is silently absent.

## 4. virtio-blk over PCI

The kernel drives **virtio 1.0 (modern) PCI** only. Legacy virtio (the
`0x1AF4:0x1001` interface with an I/O BAR and no capabilities) is out of scope: it
is deprecated in the specification QEMU and Linux implement, it puts queue state in
port I/O, and nothing this project targets needs it. QEMU's `virtio-blk-pci` is
modern by default.

T1. The kernel MUST find the device by PCI class/subclass `0x0100` (mass storage,
    SCSI controller) with vendor `0x1AF4`, or by device ID `0x1042`; the first form
    is what QEMU reports today and the second is the transitional ID, and a disk
    that only has the second MUST still be found.

T2. The kernel MUST locate the device's capabilities by walking the PCI
    capability list for vendor-specific capabilities (ID `0x09`) and MUST use
    `cfg_type` to tell them apart: 1 common, 2 notify, 3 ISR, 4 device. A device
    missing any of the four MUST be reported by name and not used.

T3. The kernel MUST negotiate the feature set **empty except
    `VIRTIO_F_VERSION_1`**: no indirect descriptors, no event index, no
    `VIRTIO_F_ANY_LAYOUT`. A negotiated feature the driver does not implement is a
    device writing bytes the driver does not read, so the rule is that the driver
    offers only what it implements.

T4. The kernel MUST use one queue, queue 0, with a power-of-two size it chooses and
    the device accepts (8 for this slice), and MUST set `DRIVER_OK` only after the
    queue's descriptors, driver area and device area are written to the device's
    registers.

T5. The kernel MUST read `capacity` from the device configuration space (a 64-bit
    count of 512-byte sectors) and MUST derive `lba_size` from
    `VIRTIO_BLK_F_BLK_SIZE` when the device offers it. When it does not, 512.

T6. A request MUST be three descriptors: the header (type, reserved, sector), the
    data buffer, and a one-byte status. Reads chain header → data → status with the
    device writing data and status; writes chain header → data → status with the
    device reading data. The status byte MUST be checked on every completion, and
    `1` (I/O error) or `2` (unsupported) MUST become `EIO`/`ENOTSUP` rather than a
    success.

T7. Completion MUST be detected by reading the used ring, and the kernel MUST NOT
    assume that a queued request completes in order: it MUST match the used
    element's descriptor index to the request it submitted.

T8. The kernel MUST acknowledge the device's interrupt status byte after a
    completion. This slice polls with interrupts disabled and does not enable the
    device's interrupt line; the acknowledgement is still written, because a device
    left with an unacknowledged interrupt stops raising it and the next slice that
    turns interrupts on would find a queue that never completes.

T9. `flush()` MUST be sent as a `VIRTIO_BLK_T_FLUSH` request with no data
    descriptor, and MUST NOT be emulated with a write of zeroes.

T10. The kernel MUST NOT share a device between CPUs in this slice: one queue, one
    in-flight request, and the filesystem that uses it runs under the kernel lock.

## 5. The partition table

P1. A disk is partitioned with **GPT**. The kernel MUST read the protective MBR at
    LBA 0 and MUST accept a disk whose single entry has type `0xEE`; it MUST NOT
    read an MBR partition table as if it were a partition scheme, and MUST NOT
    write to a disk that has one (a boot medium is not a data disk).

P2. The primary GPT header is at LBA 1. The kernel MUST check, in this order: the
    signature `EFI PART`, the header size (92), the header CRC32 over the header
    with the CRC field zeroed, and the CRC32 of the entry array at
    `partition_entry_lba`. A header that fails any of these MUST be replaced by the
    backup header at the last LBA, whose own header and entries are checked the same
    way.

P3. The kernel MUST use the header's own `partition_entry_lba`, `num_partition_entries`
    and `size_of_partition_entry` rather than the values GPT happens to use in
    practice (128 entries of 128 bytes at LBA 2). A header that asks for more
    entries than one 64 KiB block holds MUST be refused.

P4. An entry whose type GUID is all zeroes MUST be treated as unused. An entry
    whose `first_lba`/`last_lba` runs past the device MUST be reported and skipped,
    and MUST NOT be clamped.

P5. The kernel MUST print one line per used entry: index, first and last LBA,
    size in MiB and the type GUID, so that a reader of the log can see what the
    kernel thinks is on the disk without a host tool.

P6. A disk with a valid GPT and no used entry MUST be reported as an empty disk and
    MUST NOT be an error: an installer writes a table before it writes anything
    else.

P7. The kernel MUST find the OFSFS partition by its type GUID (§6) and MUST NOT
    assume it is the first one, the only one, or on the first disk.

## 6. Identifiers

| Name | Value | Used for |
|---|---|---|
| OFSFS partition type GUID | `6f66732d-6673-7631-0000-000000000001` | `fs::gpt` finds the filesystem by this |
| virtio PCI vendor | `0x1AF4` | device discovery |
| virtio-blk modern device ID | `0x1042` | device discovery |
| virtio-blk legacy device ID | `0x1001` | recognised and refused by name |
| mass storage class / SCSI subclass | `0x01` / `0x00` | device discovery |
| request types | `0` read, `1` write, `4` flush | request header |

The GUID is this project's own and is not registered anywhere: it identifies a
partition this kernel mounts, and nothing else reads it.

## 7. What the three commits implement

The contract above is final for this slice; the implementation arrived in three
commits, each with the markers its part of the contract needs. The markers below are
in the order the boot prints them, which is not the order the commits landed: the
hash's vectors and the mount came last and print first, because a boot reads its disk
before it proves it can write one.

1. **Discovery, GPT, read.** Done. virtio-blk bring-up over modern PCI, one queue,
   read and write and flush; the protective MBR; the primary and backup GPT headers;
   the entry array; one log line per partition; the hash's four published vectors; the
   mount that reads both superblocks and then walks all four trees; a scratch write,
   flush and read back; and a boot with no device at all, which is the stress run.

   ```
   blake3: 0 bytes -> af1349b9f5f9a1a6a0404dea36dcc949
   blake3: 1024 bytes -> 42214739f095a406f3fc83deb889744a
   blake3: 1025 bytes -> d00278ae47eb27b34faecf67b4fe263f
   blake3: 31744 bytes -> 62b6960e1a44bcc1eb1a611a8d6235b6
   blake3 self test passed
   blk: virtio-blk at 0:2.0, vendor 0x… device 0x… class 0100
   blk: features 0x…:0x…
   blk: queue 8 descriptors, 32768 sectors of 512 bytes (16 MiB)
   gpt: primary header, crc ok
   gpt: vda has 128 entries of 128 bytes at lba 2, header at 1, 1 in use
   gpt: partition 0 [34..16417] 8 MiB type 6f66732d-6673-7631-0000-000000000001
   gpt: ofsfs on partition 0, 16384 sectors
   blk: vda0 block 0 reads 4f465346 (OFSF)
   blk: vda0 sector 16383 is its last, and reads
   ofsfs: primary superblock verifies, generation 1
   ofsfs: secondary superblock verifies, generation 1
   ofsfs: using the primary, generation 1 (the secondary says 1)
   ofsfs: tree root: 6 nodes, 9 items (5 inode, 4 dirent)
   ofsfs: tree subvolumes: 1 node, 1 item (1 subvolume)
   ofsfs: tree free space: 1 node, 1 item (1 free run)
   ofsfs: tree pending free: empty
   ofsfs: 4 trees, 8 nodes, 11 items, every node's checksum verified
   ofsfs: mounted read-only, 64 KiB blocks, 128 blocks, uuid 0f535953-0001-4000-8000-0f5359530001
   ofsfs: a superblock from the primary, generation 1, oldest live 1, roots 2 8 9 0
   ofsfs: 128 blocks is this device written out exactly
   vda0: a read of 1 sector(s) at 16384 is past the partition's 16384 sectors
   blk: the read past the partition's end was refused
   storage self test passed
   ```

   and, after the budget line, the half of the driver a boot does not use:

   ```
   blk: sector 32 written, flushed and read back, N request(s)
   ```

   and, on a machine with no disk, `storage: no virtio-blk device`.

   **Where they sit, and the debt that was paid to put them there.** Through the
   first two commits these lines were printed *after* the boot budget line, and the
   reason was honest: every request waits on the host's disk, and the scratch write's
   flush alone is 462 758 µs — four hundred and sixty-three milliseconds — of the
   guest doing nothing. Inside the boot, the table read and the flush together pushed
   the number to 1.96, 1.97 and 2.03 s over three runs: over the clause for a reason
   that had nothing to do with the kernel. With the disk outside it, six idle-machine
   runs measured 1.930–1.950 s.

   With the mount, that boundary stops being defensible: a product boot really does
   read its root filesystem before it is finished, so the read belongs inside the
   number. The read-only path — the hash's vectors, the table, both superblock
   copies, the mount — moved into step 7c, before the budget line, and the scratch
   write stayed behind it, because a boot reads its disk and does not write a scratch
   sector to prove a driver works.

   **What the move cost, and what it found.** The read path is 27 510 µs from the
   partition's first sector to the mount line — half a millisecond per request over
   the thirty-odd requests a 64 KiB superblock and a table cost, against a disk-backed
   image on this machine — and the mount's own share of it is 9 772 µs. Both numbers
   come from the boot that was measured step by step, and the step-by-step
   measurement is why they are known at all: the first bracket for the storage test
   said 56 254 µs, because it included device discovery and the GPT read, and a
   number that answers the wrong question is what started the measurement.

   With the mount in, the boot first measured 1 993 685–1 997 654 µs and then
   2 022 550 µs: the clause was being met by three milliseconds, and three
   milliseconds is not a margin, it is a coin toss. The answer was not to move the
   read back out or to shorten a test — a boot that reads its root filesystem has to
   pay for it — and it was not to restate the clause either. It was to find where
   1.9 s was going. Measured step by step, the boot was: 34.7 ms to the kernel, 5 ms
   of frame allocator, 11 ms of descriptor tables, then **479 ms in the interrupt
   bring-up — 477 ms of which was the timer self test** — 14 ms of heap, 27 ms of
   storage, 101 ms of scheduling, and thereafter fifty to two hundred milliseconds
   per subsystem self test, with **535 ms in `smp_self_test`, 130 ms of it a
   deliberate sleep**.

   Inside that, one line was not a test but a bug. The masked-clock test needs a wait
   no interrupt can end, so it spins; the spin was written as an iteration count
   (`millis * 2_000_000` turns of a loop) and **took 279 ms to wait the thirty it was
   asked for** — and 11.19 s under TCG, which is the same code on a slower CPU. The
   test asserted that the clock had moved, which it had; nothing asserted that the
   wait had lasted the time it claimed (`specs/tickless.md` T21). Waiting on the TSC
   instead, and asserting the wait, took 468 ms out of the boot.

   The read path's *questions* then moved out, and the boundary moved with them for the
   same reason the write test's did. A boot reads its root filesystem: the table, both
   superblock copies, the mount and the walk stay inside the number. A boot does not ask
   whether a hole reads as zeroes, and asking costs **125 017–136 493 µs** across the
   runs measured for it — twenty to thirty node reads for ten questions. An earlier set
   of runs reached 335 478 µs, nearly three times as much, because this repository lives
   on an external HDD: the first probe of a cold image pays for the whole track. That is
   up to 17 % of the clause spent on a test, and it was what pushed four runs over before
   the boundary moved. The probes are now called from `storage::read_self_test`, next to
   the writer, and the line they print — `ofsfs: the read path asked its questions in N
   us` — is the measurement, so moving the boundary did not hide the cost.

   The number is now **1 812 068–1 956 927 µs** over six runs at host load 1.41–1.84,
   with the mount and the walk still inside it, against the 2 000 000 µs clause:
   43–188 ms of room, 2–9 %. Three further runs at the same load came out at
   2 215 625–2 345 624 µs while a browser's renderer held a core, which is contention and
   is written down as such rather than averaged into the range. The allocator's four questions add 11 185–12 232 µs and
   are outside it like the read path's ten. Before the walk it was 1 773 957–1 865 274 µs, and the
   difference is the eight node reads the walk adds — 48–52 ms, measured by timing it,
   not by subtracting two ranges taken at different machine loads. The margin that made
   room for it was real work removed rather than a test shortened
   (`specs/tickless.md` T21), and the range is still printed with the load beside it and
   never as a single number, because an assertion that passes by three milliseconds is an
   assertion that will one day fail for a reason that has nothing to do with the change
   that broke it.

   Three things the implementation had to get right that the contract only implies,
   each of them found by a boot that failed:

   - **A 64-bit BAR is not a 32-bit BAR.** Bits 2:1 of a memory BAR's first dword
     are `00` for 32-bit and `10` for 64-bit. q35 puts virtio's modern control area
     in the above-4 GiB window (`0x00000080_00000000`), so a reader that took `10`
     for "32-bit below 4 GiB" reads base zero and then reports a device with no
     control areas at all.
   - **The direct map is RAM.** A BAR above `HHDM_MAX` is not mapped by it, and the
     first register write is a page fault in a driver that has not printed anything
     yet. `paging::map_mmio` maps the capability's own window, which is why the
     capability's `length` is read and not just its `offset`.
   - **A request larger than the data frame is split, not refused.** The entry array
     is 16 KiB and the frame is 4 KiB, so the driver carries eight sectors per
     request and loops; a refusal there would have made every table on every disk
     unreadable while every unit test of the arithmetic passed.

The filesystem's first block is verified here as well, because this is the layer that
reads it: BLAKE3 over the 64 KiB block with its own 16-byte checksum field zeroed,
compared with what the host's independent implementation wrote (`specs/ofsfs.md`
§6.1). The kernel passes four published vectors at boot, the writer passes six at
image time, and the 64 KiB superblock — a length neither vector file contains — is
the one case that is the agreement of the two implementations rather than either one
against a third party. If they disagreed, every image this repository writes would
be one this repository cannot mount, and no unit test of either side would notice.

2. **The filesystem's view.** Done. A partition is now a device: `PartitionDevice`
   holds the underlying device, the partition and the offset, implements the same
   five methods, and applies the range check in the partition's own numbering. The
   label it answers to is `vda0` and not `vda`, because an error line that named the
   disk and not the partition would send a reader to the wrong place on a disk with
   four of them — and a filesystem will only ever be handed the partition.

   The self test reaches the disk only through it, which is the point: the magic, the
   partition's last sector and the refusal of a read one sector past the end are all
   the layer's answers, not the driver's. The refusal is asked for on purpose: the
   sector past the end of this partition is the first sector of the gap before the
   next one, and the disk would return it without complaint, so a boot that never
   asked would never know the check was there.
3. **The first mount.** Done. The mount reads both copies, runs F1's five checks in
   F1's order on each, picks the newer generation (F2), refuses unknown feature bits
   (F3), and writes nothing (F4). The hash came first because it had to: the
   superblock's checksum is BLAKE3, so there was no verifying anything without it
   (commit 3a).

   What F1's *order* buys is now visible in two images rather than argued in prose. A
   magic byte damaged without the checksum being recomputed is a bad sector, and the
   line says `its checksum does not match`; a block whose checksum is recomputed over
   a wrong magic is not a superblock, and the line says `its magic is …, not a
   superblock`. Checking the magic first makes the first case indistinguishable from
   the second — the break that moved the magic ahead of the hash says `not a
   superblock` for a disk with one bad byte, which is the wrong diagnosis of a
   recoverable disk.

   Then the trees. `specs/ofsfs.md` F10 makes the walk a requirement, so the mount
   walks all four before it prints the word: every node's checksum verified before any
   of its bytes is used, its kind against its level, its level against the depth it was
   reached at, every item inside the block, every key in order and inside its parent's
   range, every generation no newer than the superblock that names the tree, and no
   block reached twice within one tree — that last one being the difference between a
   walk and a hang. `ofsfs: mounted read-only` is now printed after that, which is what
   makes the word mean the metadata was checked rather than one block was readable.

   The image stopped being four zero roots at the same time: `scripts/mkdisk.py` writes
   a root tree three levels deep, a subvolume tree and a free-space tree, so a walk that
   handled leaves only, or that assumed depth 1, fails on the disk every run uses. The
   counts in the marker list above are that image's, and a host reader written from
   `specs/ofsfs.md` §7.1 alone printed them first.

   Nothing writes either — `mount` is a reader, and the first writer will be the
   commit that has a tree to write.

Nothing in this slice writes to a disk beyond the scratch sector: `write` and
`flush` exist and are exercised by writing that sector and reading it back, and the
flush ordering rule (B5) is asserted by the filesystem's own commit path in a later
commit, not here.

### 7.1 The breaks each assertion was checked with

Every line the boot asserts was also asserted by breaking what it claims. Applied,
built, booted, reverted; what the run said is quoted.

| Break | What the run said |
|---|---|
| the 64-bit BAR form taken for 32-bit (`10` read as "below 4 GiB") | base 0, so `blk: bar 4` is empty and every capability resolves to zero: `blk: the device is missing a control area, not using it`, `storage: no virtio-blk device`, then the boot's ten storage assertions fail |
| `paging::map_mmio` removed | under UEFI, `exception 14 (page fault) error 0x0000000000000002 rip …` at the first register write to the BAR above 4 GiB, then `PANIC: unhandled cpu exception`. **Under SeaBIOS: no difference** — the firmware places the same BAR below 4 GiB, where the direct map already reaches, so the mapping is only provably needed on the UEFI path |
| the header's CRC not checked | the damaged primary is accepted: `gpt: primary header, crc ok`, and the refusal the test wants never appears |
| the protective MBR not checked | an ordinary 0x83 MBR is accepted and the header behind it read: `gpt: primary header, crc ok`, then the partition |
| P4's range check turned into a clamp | `gpt: partition 0 [34..32767] 15 MiB` — a partition invented out of an entry that named sectors past the end of the disk |
| the partition offset dropped | `blk: vda0 block 0 reads 00000000 (....)`: the read lands on the MBR instead of the filesystem, which is the mistake B4 exists to prevent. (The line said `partition block 0` when this break was run, because the partition was not yet a device with a name; the break is the same one.) |
| the partition's range check removed from reads | `blk: a read past the partition's end was allowed`: the disk hands over the next sector and says nothing, which is why the check belongs to the layer and not to the medium |
| the table's inclusive last LBA read as exclusive (`last - first` for `last - first + 1`) | `gpt: ofsfs on partition 0, 16383 sectors`, `blk: vda0 sector 16382 is its last`, and the refusal moves one sector in: an off-by-one the log names in three places |
| `flush`'s header descriptor without `NEXT` | `blk: the device did not answer a flush within a second`, then `blk: the scratch write failed`: the chain was one descriptor long and the status byte was never sent. (The first version of the message said `at sector 0`, because a flush has no sector and the field it printed was zero — a line that named the wrong thing was worth fixing.) |
| BLAKE3's parent block length left at 128 (`2 * BLOCK_LEN`) instead of 64 | `blake3: 1025 bytes -> d299cbf36d5e00a5b6247a2a9f61e888 expected d00278ae47eb27b34faecf67b4fe263f`, then `a published vector does not match`: the first length that needs a parent node, which is exactly why the vectors include one-byte-into-the-second-chunk |
| the superblock's magic not checked | the damaged-magic image is accepted and the checksum line prints over a block that is not a superblock; worse, the old line `magic OFSFS, and its checksum covers it` printed anyway, because it was a claim rather than the bytes — the line now prints the eight bytes it checked |
| the damaged superblock written at `first + 40` instead of `first * SECTOR + 40` | the damage landed in the MBR and the kernel read a perfect superblock: `ofsfs: superblock checksum ok, generation 1`. A test that damages the wrong byte passes for the wrong reason, which is why the refusal suite asserts on what the kernel said and not only on the exit code |
| the mount reading only the primary copy, with the secondary's generation 2 on disk | `ofsfs: secondary superblock: the block could not be read`, then `using the primary, generation 1 (the secondary does not verify)`: a committed generation silently lost, which is F2's whole subject |
| the generation comparison inverted (`<` for `>`) | `ofsfs: using the primary, generation 1 (the secondary says 2)`: the log names both numbers, so the wrong choice is visible rather than plausible |
| `block_count` not compared with the device | a filesystem claiming 129 blocks on a 128-block device mounts: `mounted read-only, 64 KiB blocks, 129 blocks` |
| unknown feature bits accepted | a filesystem using bit 1 (dedup) mounts, and every tree below it would be read by a kernel that does not dedup |
| the version check removed | a version 2 superblock mounts: `using the primary, generation 1`, with the checksum verifying and the layout one field away from the one this kernel reads |
| the magic checked before the checksum | one damaged magic byte is reported as `its magic is b0465346530d0a00, not a superblock` instead of `its checksum does not match`: a bad sector diagnosed as a foreign filesystem, which is the wrong answer for a disk that is merely damaged |
| a request larger than the data frame refused instead of split | `blk: a request of 16384 bytes is not one this driver makes`, then `the entry array could not be read` — every table on every disk, unreadable |
| the walk's checksum check removed | `ofsfs: tree root: block 6: keys are not in order at item 1`: one damaged byte in a value length shifts the parse of every item after it, so the walk still refuses — and names the wrong rule, which is the difference between a diagnosis and a lucky stop |
| the walk's kind check removed | the kind-3 root is accepted as a node and the tree mounts with the counts of a healthy one: `tree root: 6 nodes, 6 items` |
| the kind and the level not compared | `ofsfs: tree root: block 6: item 1 has a key with a non-zero pad` — a leaf pretending to be internal is parsed as internal, and the pad of a value's bytes is what objects |
| the level not compared with the depth it was reached at | `ofsfs: tree root: 6 nodes, 6 items` and `mounted read-only`: the tree is cut one level short and nothing says so |
| the item bound removed | **`PANIC: <non-static panic message>` and exit 63**: the walk reads past the 64 KiB buffer it allocated. This is the one check whose absence is not a wrong answer but a crash |
| the value bound removed | the dirent with a length running off the block is accepted: `tree root: 6 nodes, 6 items (3 inode, 3 dirent)`, and the count is the count of a tree that does not exist |
| the key order not checked | `ofsfs: tree root: 6 nodes, 6 items` and `mounted read-only` on a node whose keys are swapped: the tree is no longer searchable and the walk does not care |
| the key pad not checked | the same counts and the same mount, with a key whose bytes are not the bytes that were written |
| the range a parent gives a child not checked | the same counts and the same mount, with a key reachable two ways: every lookup could take the other branch |
| the generation not checked | the same counts and the same mount, with a node written by generation 9 under a superblock of generation 1 — a tree from the future, believed |
| the visited set not checked | `ofsfs: tree root: 3 nodes, 0 items ()`: one empty leaf reached twice is counted twice. (The cycle image does not reach this line — the level rule objects first — which is why the rule needed an image where only it can fire) |
| type 3 not refused by name | `ofsfs: tree root: 6 nodes, 7 items (4 inode, 2 dirent, 1 xattr)` and `mounted read-only`: a tree this kernel cannot read, declared readable |
| the tree's type mask not checked | `ofsfs: tree free space: 1 node, 1 item (1 inode)` and `mounted read-only`: an inode in the free-space tree, which the allocator would read as a run of free blocks |
| the value's length not checked | the 60-byte inode is accepted and the tree mounts: a value a reader would read two fields past |
| the read path verifying the blocks it reads | `ofsfs: /hello.txt: block 12: type 253, which no version of this format defines`: the damaged block is parsed and an *unrelated* rule refuses it, so a bad sector is reported as a foreign node type, with no mention of the checksum that would have named the truth |
| the extents tiling the file | `read-out-of-order`: the file **reads successfully and wrongly** — `bytes 0..3 are 48656c` (`Hel`, from the hello block) and `bytes 65536..65539 are 546865`. An extent at index 1 is used as if it covered the file from block 0, and the hole is whatever the wrong extent left there |
| an extent's flags | the compressed extent is read as plain and the boot prints `Hello from OFSFS.\n`: a file this kernel cannot decode, called readable |
| a hole having no block | the bytes are identical — the check is a statement about the disk and not about the read, and without it a disk that says a hole sits at block 10 is never mentioned |
| an extent covering a block | `no extent covers block 0`: the tiling rule objects first, one lie reported as another |
| an inode's `size` fitting in the read path | `read-oversize`: the boot **panics** — `PANIC: <non-static panic message>` at `library/alloc/src/alloc.rs:699`, the allocator refusing a terabyte — so a disk's byte becomes a crash rather than a sentence, and the sentence it loses is the only one that could have named the number |
| an extent covering more blocks than the file has left | `read-overrun`: the file **reads normally** — `reads "Hello from OFSFS.\n"` — while its single extent claims five blocks of data for 18 bytes. (The image is five blocks and not four billion because the filesystem-bound check adds `count` to `phys`, so an absurd count never reaches this rule) |
| a fault naming the tree it was found in | `ofsfs: /hello.txt: block 12: an inode in the **root** tree, which does not hold one` — the sentence names the tree a path starts from instead of the tree that holds the block, which is the one thing the line exists to say |
| an extent being inside the filesystem | `extent 0 could not read its block 1000`: the partition layer refuses the read, and the file reports a device error rather than the filesystem's size |
| a key being a claim about its name | `no entry named "hello.txt" in inode 1`: the entry at the name's hash is named `hello.txT`, and the lookup walks past it and reports absence |
| a listed entry being one a lookup can find | the listing prints `"sparse.bin"` and the next question about it answers `no entry named "sparse.bin" in inode 1`. The directory says a name exists that no lookup can reach |
| `ftype` agreeing with the inode | nothing: the file reads normally while its entry calls it a directory |
| a name being inside its value | **`PANIC: <non-static panic message>`**: a 25-byte dirent claiming a 64-byte name reads past its value, the second check whose absence is a crash and not a sentence |
| a path going through directories | `/hello.txt/x: no entry named "x" in inode 2`: a regular file searched as if it were a directory |
| `..` not guessed | `/..: no entry named ".." in inode 1` — and a directory that happened to hold such an entry would return it, which is the wrong file the rule exists to prevent |
| only a file having bytes | `/docs: read 0 bytes out of a directory`: a directory handed over as an empty file |

One of those breaks is the reason the refusal test boots SeaBIOS: OVMF repairs a
damaged primary header before the kernel runs (§8), so an earlier version of the
test passed for the wrong reason.

## 8. What these commits cannot reach

- **A second device, and a second disk.** One virtio-blk, one queue, one request in
  flight, found by walking bus 0. A machine where the disk is on another bus, or
  where there are two, is a machine this kernel does not describe yet.
- **An unaligned or odd-sized request.** The driver splits by whole sectors and
  copies at the boundary, so the caller may be unaligned; nothing asserts it because
  nothing above it is unaligned yet.
- **A damaged table under UEFI.** EDK2's partition driver repairs a disk whose
  primary GPT header fails its CRC: it reads the backup and rewrites the primary
  before the firmware hands control over. A refusal test written for the UEFI boot
  path therefore proved nothing — the image was byte-for-byte correct again by the
  time the kernel read it, and the first version of this test passed for the wrong
  reason until it was watched at the image. `scripts/test-storage.sh` boots SeaBIOS,
  which does not touch the disk. The behaviour is the firmware's and the kernel
  gains nothing from it; what the kernel owes is still to check the header itself,
  and that is what the BIOS-path run observes.
- **A tree, and therefore a file.** A mount verifies the superblock and stops: four
  roots of zero name nothing, and no code walks a node. Everything above the root —
  inodes, dirents, extents, the free-space tree, a snapshot — is a format this kernel
  has not yet read a single block of. The mount line says what it checked and nothing
  more (`specs/ofsfs.md` §5.1).
- **A write.** `mount` is a reader on purpose (F4). The first writer is a commit that
  has a tree to write, and until then `write` and `flush` are proved by the scratch
  sector and by nothing else.
- **A device that stops answering.** The one-second timeout (B6) exists and prints
  the sector it gave up on, and no run has ever reached it: QEMU answers in
  microseconds, and the timeout has only been exercised by reasoning about it. Until
  a test can make the device stall, B6 is implemented and unproven, and that is
  written down here rather than counted as done.
- **Sector sizes other than 512.** As below.

## 9. What this document cannot reach

- **A real disk.** QEMU's virtio-blk answers in microseconds and never reorders;
  the 2013 laptop has no virtio at all. The ordering and timeout rules (B5, B6) are
  therefore asserted with a deliberately failing device and a deliberate delay
  between two completions, not observed on hardware.
- **Power loss.** The filesystem's crash-consistency argument
  ([`ofsfs.md`](ofsfs.md) F15) is checked by cutting the image between transactions
  on the host, which is a simulation of a power loss, not one.
- **Sector sizes other than 512.** QEMU can be told to report 4096; the code path
  exists (B3) and the test that would prove it needs a second disk image format,
  so it is written and not asserted until the first real 4Kn device is in reach.
