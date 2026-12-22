#!/usr/bin/env bash
# Bad disks: every refusal `specs/block.md` names, one boot each.
#
# The boot test proves the kernel reads a correct table. This proves it *refuses*
# the incorrect ones -- and the difference matters, because a checker that never
# fires is not a checker. Each case boots the same kernel and the same loader with
# one thing wrong in the image, and asserts both halves: the line that names the
# problem, and that the boot went on to finish anyway.
#
# Usage: scripts/test-storage.sh
#
# Why legacy BIOS and not UEFI: EDK2's partition driver *repairs* a disk whose primary
# GPT header fails its CRC, rewriting that header from the backup before this kernel
# runs at all. A refusal test under OVMF proved nothing until the run was watched
# byte by byte -- the image was correct again by the time the kernel read it
# (`specs/block.md` §8). SeaBIOS does not touch the disk, so the disk stays damaged.
#
# Case                          what it proves
#   header-crc                  P2: the header's own CRC is checked, and the backup
#                               header is used when the primary fails
#   entries-crc                 P2: the entry array's CRC is checked, same fallback
#   signature                   P2: a sector that is not a GPT header is not read as
#                               one, and the backup is still found
#   no-primary-header           P2: the fallback without a CRC to blame
#   no-protective-mbr           P1: an ordinary MBR is not a GPT disk, and the header
#                               behind it is not believed
#   entry-past-end              P4: an entry that runs past the device is skipped and
#                               reported, never clamped into a partition
#   tree-*                      P2: every check F10a and F10b ask of a walk, one image
#                               each, with a valid checksum so the check named fires

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
source "$ROOT/scripts/lib/boot-markers.sh"

OUT="$ROOT/build/storage"
LOG="$OUT/serial.log"
IMG="$ROOT/build/bios/ofs-bios.img"
DISK="$OUT/disk.img"

command -v qemu-system-x86_64 >/dev/null || { echo "missing qemu-system-x86_64"; exit 1; }
command -v nasm >/dev/null || { echo "missing nasm"; exit 1; }

echo "[1/3] building kernel"
(cd "$ROOT/kernel" && cargo build --release --quiet)
KERNEL="$ROOT/kernel/target/x86_64-unknown-none/release/ofs-kernel"
[[ -f "$KERNEL" ]] || { echo "kernel binary not produced"; exit 1; }

echo "[2/3] building the BIOS image"
rm -rf "$OUT"
mkdir -p "$OUT"
"$ROOT/scripts/build-bios-image.sh"   # writes build/bios/ofs-bios.img

# The host's own queue, printed before the first boot. These cases are emulated, not
# accelerated, so a machine with other work on it can make the kernel's own timer test
# fail -- which is a fact about the host and not about the disk. It is printed rather than
# asserted, because a suite that refuses to run is a suite nobody runs on a busy laptop;
# what it must not do is let such a failure look like a defect without the number beside
# it.
echo "host load $(cut -d' ' -f1 /proc/loadavg) on $(nproc) cpus, before the first boot"

fail=0
cases=0
# Extra `mkdisk.py` arguments for the next `boot_case`: the generation cases need to
# say which copy is newer, and a case that cannot say that cannot test F2.
MKDISK_ARGS=()

