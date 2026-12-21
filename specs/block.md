# Storage Below the Filesystem: Sectors, One Queue, and a Partition Table

**Version:** 0.1 · **Status:** draft · **Applies to:** `ofs-kernel`
(`drivers::virtio_blk`, `fs::gpt`, `fs::block`), `scripts/mkdisk.py`

**Implementation state:** none yet. This document is the contract the first P2
commit implements; §7 says which parts of it that commit is allowed to be missing,
and every requirement either gets a marker in the boot log or a sentence in §8
saying why it cannot be observed.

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
    naming the device and the sector. A boot that needs the device MUST treat that
    as a panic; a boot that does not MUST go on without it (the current boot test
    does the former, because a test that silently loses its disk proves nothing).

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

1. **Discovery, GPT, read.** virtio-blk bring-up over modern PCI, one queue, read
   and write and flush; the protective MBR; the primary and backup GPT headers; the
   entry array; one log line per partition; and a `read` of the OFSFS partition's
   first sector whose first four bytes the test image controls.
2. **The filesystem's view.** A partition as a block device; the read path a
   filesystem needs; the error lines.
3. **The first mount.** `ofsfs.md` F13: read the superblock from that partition, two
   copies, checksums, and name the generation. No tree walk yet.

Nothing in this slice writes to a disk: `write` and `flush` exist and are exercised
by writing to a scratch sector and reading it back, and the flush ordering rule
(B5) is asserted by the filesystem's own commit path in a later commit, not here.

## 8. What this document cannot reach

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
