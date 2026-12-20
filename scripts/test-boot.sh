#!/usr/bin/env bash
# P0/P1 smoke test: build the bootloader and the kernel, boot them in QEMU (UEFI),
# and assert the handoff plus the kernel's own bring-up.
#
# Usage: scripts/test-boot.sh [--keep]
#
# What is being verified, in order:
#   1. the loader finds, loads and enters an ELF64 kernel;
#   2. the kernel validates the boot info block and translates the memory map;
#   3. the kernel installs its own GDT/TSS and IDT;
#   4. the kernel builds its own page tables with a direct map;
#   5. the frame allocator hands out and takes back real frames;
#   6. a page fault and a breakpoint are handled and returned from;
#   7. text physically reaches the framebuffer.
#
# The kernel exits QEMU through the isa-debug-exit device with code 0x10, which
# QEMU reports as exit status 33 in a successful run. A panic exits with 0x1F,
# which shows up as 63, so a crash can never be mistaken for a pass.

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

# --- loader ---------------------------------------------------------------
check "[ofs-boot] UEFI application started"
check "[ofs-boot] kernel entry"
check "[ofs-boot] boot info"
check "[ofs-boot] usable memory"
check "[ofs-boot] handing over to the kernel"

# --- kernel: validation and CPU tables -----------------------------------
check "[ofs-kernel] entry reached in long mode"
check "[ofs-kernel] boot info checksum ok"
check "[ofs-kernel] gdt loaded"
check "[ofs-kernel] idt loaded"

# --- kernel: address space and frames ------------------------------------
check "[ofs-kernel] paging: own tables"
check "[ofs-kernel] direct map probe at"
check "[ofs-kernel] frame allocator self test passed"

# --- kernel: exceptions ---------------------------------------------------
check "exception 14 (page fault)"
check "page fault handler recovered"
check "resuming after breakpoint"
check "[ofs-kernel] exception self test passed"

# --- kernel: the screen --------------------------------------------------
check "[ofs-kernel] console self test passed"

# --- kernel: completed ---------------------------------------------------
check "[ofs-kernel] P1 slice complete"

# --- no panic ------------------------------------------------------------
if grep -qF "[ofs-kernel] PANIC" "$LOG"; then
    echo "  FAIL kernel panicked"
    fail=1
fi

# --- exit status ---------------------------------------------------------
# isa-debug-exit reports (code << 1) | 1: 0x10 -> 33, panic 0x1F -> 63.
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
echo "PASS: P1 boot test (loader handoff, cpu tables, paging, frames, exceptions, console)"
[[ $KEEP -eq 1 ]] && echo "artifacts kept in $OUT"
exit 0