# boot_case NAME DAMAGE MUST_SAY
#
# One boot with one damaged image. Each remaining argument is a literal the serial
# log has to contain, or -- when it starts with `!` -- must not contain; the boot has
# to reach `P1 slice complete` and exit cleanly, because a kernel that refuses a disk
# and then dies is not what the contract asks for.
#
# The negative form exists for one reason: a refusal case that also printed `mounted
# read-only` would pass on its fault line alone, and the whole point of a refusal is
# that the thing was not mounted.
boot_case() {
    local name="$1"
    local damage="$2"
    shift 2
    local messages=("$@")
    # A case that fails keeps its own serial log. The suite boots one image at a time and
    # reuses the same file, so a failure in the middle used to leave the *next* case's log
    # as its only evidence -- and a flake with no evidence is a flake someone guesses about.
    local case_fail=0

    cases=$((cases + 1))
    "$ROOT/scripts/mkdisk.py" --path "$DISK" --damage "$damage" \
        "${MKDISK_ARGS[@]}" >/dev/null
    rm -f "$LOG"
    set +e
    timeout 90 qemu-system-x86_64 \
        -machine q35 \
        -smp 4 \
        -m 512 \
        -cpu qemu64 \
        -drive format=raw,file="$IMG",if=ide \
        -drive format=raw,file="$DISK",if=none,id=disk0 \
        -device virtio-blk-pci,drive=disk0,disable-legacy=on \
        -device isa-debug-exit,iobase=0x501,iosize=0x04 \
        -net none \
        -display none \
        -serial "file:$LOG" \
        -no-reboot \
        >/dev/null 2>&1
    local status=$?
    set -e

    local message
    for message in "${messages[@]}"; do
        if [[ "$message" == "!"* ]]; then
            message="${message:1}"
            if grep -qF -- "$message" "$LOG"; then
                echo "  FAIL $name: \"$message\" is in the log, and it must not be"
                fail=1
                case_fail=1
            else
                echo "  ok   $name: $message is not in the log"
            fi
        elif grep -qF -- "$message" "$LOG"; then
            echo "  ok   $name: $message"
        else
            echo "  FAIL $name: expected \"$message\""
            fail=1
            case_fail=1
        fi
    done
    if grep -qF -- "[ofs-kernel] PANIC" "$LOG"; then
        echo "  FAIL $name: the kernel panicked on a disk it should have refused"
        fail=1
        case_fail=1
    fi
    if ! grep -qF -- "[ofs-kernel] P1 slice complete" "$LOG"; then
        echo "  FAIL $name: the boot did not finish"
        fail=1
        case_fail=1
    fi
    # An empty log is not a refusal and not a wrong sentence: the guest never reached the
    # kernel, which on this host means a cold read inside the firmware's timeout or a
    # machine too busy to run an emulated boot. Said by name, because three missing lines
    # otherwise read like three broken checks.
    if [[ ! -s "$LOG" ]]; then
        echo "  FAIL $name: no serial output at all (host load $(cut -d' ' -f1 /proc/loadavg))"
        fail=1
        case_fail=1
    fi
    if [[ "$status" -ne 33 ]]; then
        echo "  FAIL $name: QEMU exit status $status (expected 33)"
        fail=1
        case_fail=1
    fi
    if [[ "$case_fail" -ne 0 ]]; then
        cp "$LOG" "$OUT/fail-$name.log"
        echo "  kept  build/storage/fail-$name.log"
    fi
}

echo "[3/3] booting one bad disk at a time (SeaBIOS, headless)"

# The header's CRC catches a changed signature byte, and the fallback then finds the
# same partition in the backup copy: a filesystem on a disk with one bad header still
# mounts, which is what P2 asks for.
boot_case "header-crc" "header-crc" \
    "gpt: the primary header is unusable (the header's CRC does not match), reading the backup" \
    "gpt: backup header, crc ok" \
    "gpt: ofsfs on partition 0, 16384 sectors"
# The array's CRC is a separate check from the header's, so a table whose header is
# intact and whose entries are not must still be caught.
boot_case "entries-crc" "entries-crc" \
    "gpt: the primary header is unusable (the entry array's CRC does not match), reading the backup" \
    "gpt: backup header, crc ok"
# A sector that is not a header at all. The CRC would catch a changed byte; this is
# the signature, which is checked first.
boot_case "signature" "signature" \
    "gpt: the primary header is unusable (no EFI PART signature), reading the backup" \
    "gpt: backup header, crc ok"
boot_case "no-primary-header" "no-primary-header" \
    "gpt: the primary header is unusable (no EFI PART signature), reading the backup" \
    "gpt: ofsfs on partition 0, 16384 sectors"
