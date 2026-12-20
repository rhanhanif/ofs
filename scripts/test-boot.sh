#!/usr/bin/env bash
# P0 smoke test: build the UEFI bootloader and boot it in QEMU.
#
# Usage: scripts/test-boot.sh [--keep]
#
# Exits non-zero if the expected boot markers do not appear on the serial port.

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

echo "[1/4] building UEFI application"
(cd "$ROOT/boot/uefi" && cargo build --release --quiet)

echo "[2/4] preparing ESP"
rm -rf "$OUT"
mkdir -p "$ESP/EFI/BOOT"
cp "$ROOT/boot/uefi/target/x86_64-unknown-uefi/release/bootx64.efi" "$ESP/EFI/BOOT/BOOTX64.EFI"
cp "$OVMF_VARS" "$OUT/OVMF_VARS.fd"

echo "[3/4] booting QEMU (UEFI, headless)"
# -display none keeps CI headless; the application reports on COM1 because the
# firmware console cannot be read from a headless run.
timeout 40 qemu-system-x86_64 \
    -machine q35 \
    -m 512 \
    -cpu qemu64 \
    -drive if=pflash,format=raw,readonly=on,file="$OVMF_CODE" \
    -drive if=pflash,format=raw,file="$OUT/OVMF_VARS.fd" \
    -drive format=raw,file=fat:rw:"$ESP" \
    -net none \
    -display none \
    -serial "file:$LOG" \
    -no-reboot \
    >/dev/null 2>&1 || true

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

check "[ofs-boot] UEFI application started"
check "[ofs-boot] boot services table looks valid"
check "[ofs-boot] P0 slice complete, halting"

if [[ $fail -ne 0 ]]; then
    echo
    echo "--- serial log ---"
    cat "$LOG"
    exit 1
fi

echo
echo "PASS: P0 UEFI smoke test"
[[ $KEEP -eq 1 ]] && echo "artifacts kept in $OUT"
exit 0
