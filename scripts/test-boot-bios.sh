#!/usr/bin/env bash
# P0 smoke test for the legacy BIOS path (hard disk image): build the BIOS
# stages, the image and the kernel, boot it under SeaBIOS, and assert the
# handoff plus the kernel's bring-up.
#
# Usage: scripts/test-boot-bios.sh [--keep]
#
# What is being verified, in order:
#   1. stage 1 runs from the MBR, reads stage 2 by LBA and verifies its header;
#   2. stage 2 opens A20, enters unreal mode, gets an E820 map and a VBE mode;
#   3. stage 2 loads the same ELF64 kernel the UEFI loader loads;
#   4. stage 2 translates the map, builds the same boot info block with a
#      CRC-32C, builds identity page tables and enters long mode;
#   5. the kernel runs the identical bring-up it runs under UEFI.
#
# The kernel exits QEMU through the isa-debug-exit device with code 0x10, which
# QEMU reports as exit status 33. A panic exits with 0x1F (status 63), so a
# crash can never be mistaken for a pass.

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
source "$ROOT/scripts/lib/boot-markers.sh"

OUT="$ROOT/build/bios"
LOG="$OUT/serial.log"
IMG="$OUT/ofs-bios.img"
DISK="$OUT/disk.img"

KEEP=0
if [[ "${1:-}" == "--keep" ]]; then KEEP=1; fi

command -v qemu-system-x86_64 >/dev/null || { echo "missing qemu-system-x86_64"; exit 1; }
command -v nasm >/dev/null || { echo "missing nasm"; exit 1; }
command -v cargo >/dev/null || { echo "missing cargo"; exit 1; }

echo "[1/4] building kernel"
(cd "$ROOT/kernel" && cargo build --release --quiet)

echo "[2/4] building BIOS image"
"$ROOT/scripts/build-bios-image.sh"

echo "[3/4] booting QEMU (SeaBIOS, headless)"
rm -f "$LOG"
# The same disk image the UEFI path boots with, so both firmwares hand the kernel
# the same bytes and a difference between the logs is the firmware's and not the
# image's (`scripts/mkdisk.py`).
"$ROOT/scripts/mkdisk.py" --path "$DISK" >/dev/null
set +e
timeout 120 qemu-system-x86_64 \
    -machine q35 \
    -smp 4 \
    -m 512 \
    -cpu qemu64 \
    -drive format=raw,file="$IMG",if=ide \
    -drive format=raw,file="$DISK",if=none,id=disk0 \
    -device virtio-blk-pci,drive=disk0,disable-legacy=on \
    -boot order=c \
    -device isa-debug-exit,iobase=0x501,iosize=0x04 \
    -net none \
    -display none \
    -serial "file:$LOG" \
    -no-reboot \
    >/dev/null 2>&1
QEMU_STATUS=$?
set -e

echo "[4/4] checking output"
if [[ ! -s "$LOG" ]]; then
    echo "FAIL: no serial output captured"
    exit 1
fi

fail=0

# --- stage 1 --------------------------------------------------------------
check_marker "$LOG" "[ofs-bios] stage 1 (mbr) entered" || fail=1
check_marker "$LOG" "[ofs-bios] stage 2 loaded, jumping" || fail=1

# --- stage 2: machine setup ----------------------------------------------
check_marker "$LOG" "[ofs-bios] stage 2 entered" || fail=1
check_marker "$LOG" "[ofs-bios] a20 verified" || fail=1
check_marker "$LOG" "[ofs-bios] a20 + unreal mode ready" || fail=1
check_marker "$LOG" "[ofs-bios] e820 entries" || fail=1

# --- stage 2: firmware services ------------------------------------------
check_marker "$LOG" "[ofs-bios] vbe modes" || fail=1
check_marker "$LOG" "[ofs-bios] vbe 1024x768x32" || fail=1

# --- stage 2: kernel load and handoff ------------------------------------
check_marker "$LOG" "[ofs-bios] kernel loaded" || fail=1
check_marker "$LOG" "[ofs-bios] memory map entries" || fail=1
check_marker "$LOG" "[ofs-bios] boot info built" || fail=1
check_marker "$LOG" " rsdp 0x" || fail=1
check_marker "$LOG" "[ofs-bios] page tables ready" || fail=1
check_marker "$LOG" "[ofs-bios] entering long mode" || fail=1

# --- kernel: identical bring-up to the UEFI path -------------------------
check_kernel "$LOG" "$QEMU_STATUS" || fail=1

if [[ $fail -ne 0 ]]; then
    report_fail "$LOG"
    exit 1
fi

echo
echo "PASS: P0 boot test (legacy BIOS: mbr, stage 2, vbe, elf, long mode, kernel)"
[[ $KEEP -eq 1 ]] && echo "artifacts kept in $OUT"
exit 0