# P1: an ordinary MBR is not a GPT disk, and the header behind it is not read.
boot_case "no-protective-mbr" "no-protective-mbr" \
    "gpt: the MBR's first entry is not protective, so this is not a GPT disk"
# P4: an entry past the end is skipped and reported rather than clamped, so the
# filesystem it named is not mounted from a partition that does not exist.
boot_case "entry-past-end" "entry-past-end" \
    "sectors, skipped" \
    "gpt: no ofsfs partition"
# --- the mount, and the copy that disagrees ------------------------------------
#
# F2: the primary is damaged after its checksum was taken and the secondary is intact.
# A mount must use the secondary and say which copy it left behind -- refusing here
# would turn a recoverable disk into an unrecoverable one, which is the sentence F2
# was written for.
boot_case "superblock-primary-checksum" "superblock-primary-checksum" \
    "ofsfs: primary superblock: its checksum does not match" \
    "ofsfs: secondary superblock verifies, generation 1" \
    "ofsfs: using the secondary, generation 1 (the primary does not verify)" \
    "ofsfs: mounted read-only, 64 KiB blocks, 128 blocks"
# F2, both copies damaged: there is nothing left to believe, and the mount must say
# so instead of mounting a filesystem whose every field is a guess.
boot_case "superblock-both-checksums" "superblock-both-checksums" \
    "ofsfs: primary superblock: its checksum does not match" \
    "ofsfs: secondary superblock: its checksum does not match" \
    "ofsfs: neither copy verifies, so there is nothing to mount" \
    "ofsfs: not mounted"
# F1's order, and the reason it is an order: a magic byte damaged *without* the
# checksum being recomputed is a bad sector, not a foreign filesystem, and the line
# says so because the checksum ran first.
boot_case "superblock-magic-stale" "superblock-magic-stale" \
    "ofsfs: primary superblock: its checksum does not match" \
    "ofsfs: neither copy verifies" \
    "ofsfs: not mounted"
# F1's ordering, per copy: the checksum passes over a block whose magic is wrong.
# Both copies are damaged the same way, so the magic is the only thing standing
# between the mount and a block that is not a superblock.
boot_case "superblock-magic" "superblock-magic" \
    "ofsfs: primary superblock: its magic is b0465346530d0a00, not a superblock" \
    "ofsfs: secondary superblock: its magic is b0465346530d0a00, not a superblock" \
    "ofsfs: neither copy verifies"
# F1: a version other than 1. The checksum verifies, the magic is right, and the
# *version* is what refuses it -- with both numbers in the line, because a reader has
# to be able to tell a newer filesystem from a damaged one.
boot_case "superblock-version" "superblock-version" \
    "ofsfs: primary superblock: version 2, and this kernel reads version 1" \
    "ofsfs: neither copy verifies"
boot_case "superblock-block-size" "superblock-block-size" \
    "ofsfs: primary superblock: blocks of 4096 bytes, and this kernel reads 65536" \
    "ofsfs: neither copy verifies"
# F1's last check: a count that is not the device's. One block more is the narrowest
# lie there is, and it must still be refused.
boot_case "superblock-block-count" "superblock-block-count" \
    "ofsfs: primary superblock: it claims 129 blocks, and the device holds 128" \
    "ofsfs: neither copy verifies"
# F2 from the other side: both copies verify and the secondary is newer. A mount that
# took the first good copy would take generation 1 and silently lose a commit that
# landed -- so this is the case where "read both, always" is the whole behaviour.
MKDISK_ARGS=(--generation 1 --secondary-generation 2)
boot_case "superblock-secondary-newer" "none" \
    "ofsfs: primary superblock verifies, generation 1" \
    "ofsfs: secondary superblock verifies, generation 2" \
    "ofsfs: using the secondary, generation 2 (the primary says 1)" \
    "ofsfs: mounted read-only, 64 KiB blocks, 128 blocks, uuid 0f535953-0001-4000-8000-0f5359530001"
