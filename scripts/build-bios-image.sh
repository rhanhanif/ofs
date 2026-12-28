#!/usr/bin/env bash
# Builds the legacy-BIOS boot image: MBR stage 1, stage 2, and the kernel ELF,
# laid out as described at the top of boot/bios/stage1.asm.
#
#   LBA 0             stage 1 (MBR + partition table)
#   LBA 1             unused
#   LBA 2 .. 33       stage 2 (16 KiB maximum)
#   LBA 34 .. 4095    kernel ELF, contiguous (2 MiB max)
#   LBA 4096 .. end   partition 1 (unused for now; the ESP lives here in the ISO)
#
# The layout is deliberately filesystem-free: the BIOS path needs no FAT driver,
# and the kernel is addressed by LBA. Anything larger than the reserved area is
# a hard error rather than a silent truncation.

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT="$ROOT/build/bios"

KERNEL="${KERNEL:-${CARGO_TARGET_DIR:-$ROOT/kernel/target}/x86_64-unknown-none/release/ofs-kernel}"

STAGE2_LBA=2
STAGE2_SECTORS=32
KERNEL_LBA=34
PART_LBA=4096
IMAGE_SECTORS=16384                    # 8 MiB

command -v nasm >/dev/null || { echo "missing nasm"; exit 1; }

mkdir -p "$OUT"

echo "[bios] assembling stage 1"
nasm -f bin -o "$OUT/stage1.bin" "$ROOT/boot/bios/stage1.asm"
stage1_size=$(stat -c %s "$OUT/stage1.bin")
[[ "$stage1_size" -eq 512 ]] || { echo "stage 1 is $stage1_size bytes, must be exactly 512"; exit 1; }

echo "[bios] assembling stage 2"
nasm -f bin -o "$OUT/stage2.bin" "$ROOT/boot/bios/stage2.asm"
stage2_size=$(stat -c %s "$OUT/stage2.bin")
if [[ "$stage2_size" -gt $((STAGE2_SECTORS * 512)) ]]; then
    echo "stage 2 is $stage2_size bytes, limit is $((STAGE2_SECTORS * 512)) (STAGE2_SECTORS in stage1.asm)"
    exit 1
fi

[[ -f "$KERNEL" ]] || { echo "kernel binary not found: $KERNEL"; exit 1; }

# The kernel's ELF carries debug sections the loader never reads: it copies the program
# segments by LBA and nothing else. They were 1.6 MB of a 2.2 MB binary, which is the
# difference between fitting the 2 MiB reserved here and not -- and the same bytes make
# every BIOS boot copy more than it needs to. The stripped copy is what an image gets; the
# target binary keeps its symbols for whoever is debugging the kernel itself.
KERNEL_IMAGE="$OUT/kernel.image"
if command -v objcopy >/dev/null; then
    objcopy --strip-debug "$KERNEL" "$KERNEL_IMAGE"
else
    cp "$KERNEL" "$KERNEL_IMAGE"
fi
kernel_size=$(stat -c %s "$KERNEL_IMAGE")
room=$(( (PART_LBA - KERNEL_LBA) * 512 ))
if [[ "$kernel_size" -gt "$room" ]]; then
    echo "kernel is $kernel_size bytes, only $room fit before the partition"
    exit 1
fi

echo "[bios] writing image"
IMG="$OUT/ofs-bios.img"
rm -f "$IMG"
truncate -s $((IMAGE_SECTORS * 512)) "$IMG"

dd if="$OUT/stage1.bin" of="$IMG" bs=512 seek=0 conv=notrunc status=none
dd if="$OUT/stage2.bin" of="$IMG" bs=512 seek=$STAGE2_LBA conv=notrunc status=none
dd if="$KERNEL_IMAGE" of="$IMG" bs=512 seek=$KERNEL_LBA conv=notrunc status=none

# Patch the partition size (offset 458) so image editors see a sane table. The
# boot path never reads it; stage 1 addresses LBAs directly.
part_sectors=$(( IMAGE_SECTORS - PART_LBA ))
b0=$(( part_sectors        & 0xFF ))
b1=$(( part_sectors >>  8  & 0xFF ))
b2=$(( part_sectors >> 16  & 0xFF ))
b3=$(( part_sectors >> 24  & 0xFF ))
printf "\\$(printf '%03o' "$b0")\\$(printf '%03o' "$b1")\\$(printf '%03o' "$b2")\\$(printf '%03o' "$b3")" \
    | dd of="$IMG" bs=1 seek=458 conv=notrunc status=none

# Sanity: boot signature and the stage 2 magic stage 1 checks.
sig=$(od -An -tx1 -j510 -N2 "$IMG" | tr -d ' \n')
[[ "$sig" == "55aa" ]] || { echo "missing MBR boot signature (got $sig)"; exit 1; }
magic=$(od -An -tx1 -j$((STAGE2_LBA * 512)) -N4 "$IMG" | tr -d ' \n')
[[ "$magic" == "4f534632" ]] || { echo "stage 2 magic is $magic, expected 4f534632 ('OFS2')"; exit 1; }

echo "[bios] $IMG: kernel $kernel_size bytes at LBA $KERNEL_LBA, stage 2 $stage2_size bytes"
