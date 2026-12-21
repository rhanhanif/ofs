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
            else
                echo "  ok   $name: $message is not in the log"
            fi
        elif grep -qF -- "$message" "$LOG"; then
            echo "  ok   $name: $message"
        else
            echo "  FAIL $name: expected \"$message\""
            fail=1
        fi
    done
    if grep -qF -- "[ofs-kernel] PANIC" "$LOG"; then
        echo "  FAIL $name: the kernel panicked on a disk it should have refused"
        fail=1
    fi
    if ! grep -qF -- "[ofs-kernel] P1 slice complete" "$LOG"; then
        echo "  FAIL $name: the boot did not finish"
        fail=1
    fi
    if [[ "$status" -ne 33 ]]; then
        echo "  FAIL $name: QEMU exit status $status (expected 33)"
        fail=1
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
    "ofsfs: tree root: block 7: item 1 does not fit in the block" \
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
# F10 against itself: an empty tree is not a failure, and the walk says so. The other
# three trees are still walked and still counted, so this case also proves the walk
# did not stop at the first empty root.
boot_case "tree-empty" "tree-empty" \
    "ofsfs: tree free space: empty" \
    "ofsfs: 4 trees, 7 nodes, 7 items, every node's checksum verified" \
    "ofsfs: mounted read-only, 64 KiB blocks, 128 blocks"

echo
if [[ "$fail" -ne 0 ]]; then
    echo "FAIL: storage refusal test"
    report_fail "$LOG"
    exit 1
fi

echo "PASS: storage refusal test ($cases images, each refusal named)"