MKDISK_ARGS=()
# F3: a feature bit this kernel does not implement. Every checksum verifies, which is
# the point -- only the feature word says the trees are ones this kernel would misread.
boot_case "superblock-features" "superblock-features" \
    "ofsfs: primary superblock: it uses feature bit 1, which this kernel does not implement" \
    "ofsfs: neither copy verifies"

# --- the trees (`specs/ofsfs.md` §7.1, §7.2) -----------------------------------
#
# A mount now walks four trees before it says "mounted", so every check a walk makes
# needs an image that only that check can refuse. Each case below was built wrong and
# then sealed, so its checksum verifies and the check named in the comment is the only
# one that can fire; `tree-leaf-checksum` is the exception, and it is the case that
# damages a block *after* its checksum was taken, because that is what a bad sector
# looks like.
boot_case "tree-leaf-checksum" "tree-leaf-checksum" \
    "ofsfs: tree root: block 6: its checksum does not match" \
    "ofsfs: the trees did not walk, so there is nothing to mount" \
    "ofsfs: not mounted" \
    "!ofsfs: mounted read-only"
# F10b, a value of the wrong length: 60 bytes of an inode, with every checksum intact.
boot_case "tree-value-length" "tree-value-length" \
    "ofsfs: tree root: block 5: an inode is 60 bytes, and the format says 64" \
    "ofsfs: not mounted"
# F10a, the keys of a node must be strictly increasing: two items swapped.
boot_case "tree-key-order" "tree-key-order" \
    "ofsfs: tree root: block 5: keys are not in order at item 1" \
    "ofsfs: not mounted"
# F10a, the level a node was reached at: a child at the same level as its parent is
# either a wrong pointer or a tree that has been cut.
boot_case "tree-level" "tree-level" \
    "ofsfs: tree root: block 3: level 2, and it was reached at level 1" \
    "ofsfs: not mounted"
# F10a, a node written by a transaction that has not committed.
boot_case "tree-generation" "tree-generation" \
    "ofsfs: tree root: block 5: generation 9, and the superblock that names it is 1" \
    "ofsfs: not mounted"
# F10a, the kind: 3 is not a node at all. The damage is on the root and not on a leaf,
# because a wrong kind at level 0 is caught by the rule that says a leaf sits at level
# 0 — a case refused by the wrong rule would prove the wrong thing.
boot_case "tree-kind" "tree-kind" \
    "ofsfs: tree root: block 2: kind 3, and a node is 1 (internal) or 2 (leaf)" \
    "ofsfs: not mounted"
# F10a, and the kind against the level: a block that calls itself internal and sits at
# level 0. This is a different line from the one above because it is a different fault.
boot_case "tree-kind-level" "tree-kind-level" \
    "ofsfs: tree root: block 6: kind 1 at level 0, and an internal node is at level 1 or more" \
    "ofsfs: not mounted"
# F10a, the cycle rule. This image is a child pointing back at an ancestor, which the
# level rule also objects to; the case below is the one only this rule can refuse.
boot_case "tree-cycle" "tree-cycle" \
    "ofsfs: tree root: block 3: already reached in this tree, so it is not a tree" \
    "ofsfs: not mounted"
# F10a again, and the reason the rule is not redundant: one empty leaf reached by two
# children of the same parent. The levels agree, an empty node is inside any range, and
# every checksum verifies — the block is simply counted twice, which is a tree that is a
# lie about how many blocks it has.
boot_case "tree-shared-block" "tree-shared-block" \
    "ofsfs: tree root: block 6: already reached in this tree, so it is not a tree" \
    "ofsfs: not mounted"
# F10b, a type this format defines and this kernel does not implement.
boot_case "tree-xattr" "tree-xattr" \
    "ofsfs: tree root: block 7: type 3, an attribute, which this kernel does not implement" \
    "ofsfs: not mounted"
