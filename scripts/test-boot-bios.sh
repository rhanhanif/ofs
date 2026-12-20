#!/usr/bin/env bash
# P0 smoke test for the legacy BIOS path: build the BIOS image and boot it in
# QEMU with SeaBIOS, then assert the same handoff the UEFI test asserts.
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
OUT="$ROOT/build/bios"
LOG="$OUT/serial.log"
IMG="$OUT/ofs-bios.img"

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
set +e
timeout 120 qemu-system-x86_64 \
    -machine q35 \
    -m 512 \
    -cpu qemu64 \
    -drive format=raw,file="$IMG",if=ide \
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
check() {
    if grep -qF "$1" "$LOG"; then
        echo "  ok   $1"
    else
        echo "  FAIL $1"
        fail=1
    fi
}

# --- stage 1 --------------------------------------------------------------
check "[ofs-bios] stage 1 (mbr) entered"
check "[ofs-bios] stage 2 loaded, jumping"

# --- stage 2: machine setup ----------------------------------------------
check "[ofs-bios] stage 2 entered"
check "[ofs-bios] a20 verified"
check "[ofs-bios] a20 + unreal mode ready"
check "[ofs-bios] e820 entries"

# --- stage 2: firmware services ------------------------------------------
check "[ofs-bios] vbe modes"
check "[ofs-bios] vbe 1024x768x32"

# --- stage 2: kernel load and handoff ------------------------------------
check "[ofs-bios] kernel loaded"
check "[ofs-bios] memory map entries"
check "[ofs-bios] boot info built"
check "rsdp 0x"
check "[ofs-bios] page tables ready"
check "[ofs-bios] entering long mode"

# --- kernel: identical bring-up to the UEFI path -------------------------
check "[ofs-kernel] entry reached in long mode"
check "[ofs-kernel] boot info checksum ok"
check "[ofs-kernel] gdt loaded"
check "[ofs-kernel] idt loaded"
check "[ofs-kernel] paging: own tables"
check "[ofs-kernel] direct map probe at"
check "[ofs-kernel] frame allocator self test passed"
check "page fault handler recovered"
check "resuming after breakpoint"
check "[ofs-kernel] console self test passed"
check "[ofs-kernel] P1 slice complete"

if grep -qF "[ofs-kernel] PANIC" "$LOG"; then
    echo "  FAIL kernel panicked"
    fail=1
fi

# --- exit status ---------------------------------------------------------
if [[ $QEMU_STATUS -ne 33 ]]; then
    echo "  FAIL QEMU exit status $QEMU_STATUS (expected 33 from isa-debug-exit 0x10)"
    fail=1
fi

if [[ $fail -ne 0 ]]; then
    echo
    echo "--- serial log ---"
    cat "$LOG"
    exit 1
fi

echo
echo "PASS: P0 boot test (legacy BIOS: mbr, stage 2, vbe, elf, long mode, kernel)"
[[ $KEEP -eq 1 ]] && echo "artifacts kept in $OUT"
exit 0
