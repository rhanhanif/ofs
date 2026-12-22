#!/usr/bin/env bash
# Smoke test for build/ofs.iso: one image, two firmware paths, both from an
# optical drive.
#
# Usage: scripts/test-iso.sh [--keep]
#
#   BIOS: SeaBIOS reads the El Torito BIOS entry, runs boot/bios/stage1-cd.asm
#         from 0x7C00, which finds the ISO 9660 boot record, locates its own
#         boot image and loads stage 2 from the sectors after it.
#   UEFI: the firmware reads the El Torito EFI entry, mounts the FAT image it
#         contains, and runs \EFI\BOOT\BOOTX64.EFI, which is the same loader the
#         disk path uses.
#
# Both must reach the kernel through the same boot info block and produce the
# same kernel log. The exit-status convention is the same as the other tests:
# 0x10 for a clean shutdown (QEMU status 33), 0x1F for a panic (status 63).

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
source "$ROOT/scripts/lib/boot-markers.sh"

OUT="$ROOT/build/iso"
ISO="$ROOT/build/ofs.iso"
LOG_BIOS="$OUT/serial-bios.log"
LOG_UEFI="$OUT/serial-uefi.log"
DISK="$OUT/disk.img"

OVMF_CODE="${OVMF_CODE:-/usr/share/edk2/x64/OVMF_CODE.4m.fd}"
OVMF_VARS="${OVMF_VARS:-/usr/share/edk2/x64/OVMF_VARS.4m.fd}"

KEEP=0
if [[ "${1:-}" == "--keep" ]]; then KEEP=1; fi

command -v qemu-system-x86_64 >/dev/null || { echo "missing qemu-system-x86_64"; exit 1; }
command -v xorriso >/dev/null || { echo "missing xorriso"; exit 1; }

echo "[1/4] building kernel and UEFI loader" >&2
(cd "$ROOT/boot/uefi" && cargo build --release --quiet)
(cd "$ROOT/kernel" && cargo build --release --quiet)

echo "[2/4] building the ISO" >&2
"$ROOT/scripts/build-iso.sh"

# The disk both firmware paths are given. An optical medium is read-only, so a
# machine that boots from it still needs somewhere for the block layer to write, and
# the self test exercises exactly that (`specs/block.md` §7).
mkdir -p "$OUT"

# One fresh disk per boot, not one per run. The kernel now commits on the disk it is
# given (a snapshot: `specs/ofsfs.md` F11), so a second boot of the same image sees a
# filesystem the first one left at generation 2 -- and the two firmware paths would be
# compared on different disks while claiming to be compared on one kernel.
fresh_disk() {
    "$ROOT/scripts/mkdisk.py" --path "$DISK" >/dev/null
}
fresh_disk

fail=0

boot_bios() {
    fresh_disk
    echo "[3/4] booting the ISO (SeaBIOS, headless)" >&2
    rm -f "$LOG_BIOS"
    set +e
    timeout 120 qemu-system-x86_64 \
        -machine q35 \
        -smp 4 \
        -m 512 \
        -cpu qemu64 \
        -cdrom "$ISO" \
        -drive format=raw,file="$DISK",if=none,id=disk0 \
        -device virtio-blk-pci,drive=disk0,disable-legacy=on \
        -boot order=d \
        -device isa-debug-exit,iobase=0x501,iosize=0x04 \
        -net none \
        -display none \
        -serial "file:$LOG_BIOS" \
        -no-reboot \
        >/dev/null 2>&1
    # Only the exit status may reach stdout: the caller captures it.
    printf '%s\n' "$?"
}

boot_uefi() {
    fresh_disk
    echo "[4/4] booting the ISO (UEFI, headless)" >&2
    [[ -f "$OVMF_CODE" ]] || { echo "missing OVMF firmware: $OVMF_CODE"; exit 1; }
    [[ -f "$OVMF_VARS" ]] || { echo "missing OVMF variables: $OVMF_VARS"; exit 1; }
    cp "$OVMF_VARS" "$OUT/OVMF_VARS.fd"
    rm -f "$LOG_UEFI"
    set +e
    timeout 120 qemu-system-x86_64 \
        -machine q35 \
        -smp 4 \
        -m 512 \
        -cpu qemu64 \
        -drive if=pflash,format=raw,readonly=on,file="$OVMF_CODE" \
        -drive if=pflash,format=raw,file="$OUT/OVMF_VARS.fd" \
        -drive format=raw,file="$DISK",if=none,id=disk0 \
        -device virtio-blk-pci,drive=disk0,disable-legacy=on \
        -cdrom "$ISO" \
        -boot order=d \
        -device isa-debug-exit,iobase=0x501,iosize=0x04 \
        -net none \
        -display none \
        -serial "file:$LOG_UEFI" \
        -no-reboot \
        >/dev/null 2>&1
    # Only the exit status may reach stdout: the caller captures it.
    printf '%s\n' "$?"
}

STATUS_BIOS="$(boot_bios)"
STATUS_UEFI="$(boot_uefi)"

echo
echo "--- legacy BIOS entry ---"
if [[ ! -s "$LOG_BIOS" ]]; then
    echo "  FAIL no serial output captured"
    fail=1
else
    # The CD stage is its own program, with its own markers.
    check_marker "$LOG_BIOS" "[ofs-cd] stage 1 (el torito)" || fail=1
    check_marker "$LOG_BIOS" "[ofs-cd] stage 2 loaded" || fail=1
    # Then the same stage 2 as the disk path.
    check_marker "$LOG_BIOS" "[ofs-bios] a20 + unreal mode ready" || fail=1
    check_marker "$LOG_BIOS" "[ofs-bios] vbe 1024x768x32" || fail=1
    check_marker "$LOG_BIOS" "[ofs-bios] kernel loaded" || fail=1
    check_marker "$LOG_BIOS" "[ofs-bios] entering long mode" || fail=1
    check_kernel "$LOG_BIOS" "$STATUS_BIOS" || fail=1
fi

echo
echo "--- UEFI entry ---"
if [[ ! -s "$LOG_UEFI" ]]; then
    echo "  FAIL no serial output captured"
    fail=1
else
    check_marker "$LOG_UEFI" "[ofs-boot] UEFI application started" || fail=1
    check_marker "$LOG_UEFI" "[ofs-boot] kernel image" || fail=1
    check_marker "$LOG_UEFI" "[ofs-boot] handing over to the kernel" || fail=1
    check_kernel "$LOG_UEFI" "$STATUS_UEFI" || fail=1
fi

if [[ $fail -ne 0 ]]; then
    [[ -s "$LOG_BIOS" ]] && { echo; echo "--- BIOS serial log ---"; cat "$LOG_BIOS"; }
    [[ -s "$LOG_UEFI" ]] && { echo; echo "--- UEFI serial log ---"; cat "$LOG_UEFI"; }
    exit 1
fi

echo
echo "PASS: ISO boot test (one image, El Torito BIOS and EFI entries, same kernel)"
[[ $KEEP -eq 1 ]] && echo "artifacts kept in $OUT"
exit 0