# F10b, and a type the tree it is in does not hold: an inode in the free-space tree.
boot_case "tree-wrong-tree" "tree-wrong-tree" \
    "ofsfs: tree free space: block 9: an inode in the free space tree, which does not hold one" \
    "ofsfs: not mounted"
# F10a, a value that claims to run past the end of the block. A dirent is the type whose
# length is a minimum and not a fixed number, so the length rule has nothing to say about
# one this long: the item bound is the only check that can refuse it.
boot_case "tree-item-past-end" "tree-item-past-end" \
    "ofsfs: tree root: block 7: item 3 does not fit in the block" \
    "ofsfs: not mounted"
# F10a, the count: an internal node that claims 2048 items with room for 2047. Without
# the bound the walk reads past its own buffer — the break that removed this check did
# not print a wrong count, it panicked.
boot_case "tree-count-past-end" "tree-count-past-end" \
    "ofsfs: tree root: block 2: item 2047 does not fit in the block" \
    "ofsfs: not mounted"
# F10a, the pad: the only bytes of a key that carry no meaning.
boot_case "tree-key-pad" "tree-key-pad" \
    "ofsfs: tree root: block 6: item 0 has a key with a non-zero pad" \
    "ofsfs: not mounted"
# F10a, the range a parent gives a child: a key below its own routing key.
boot_case "tree-range" "tree-range" \
    "ofsfs: tree root: block 6: a key outside the range its parent gave it" \
    "ofsfs: not mounted"
# F10a, a child pointer past the end of the filesystem: refused before the device is
# asked, because the partition layer would happily read the next filesystem's blocks.
boot_case "tree-past-end" "tree-past-end" \
    "ofsfs: tree root: block 999: beyond the last block, and the filesystem holds 128 blocks" \
    "ofsfs: not mounted"
# F10a, an internal node that routes to nothing.
boot_case "tree-empty-internal" "tree-empty-internal" \
    "ofsfs: tree root: block 4: an internal node with no items" \
    "ofsfs: not mounted"
# F19, the tiling rule: a file whose extents stop covering it. "There is no entry here"
# and "this block is zeroes" are different facts, and only one of them is written down,
# so the read refuses instead of handing back a short file.
boot_case "read-gap" "read-gap" \
    "ofsfs: /hello.txt: no extent covers block 0, and a file may not be sparse by omission" \
    "ofsfs: the read path stopped, so nothing above it is asked" \
    "!ofsfs: /hello.txt reads"
# F19, the index rule: each extent's logical block must be the one the previous extents
# brought the reader to. The extent sits at block 1 with nothing before it, so a reader
# that skipped the rule would start the file at block 1 -- somebody else's bytes.
boot_case "read-out-of-order" "read-out-of-order" \
    "ofsfs: /sparse.bin: no extent covers block 0, and a file may not be sparse by omission" \
    "ofsfs: the read path stopped, so nothing above it is asked" \
    "!ofsfs: /sparse.bin: bytes 0..3 are"
# F7/F19, an extent whose flags say it is compressed: this kernel decompresses nothing,
# so the refusal names the flag rather than handing back compressed bytes as text.
boot_case "read-flag" "read-flag" \
    "ofsfs: /hello.txt: extent 0 has flag 1, which this kernel does not implement" \
    "ofsfs: the read path stopped, so nothing above it is asked" \
    "!ofsfs: /hello.txt reads"
# F7/F19, a hole that names a block: a hole has none, and a reader that followed it
# would print a neighbour's bytes where the file's zeroes are.
boot_case "read-hole-phys" "read-hole-phys" \
    "ofsfs: /sparse.bin: extent 1 is a hole with physical block 10, and a hole has no block to read (F7)" \
    "ofsfs: the read path stopped, so nothing above it is asked" \
    "!ofsfs: /sparse.bin: bytes 0..3 are"
