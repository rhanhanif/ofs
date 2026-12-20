#!/usr/bin/env bash
# P0 smoke test: build the bootloader and the kernel, boot them in QEMU (UEFI),
# and assert the handoff on the serial port.
#
# Usage: scripts/test-boot.sh [--keep]
#
# The kernel exits QEMU through the isa-debug-exit device with code 0x10, which
# QEMU reports as exit status 33 in a successful run.

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT="$ROOT/build/p0"
LOG="$OUT/serial.log"
ESP="$OUT/esp"

OVMF_CODE="${OVMF_CODE:-/usr/share/edk2/x64/OVMF_CODE.4m.fd}"
OVMF_VARS="${OVMF_VARS:-/usr/share/edk2/x64/OVMF_VARS.4m.fd}"

KEEP=0
if [[ "${1:-}" == "--keep" ]]; then KEEP=1; fi

command -v qemu-system-x86_64 >/dev/null || { echo "missing qemu-system-x86_64"; exit 1; }
command -v cargo >/dev/null || { echo "missing cargo"; exit 1; }
[[ -f "$OVMF_CODE" ]] || { echo "missing OVMF firmware: $OVMF_CODE"; exit 1; }

echo "[1/5] building bootloader"
(cd "$ROOT/boot/uefi" && cargo build --release --quiet)

echo "[2/5] building kernel"
(cd "$ROOT/kernel" && cargo build --release --quiet)
KERNEL="$ROOT/kernel/target/x86_64-unknown-none/release/ofs-kernel"
[[ -f "$KERNEL" ]] || { echo "kernel binary not produced"; exit 1; }

echo "[3/5] preparing ESP"
rm -rf "$OUT"
mkdir -p "$ESP/EFI/BOOT" "$ESP/EFI/OFS"
cp "$ROOT/boot/uefi/target/x86_64-unknown-uefi/release/bootx64.efi" "$ESP/EFI/BOOT/BOOTX64.EFI"
cp "$KERNEL" "$ESP/EFI/OFS/KERNEL.ELF"
cp "$OVMF_VARS" "$OUT/OVMF_VARS.fd"

echo "[4/5] booting QEMU (UEFI, headless)"
set +e
timeout 60 qemu-system-x86_64 \
    -machine q35 \
    -m 512 \
    -cpu qemu64 \
    -drive if=pflash,format=raw,readonly=on,file="$OVMF_CODE" \
    -drive if=pflash,format=raw,file="$OUT/OVMF_VARS.fd" \
    -drive format=raw,file=fat:rw:"$ESP" \
    -device isa-debug-exit,iobase=0x501,iosize=0x04 \
    -net none \
    -display none \
    -serial "file:$LOG" \
    -no-reboot \
    >/dev/null 2>&1
QEMU_STATUS=$?
set -e

echo "[5/5] checking output"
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

# Bootloader reached and did its job.
check "[ofs-boot] UEFI application started"
check "[ofs-boot] kernel entry"
check "[ofs-boot] boot info"

# Handoff actually happened: this text only exists inside the kernel.
check "[ofs-kernel] entry reached in long mode"
check "[ofs-kernel] boot info checksum ok"
check "[ofs-kernel] memory map entries"
check "[ofs-kernel] P0 boot slice complete"

# The kernel powers the machine off through isa-debug-exit with code 0x10,
# which QEMU turns into exit status (0x10 << 1) | 1 == 33.
if [[ $QEMU_STATUS -ne 33 ]]; then
    echo "  FAIL QEMU exit status $QEMU_STATUS (expected 33 from isa-debug-exit)"
    fail=1
fi

if [[ $fail -ne 0 ]]; then
    echo
    echo "--- serial log ---"
    cat "$LOG"
    exit 1
fi

echo
echo "PASS: P0 boot smoke test (UEFI -> kernel handoff)"
[[ $KEEP -eq 1 ]] && echo "artifacts kept in $OUT"
exit 0
