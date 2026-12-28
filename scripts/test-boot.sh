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
source "$ROOT/scripts/lib/boot-markers.sh"
OUT="$ROOT/build/p0"
LOG="$OUT/serial.log"
ESP="$OUT/esp"
DISK="$OUT/disk.img"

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
KERNEL="${CARGO_TARGET_DIR:-$ROOT/kernel/target}/x86_64-unknown-none/release/ofs-kernel"
[[ -f "$KERNEL" ]] || { echo "kernel binary not produced"; exit 1; }

echo "[3/5] preparing ESP"
rm -rf "$OUT"
mkdir -p "$ESP/EFI/BOOT" "$ESP/EFI/OFS"
cp "${CARGO_TARGET_DIR:-$ROOT/boot/uefi/target}/x86_64-unknown-uefi/release/bootx64.efi" "$ESP/EFI/BOOT/BOOTX64.EFI"
cp "$KERNEL" "$ESP/EFI/OFS/KERNEL.ELF"
cp "$OVMF_VARS" "$OUT/OVMF_VARS.fd"

# QEMU serves this directory to the guest itself, so its reads are the host's reads:
# this repository is on a spinning disk, and a cold read of the kernel inside the
# firmware's timeout produced a boot with no kernel output at all. Reading the files
# once here keeps that out of the run (`specs/resilience.md` §5.4).
cat "$ESP/EFI/BOOT/BOOTX64.EFI" "$ESP/EFI/OFS/KERNEL.ELF" >/dev/null

# The disk the kernel reads its partition table from, written by the host-side
# implementation of the format (`scripts/mkdisk.py`). It is regenerated every run, so
# the scratch write the self test makes never accumulates.
"$ROOT/scripts/mkdisk.py" --path "$DISK" >/dev/null

echo "[4/5] booting QEMU (UEFI, headless)"
QEMU_OVMF_CODE="$OVMF_CODE"
QEMU_OVMF_VARS="$OUT/OVMF_VARS.fd"
QEMU_ESP="$ESP"
QEMU_DISK="$DISK"
QEMU_LOG="$LOG"
case "$(uname -s 2>/dev/null || echo unknown)" in
    MINGW*|MSYS*|CYGWIN*)
        QEMU_OVMF_CODE="$(cygpath -w "$OVMF_CODE")"
        QEMU_OVMF_VARS="$(cygpath -w "$OUT/OVMF_VARS.fd")"
        QEMU_ESP="$(cygpath -w "$ESP")"
        QEMU_DISK="$(cygpath -w "$DISK")"
        QEMU_LOG="$(cygpath -w "$LOG")"
        ;;
esac
set +e
timeout 60 qemu-system-x86_64 \
    -machine q35 \
    -smp 4 \
    -m 512 \
    -cpu qemu64 \
    -drive if=pflash,format=raw,readonly=on,file="$QEMU_OVMF_CODE" \
    -drive if=pflash,format=raw,file="$QEMU_OVMF_VARS" \
    -drive format=raw,file=fat:rw:"$QEMU_ESP" \
    -drive format=raw,file="$QEMU_DISK",if=none,id=disk0 \
    -device virtio-blk-pci,drive=disk0,disable-legacy=on \
    -device isa-debug-exit,iobase=0x501,iosize=0x04 \
    -net none \
    -display none \
    -serial "file:$QEMU_LOG" \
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

# --- loader ---------------------------------------------------------------
check_marker "$LOG" "[ofs-boot] UEFI application started" || fail=1
check_marker "$LOG" "[ofs-boot] kernel entry" || fail=1
check_marker "$LOG" "[ofs-boot] boot info" || fail=1
check_marker "$LOG" "[ofs-boot] usable memory" || fail=1
check_marker "$LOG" "[ofs-boot] handing over to the kernel" || fail=1

# --- kernel: the same markers every boot path must produce ---------------
check_kernel "$LOG" "$QEMU_STATUS" || fail=1

# --- UEFI-specific detail the kernel also reports ------------------------
# The GOP path reports its own line; the BIOS path reports a VBE mode instead.
check_marker "$LOG" "[ofs-kernel] exception self test passed" || fail=1

if [[ $fail -ne 0 ]]; then
    report_fail "$LOG"
    exit 1
fi

echo
echo "PASS: P1 boot test (loader handoff, cpu tables, paging, frames, exceptions, console)"
[[ $KEEP -eq 1 ]] && echo "artifacts kept in $OUT"
exit 0