# F19, an extent that covers no blocks: it neither tiles nor is a hole, and a reader
# that accepted it would advance by nothing.
boot_case "read-empty-extent" "read-empty-extent" \
    "ofsfs: /hello.txt: extent 0 covers no blocks, so it is not an extent" \
    "ofsfs: the read path stopped, so nothing above it is asked" \
    "!ofsfs: /hello.txt reads"
# F19, an extent naming a block the filesystem does not have: refused before the device
# is asked, because the partition layer would answer with somebody else's block.
boot_case "read-beyond" "read-beyond" \
    "ofsfs: /hello.txt: extent 0 names block 1000, and the filesystem holds 128 blocks" \
    "ofsfs: the read path stopped, so nothing above it is asked" \
    "!ofsfs: /hello.txt reads"
# F19, an extent claiming more blocks than the file has left: the count is a number the
# disk chooses, so a reader without this bound asks the allocator for 256 TiB before it
# ever looks at the medium.
boot_case "read-overrun" "read-overrun" \
    "ofsfs: /hello.txt: extent 0 covers 5 blocks, and the file has 1" \
    "ofsfs: the read path stopped, so nothing above it is asked" \
    "!ofsfs: /hello.txt reads"
# F23: a size is a claim about the medium. A terabyte on a filesystem of 128 blocks
# cannot be read, and the refusal has to come before the buffer: without it the reader
# sizes a `Vec` from the inode and the allocator panics on a number the disk chose.
boot_case "read-oversize" "read-oversize" \
    "ofsfs: /hello.txt: inode 2 says 1099511627776 bytes, and this read path holds 8388608" \
    "ofsfs: the read path stopped, so nothing above it is asked" \
    "!ofsfs: /hello.txt reads"
# F17's other half, the label: a fault inside a file's extent tree names the tree the
# block belongs to (`data`), not the tree a path starts from. An inode in there is
# refused by name, as the walk refuses one in the free-space tree.
boot_case "read-wrong-type" "read-wrong-type" \
    "ofsfs: /hello.txt: block 12: an inode in the data tree, which does not hold one" \
    "ofsfs: the read path stopped, so nothing above it is asked" \
    "!ofsfs: /hello.txt reads"
# F9, a key is a claim about the name. The entry sits at `hello.txt`'s hash and is named
# `hello.txT`, so a lookup that answered with it would return a file nobody asked for.
boot_case "read-name-hash" "read-name-hash" \
    "ofsfs: /hello.txt: the entry at offset 43578554354706477 is named something whose hash is 43613738726809229, so the key and the name disagree" \
    "ofsfs: the read path stopped, so nothing above it is asked"
# F9 again, and the other half of it: an entry keyed *below* its own name's hash, which
# no lookup could ever find. The listing must refuse it rather than print an entry the
# filesystem can never return.
boot_case "read-scan-hash" "read-scan-hash" \
    "ofsfs: /: the entry at offset 4089045055110282185 is named something whose hash is 4089045055110282186, so the key and the name disagree" \
    "ofsfs: the read path stopped, so nothing above it is asked" \
    "!ofsfs: /docs: inode 4"
# F9, `ftype` against the inode's mode: the entry says directory and the inode says
# regular file, and one of the two is a lie.
boot_case "read-ftype" "read-ftype" \
    "ofsfs: /hello.txt: the entry \"hello.txt\" says file type 2, and inode 2 is a regular file" \
    "ofsfs: the read path stopped, so nothing above it is asked" \
    "!ofsfs: /hello.txt: inode 2, a regular file"
# F9, a name whose length runs past its own value: reading it would read the following
# item's key bytes as part of a name.
boot_case "read-name-length" "read-name-length" \
    "ofsfs: /hello.txt: a dirent of 25 bytes says its name is 64 of them" \
    "ofsfs: the read path stopped, so nothing above it is asked"
