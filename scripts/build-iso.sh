#!/usr/bin/env bash
# Builds build/ofs.iso: one image that boots under UEFI and on a legacy BIOS
# from an optical drive.
#
# Two El Torito entries:
#   * BIOS: boot/bootimg.bin, loaded at 0x7C00. It contains stage 1 (one sector),
#     stage 2 (two 2048-byte sectors) and the kernel. The BIOS loads only the
#     first 2048 bytes, which is enough for stage 1; stage 1 asks the ISO 9660
#     boot record where its boot image lives and reads the rest itself.
#   * UEFI: a FAT image holding \EFI\BOOT\BOOTX64.EFI and \EFI\OFS\KERNEL.ELF,
#     which is what the firmware itself understands.
#
# This is an optical image. On a USB stick it boots under UEFI (the firmware
# reads El Torito through ISO 9660) but not under BIOS, which boots removable
# media through the MBR and reads 512-byte sectors; the BIOS USB path is
# scripts/build-bios-image.sh. Providing both from one image needs an isohybrid
# MBR that translates the sector size for the stages, which is not written yet.

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT="$ROOT/build/iso"
ISO="$ROOT/build/ofs.iso"

KERNEL="${KERNEL:-${CARGO_TARGET_DIR:-$ROOT/kernel/target}/x86_64-unknown-none/release/ofs-kernel}"
EFI_APP="${EFI_APP:-${CARGO_TARGET_DIR:-$ROOT/boot/uefi/target}/x86_64-unknown-uefi/release/bootx64.efi}"

for tool in nasm xorriso mformat mcopy; do
    command -v "$tool" >/dev/null || { echo "missing $tool"; exit 1; }
done
[[ -f "$KERNEL" ]] || { echo "kernel binary not found: $KERNEL (run make kernel)"; exit 1; }
[[ -f "$EFI_APP" ]] || { echo "EFI application not found: $EFI_APP (run make uefi)"; exit 1; }

rm -rf "$OUT"
mkdir -p "$OUT/boot"

echo "[iso] assembling the CD stages"
nasm -f bin -o "$OUT/stage1-cd.bin" "$ROOT/boot/bios/stage1-cd.asm"
nasm -f bin -DCDBOOT -o "$OUT/stage2-cd.bin" "$ROOT/boot/bios/stage2.asm"

s1_size=$(stat -c %s "$OUT/stage1-cd.bin")
s2_size=$(stat -c %s "$OUT/stage2-cd.bin")
[[ "$s1_size" -le 2048 ]] || { echo "stage 1 (cd) is $s1_size bytes, limit 2048"; exit 1; }
[[ "$s2_size" -le 4096 ]] || { echo "stage 2 (cd) is $s2_size bytes, limit 4096"; exit 1; }

echo "[iso] building the El Torito boot image"
#  sector 0      stage 1          (BIOS loads these 2048 bytes)
#  sector 1-2    stage 2
#  sector 3..    kernel
BOOTIMG="$OUT/boot.img"
truncate -s 6144 "$BOOTIMG"
dd if="$OUT/stage1-cd.bin" of="$BOOTIMG" bs=2048 seek=0 conv=notrunc status=none
dd if="$OUT/stage2-cd.bin" of="$BOOTIMG" bs=2048 seek=1 conv=notrunc status=none
cat "$KERNEL" >> "$BOOTIMG"

echo "[iso] building the EFI system partition"
ESP="$OUT/efi.img"
truncate -s 8M "$ESP"
mformat -i "$ESP" -T $((8 * 1024 * 1024 / 512)) -v OFSESP ::
mmd -i "$ESP" ::/EFI
mmd -i "$ESP" ::/EFI/BOOT
mmd -i "$ESP" ::/EFI/OFS
mcopy -i "$ESP" "$EFI_APP" ::/EFI/BOOT/BOOTX64.EFI
mcopy -i "$ESP" "$KERNEL" ::/EFI/OFS/KERNEL.ELF

echo "[iso] writing $ISO"
xorriso -as mkisofs \
    -o "$ISO" \
    -V OFS \
    -b boot.img -no-emul-boot -boot-load-size 4 \
    -eltorito-alt-boot -e efi.img -no-emul-boot \
    -quiet \
    "$OUT" 2>/dev/null

size=$(stat -c %s "$ISO")
echo "[iso] $ISO: $((size / 1024)) KiB (boot image $(( ($(stat -c %s "$BOOTIMG")) / 1024 )) KiB)"
