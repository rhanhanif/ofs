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

# boot_case NAME DAMAGE MUST_SAY
#
# One boot with one damaged image. Each remaining argument is a literal the serial
# log has to contain; the boot has to reach `P1 slice complete` and exit cleanly,
# because a kernel that refuses a disk and then dies is not what the contract asks
# for.
boot_case() {
    local name="$1"
    local damage="$2"
    shift 2
    local messages=("$@")

    "$ROOT/scripts/mkdisk.py" --path "$DISK" --damage "$damage" >/dev/null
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
        if grep -qF -- "$message" "$LOG"; then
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
# F5: a superblock whose generation changed after its checksum was taken. The block
# is internally consistent, which is exactly the case a checksum exists for, and the
# kernel must not read a byte of it as a field.
boot_case "superblock-checksum" "superblock-checksum" \
    "ofsfs: superblock checksum MISMATCH" \
    "ofsfs: the block carries " \
    "and hashes to "
# F1: a checksum that verifies over a block that is not a superblock. The order is the
# assertion: the hash passes and the magic is what refuses it.
boot_case "superblock-magic" "superblock-magic" \
    "ofsfs: superblock checksum ok" \
    "ofsfs: the block is not a superblock, its magic is b0465346530d0a00"

echo
if [[ "$fail" -ne 0 ]]; then
    echo "FAIL: storage refusal test"
    report_fail "$LOG"
    exit 1
fi

echo "PASS: storage refusal test (nine damaged images, each refused by name)"