# F17, the rule that a read verifies what a walk verifies: a bad sector under the file's
# extent tree, damaged after the block was sealed. The line names the file that needed
# the block, which is what makes it a read path's line and not a walk's.
boot_case "read-node-checksum" "read-node-checksum" \
    "ofsfs: /hello.txt: block 12: its checksum does not match" \
    "ofsfs: the read path stopped, so nothing above it is asked" \
    "!ofsfs: /hello.txt reads"
# F13a, four ways a free run can be wrong: a run of no blocks, a run starting in the
# superblock's own blocks, a run that ends past the last block, and two runs that share
# blocks. Each of these is a tree the walk accepts -- every checksum verifies and every
# key is in order -- so the allocator's own check is the one that has to fire, and
# `the free space does not add up` is what stops the commit that would have trusted it.
boot_case "free-empty-run" "free-empty-run" \
    "ofsfs: free space: the run at 30 is 0 blocks, and a run is at least one block" \
    "ofsfs: the free space does not add up, so nothing is allocated" \
    "!ofsfs: the allocator handed out"
boot_case "free-inside-superblock" "free-inside-superblock" \
    "ofsfs: free space: the run at 1 of 8 blocks starts inside the superblock's own blocks" \
    "ofsfs: the free space does not add up, so nothing is allocated"
boot_case "free-past-end" "free-past-end" \
    "ofsfs: free space: the run at 120 of 16 blocks ends at 136, past block 128" \
    "ofsfs: the free space does not add up, so nothing is allocated"
boot_case "free-overlap" "free-overlap" \
    "ofsfs: free space: the run at 20 of 8 blocks starts before the run at 16 ends at 24" \
    "ofsfs: the free space does not add up, so nothing is allocated"
# F13b: a block that is free now and pinned by the pending set. The two trees disagree
# about one block, and the allocator must refuse the whole free space rather than pick a
# side -- handing it out would hand it out twice.
boot_case "free-pending-overlap" "free-pending-overlap" \
    "ofsfs: free space: the run at 40 of 8 blocks is free and pinned at once, so it would be handed out twice" \
    "ofsfs: the free space does not add up, so nothing is allocated"
# F10 against itself: an empty tree is not a failure, and the walk says so. The other
# three trees are still walked and still counted, so this case also proves the walk
# did not stop at the first empty root.
# F13 from the side that releases: an image whose `oldest_live` is 5 says no snapshot older
# than generation 5 survives, so the blocks the file's commit freed at generation 3 are
# released when the rollback commits at 4 -- and the line says how many came back and how
# many still wait. Without the floor nothing is ever released, which is the bug this case
# exists to catch; with it, the free space grows again instead of only shrinking.
MKDISK_ARGS=(--oldest-live 5)
boot_case "pending-drain" "none" \
    "ofsfs: write: 6 blocks are pending from generation 3, and the oldest live generation is 5" \
    "ofsfs: write: 6 pending blocks came back at generation 4, and 0 still wait for a snapshot"
MKDISK_ARGS=()
boot_case "tree-empty" "tree-empty" \
    "ofsfs: tree free space: empty" \
    "ofsfs: 4 trees, 7 nodes, 10 items, every node's checksum verified" \
    "ofsfs: mounted read-only, 64 KiB blocks, 128 blocks"

echo


