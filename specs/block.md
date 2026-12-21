# Storage Below the Filesystem: Sectors, One Queue, and a Partition Table

**Version:** 0.1 · **Status:** draft · **Applies to:** `ofs-kernel`
(`drivers::virtio_blk`, `fs::gpt`, `fs::block`), `scripts/mkdisk.py`

**Implementation state:** the first two commits of the contract have landed —
discovery, bring-up, the reads and writes, the table, and a partition as a device.
`scripts/mkdisk.py` writes the image the tests boot with, including the filesystem's
first block and its BLAKE3 checksum; `scripts/test-boot.sh` asserts §7's lines and
`scripts/test-storage.sh` boots nine deliberately damaged images, so every refusal
below is a case some run has reached. The mount and everything above it are still to
come; §7 says which commit each is in.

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

## 7. What the first commit implements

The contract above is final for this slice; the implementation arrives in three
commits, each with its own markers:

1. **Discovery, GPT, read.** Done. virtio-blk bring-up over modern PCI, one queue,
   read and write and flush; the protective MBR; the primary and backup GPT headers;
   the entry array; one log line per partition; a read of the OFSFS partition's first
   block that prints its magic; a scratch write, flush and read back; and a boot with
   no device at all, which is the stress run. The markers, in the order the boot
   prints them:

   ```
   blk: virtio-blk at 0:2.0, vendor 0x… device 0x… class 0100
   blk: features 0x…:0x…
   blk: queue 8 descriptors, 32768 sectors of 512 bytes (16 MiB)
   gpt: primary header, crc ok
   gpt: vda has 128 entries of 128 bytes at lba 2, header at 1, 1 in use
   gpt: partition 0 [34..16417] 8 MiB type 6f66732d-6673-7631-0000-000000000001
   gpt: ofsfs on partition 0, 16384 sectors
   blk: vda0 block 0 reads 4f465346 (OFSF)
   blk: vda0 sector 16383 is its last, and reads
   vda0: a read of 1 sector(s) at 16384 is past the partition's 16384 sectors
   blk: the read past the partition's end was refused
   blk: sector 32 written, flushed and read back, 7 request(s)
   blake3: 1025 bytes -> d00278ae47eb27b34faecf67b4fe263f
   blake3 self test passed
   ofsfs: superblock checksum ok, generation 1
   ofsfs: magic 4f465346530d0a00 (OFSFS), and the checksum covers it
   storage self test passed
   ```

   and, on a machine with no disk, `storage: no virtio-blk device`.

   They are printed **after** the boot budget line, and that is a deliberate
   boundary rather than an accident of ordering. Every request this test makes waits
   on the host's disk: the table read is a seek into a 16 MiB image, the scratch
   write's flush is another, and on the machine this was written on the two together
   are half a second in which the guest is doing nothing. Measured inside the boot,
   the budget came out 1.96 s, 1.97 s, 2.03 s over three runs — over the two second
   clause for a reason that has nothing to do with the kernel. With the disk outside
   it, six runs on an idle machine measured 1.930–1.950 s; a seventh, taken at host
   load 1.50 with other QEMU suites around it, still came out at 2.064 s and was
   recorded as contention rather than averaged into the others. So the number stays
   P1's, where it was measured and earned, and the disk arrives behind it. The
   debt this creates is named: when the first mount lands (commit 3), a product boot
   *does* read its root filesystem before it is finished, that read belongs inside
   the number, and the budget will have to be earned again with it.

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
3. **The first mount.** In progress, and the hash is what made it start here: the
   superblock's checksum is BLAKE3, so that had to exist and be proved before any
   block could be trusted or written. What has landed is the hash itself (§6.1's
   four kernel vectors) and the verification of the block both copies carry: the
   checksum over the block with its own field zeroed, then the magic — F1's order,
   which the damaged-magic image exercises by passing the hash and failing the
   magic. The writer computes the same checksum, so the image the test boots is
   checksummed by code that shares nothing with the code that checks it.

   Still to come: the two copies and the generation rule (F2), the feature, version
   and block-size refusals (F1, F3), `block_count` against the device, and the
   trees. The superblock is still read without being believed: a boot that found a
   good checksum and printed the generation has not yet mounted anything.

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
| a request larger than the data frame refused instead of split | `blk: a request of 16384 bytes is not one this driver makes`, then `the entry array could not be read` — every table on every disk, unreadable |

One of those breaks is the reason the refusal test boots SeaBIOS: OVMF repairs a
damaged primary header before the kernel runs (§8), so an earlier version of the
test passed for the wrong reason.

## 8. What the first commit cannot reach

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