# The acceptance line's "install, reboot, still present", which no single boot can show:
# one disk, booted twice, and the second boot must mount what the first committed. The
# free-space count is the evidence that survives: 112 blocks before the snapshot, 110
# after it, and the two blocks the commit used are the two that are missing.
echo
echo "[persistence] one disk, booted twice"
PERSIST="$OUT/persist.img"
"$ROOT/scripts/mkdisk.py" --path "$PERSIST" --damage none >/dev/null
persist_boot() {
    local log="$1"
    rm -f "$log"
    set +e
    timeout 90 qemu-system-x86_64 \
        -machine q35 -smp 4 -m 512 -cpu qemu64 \
        -drive format=raw,file="$IMG",if=ide \
        -drive format=raw,file="$PERSIST",if=none,id=disk0 \
        -device virtio-blk-pci,drive=disk0,disable-legacy=on \
        -device isa-debug-exit,iobase=0x501,iosize=0x04 \
        -net none -display none -serial "file:$log" -no-reboot \
        >/dev/null 2>&1
    set -e
}
persist_boot "$OUT/persist-1.log"
persist_boot "$OUT/persist-2.log"
pchecks=0
persist_check() {
    local name="$1" log="$2" message="$3"
    pchecks=$((pchecks + 1))
    if grep -qF -- "$message" "$log"; then
        echo "  ok   $name: $message"
    else
        echo "  FAIL $name: expected \"$message\""
        fail=1
        cp "$log" "$OUT/fail-$name.log"
    fi
}
persist_check "persist-first-boot" "$OUT/persist-1.log" \
    "ofsfs: write: generation 2 committed, 2 block(s) written"
persist_check "persist-first-boot" "$OUT/persist-1.log" \
    "ofsfs: write: generation 3 committed, 5 block(s) written"
# The rollback survived the reboot: the second boot's listing has four names, and the
# file the first boot wrote and then undid is still not there. "Still present" is a
# listing and not a count, because a count can be right about the wrong name.
# The rollback removed the file the boot wrote; the package install is a different file and
# survives, because nothing rolls it back. Both facts in one listing: four names from the
# image plus the two objects this install added, in the tree's order -- which is the hash's,
# not the alphabet's, so the objects sort where their names sort.
persist_check "persist-second-boot" "$OUT/persist-2.log" \
    "ofsfs: /: inode 1, a directory of 6 names, in key order: \"obj-5ffd566cdd59dee9062696cdb7cd294b\", \"readme.txt\", \"hello.txt\", \"docs\", \"sparse.bin\", \"obj-efb4b67d6da198caee12da63663df078\""
persist_check "persist-second-boot" "$OUT/persist-2.log" \
    "ofsfs: /written.txt: no entry named \"written.txt\" in inode 1"
persist_check "persist-second-boot" "$OUT/persist-2.log" \
    "ofsfs: using the primary, generation 9 (the secondary says 9)"
persist_check "persist-second-boot" "$OUT/persist-2.log" \
    "ofsfs: tree subvolumes: 1 node, 3 items (3 subvolume)"
persist_check "persist-second-boot" "$OUT/persist-2.log" \
    "ofsfs: free space: 90 blocks in 1 run, the first at 38"
persist_check "persist-second-boot" "$OUT/persist-2.log" \
    "ofsfs: write: a subvolume named \"snap1\" is already in the tree, so nothing was written"
# The second boot finds both names already in the trees, so the snapshot is refused and the
# file is written again -- generation 7, then a rollback at 8. A test that asserted "already
# there" and stopped would be asserting the state the rollback was supposed to leave.
persist_check "persist-second-boot" "$OUT/persist-2.log" \
    "ofsfs: write: generation 8 committed, 5 block(s) written"
persist_check "persist-second-boot" "$OUT/persist-2.log" \
    "ofsfs: write: rolled back to \"snap1\", root 2, generation 1"
persist_check "persist-second-boot" "$OUT/persist-2.log" \
    "ofsfs: write: generation 9 committed, 3 block(s) written"

echo
if [[ "$fail" -ne 0 ]]; then
    echo "FAIL: storage refusal test (host load $(cut -d' ' -f1 /proc/loadavg) on $(nproc) cpus)"
    # One log per failing case, printed one after another: the last case's log is not the
    # failure, and dumping it anyway is how a real defect gets read as a flake.
    shopt -s nullglob
    for kept in "$OUT"/fail-*.log; do
        echo
        echo "--- $kept ---"
        report_fail "$kept"
    done
    exit 1
fi

echo "PASS: storage refusal test ($cases damaged images, each refusal named, plus $pchecks persistence checks)"
