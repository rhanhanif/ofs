#!/usr/bin/env bash
# The stress run: boot the kernel with its loop aimed at a target, and check that
# the loop left nothing behind.
#
# Usage: scripts/test-stress.sh [--keep]
#        OFS_STRESS_SECONDS=60 scripts/test-stress.sh      # the CI target
#
# The target is a build parameter, not a runtime one: `kernel/build.rs` reads
# `OFS_STRESS_SECONDS` and gives the same number to the assembler and to the
# kernel, so the image that runs is the image the log says it ran
# (`specs/resilience.md` R13).
#
# What is asserted is the two lines the run produces and the exit status:
#   [ofs-user pid N] stress: M iterations, no failure
#   [ofs-kernel] stress: frames A -> B, heap C/D -> E/F, slots G/H, zombies I/J
#   [ofs-kernel] stress self test passed
# The frame, heap, slot and zombie counts are the kernel's own, because a program
# cannot see any of them (`specs/resilience.md` R12).

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT="$ROOT/build/stress"
LOG="$OUT/serial.log"
ESP="$OUT/esp"

OVMF_CODE="${OVMF_CODE:-/usr/share/edk2/x64/OVMF_CODE.4m.fd}"
OVMF_VARS="${OVMF_VARS:-/usr/share/edk2/x64/OVMF_VARS.4m.fd}"

SECONDS_TARGET="${OFS_STRESS_SECONDS:-3600}"
case "$SECONDS_TARGET" in
    ''|*[!0-9]*) echo "OFS_STRESS_SECONDS must be a whole number of seconds"; exit 1 ;;
esac
if [[ "$SECONDS_TARGET" -lt 1 || "$SECONDS_TARGET" -gt 86400 ]]; then
    echo "OFS_STRESS_SECONDS must be between 1 and 86400"
    exit 1
fi

# The artifact is always kept: the serial log is the evidence, and a run that deleted
# it would leave the counters unquotable. `--keep` is accepted for symmetry with the
# boot scripts and means nothing here.

command -v qemu-system-x86_64 >/dev/null || { echo "missing qemu-system-x86_64"; exit 1; }
[[ -f "$OVMF_CODE" ]] || { echo "missing OVMF firmware: $OVMF_CODE"; exit 1; }

echo "[1/4] building bootloader"
(cd "$ROOT/boot/uefi" && cargo build --release --quiet)

echo "[2/4] building kernel with OFS_STRESS_SECONDS=$SECONDS_TARGET"
(cd "$ROOT/kernel" && OFS_STRESS_SECONDS="$SECONDS_TARGET" cargo build --release --quiet)
KERNEL="${CARGO_TARGET_DIR:-$ROOT/kernel/target}/x86_64-unknown-none/release/ofs-kernel"
[[ -f "$KERNEL" ]] || { echo "kernel binary not produced"; exit 1; }

echo "[3/4] preparing ESP"
rm -rf "$OUT"
mkdir -p "$ESP/EFI/BOOT" "$ESP/EFI/OFS"
cp "${CARGO_TARGET_DIR:-$ROOT/boot/uefi/target}/x86_64-unknown-uefi/release/bootx64.efi" "$ESP/EFI/BOOT/BOOTX64.EFI"
cp "$KERNEL" "$ESP/EFI/OFS/KERNEL.ELF"
cp "$OVMF_VARS" "$OUT/OVMF_VARS.fd"

# QEMU serves this directory to the guest itself, so its reads are the host's reads:
# a cold read of the kernel inside the firmware's timeout has produced a boot with no
# kernel output at all, and a stress run that boots nothing wastes twenty minutes
# before it says so. Reading the files once here keeps that out of the run
# (`specs/resilience.md` §5.4).
cat "$ESP/EFI/BOOT/BOOTX64.EFI" "$ESP/EFI/OFS/KERNEL.ELF" >/dev/null

# KVM when this user may use it, because an hour of emulated boot is an hour of the
# same loop either way and the assertion is about the counters, not the clock.
ACCEL_ARGS=()
MODE="tcg"
if [[ -w /dev/kvm ]]; then
    ACCEL_ARGS=(-machine "q35,accel=kvm")
    MODE="kvm"
fi

# The loop runs for the target and the rest of the boot is seconds, so the harness
# gives the guest a few minutes of slack on top of its own target.
HARNESS_TIMEOUT=$((SECONDS_TARGET + 300))

echo "[4/4] booting QEMU ($MODE, target ${SECONDS_TARGET}s, timeout ${HARNESS_TIMEOUT}s)"
set +e
timeout "$HARNESS_TIMEOUT" qemu-system-x86_64 \
    "${ACCEL_ARGS[@]}" \
    -smp 4 \
    -m 512 \
    -drive if=pflash,format=raw,readonly=on,file="$OVMF_CODE" \
    -drive if=pflash,format=raw,file="$OUT/OVMF_VARS.fd" \
    -drive format=raw,file=fat:rw:"$ESP" \
    -device isa-debug-exit,iobase=0x501,iosize=0x04 \
    -net none \
    -display none \
    -serial "file:$LOG" \
    -no-reboot \
    >/dev/null 2>&1 &
GUEST=$!
wait "$GUEST"
QEMU_STATUS=$?
set -e

# A guest that outlives the loop is not a passing guest. It keeps three cores busy, and
# the next suite then measures this machine's queue instead of the kernel: a budget run
# taken after one such leak reported 2 426 393 us for a boot that takes 1 825 357 on an
# idle host. So the pid this script started is checked and killed, and the line says so
# rather than leaving a stray emulator for the next run to trip over.
if kill -0 "$GUEST" 2>/dev/null; then
    kill -TERM "$GUEST" 2>/dev/null || true
    wait "$GUEST" 2>/dev/null || true
    echo "  note  the guest outlived the harness (pid $GUEST) and was killed"
fi

fail=0

if [[ ! -s "$LOG" ]]; then
    echo "  FAIL no serial output captured"
    exit 1
fi

# No disk is attached to this run, on purpose: `specs/block.md` B6 wants a machine
# with no block device to boot, and every other boot test carries a disk and
# therefore proves the present branch. This line is the other half.
if grep -qF -- "[ofs-kernel] storage: no virtio-blk device" "$LOG"; then
    echo "  ok   storage: a machine with no block device booted anyway"
else
    echo "  FAIL the diskless boot did not take the absent-device path"
    fail=1
fi

# R13: the image the log describes is the image that was asked for.
target=$(grep -oE '^\[ofs-kernel\] stress: target [0-9]+ s$' "$LOG" | head -1 || true)
if [[ "$target" =~ stress:\ target\ ([0-9]+)\ s ]]; then
    if [[ "${BASH_REMATCH[1]}" -eq "$SECONDS_TARGET" ]]; then
        echo "  ok   stress: target ${BASH_REMATCH[1]} s"
    else
        echo "  FAIL stress target ${BASH_REMATCH[1]} s, asked for $SECONDS_TARGET s"
        fail=1
    fi
else
    echo "  FAIL no valid stress target marker"
    fail=1
fi

# R11: the program counted its own iterations and says none of them failed.
if grep -qxE '^\[ofs-user pid [0-9]+\] stress: [0-9]+ iterations, no failure$' "$LOG"; then
    iterations=$(grep -oE '^\[ofs-user pid [0-9]+\] stress: [0-9]+ iterations' "$LOG" | head -1 | grep -oE '[0-9]+ iterations' | grep -oE '[0-9]+')
    if [[ "$iterations" -ge 1 ]]; then
        echo "  ok   stress: $iterations iterations, no failure"
    else
        echo "  FAIL the stress loop ran zero iterations"
        fail=1
    fi
else
    echo "  FAIL no clean iteration line"
    fail=1
fi

# R12: the four counters, each pair equal.
counters=$(grep -oE '^\[ofs-kernel\] stress: frames [0-9]+ -> [0-9]+, heap [0-9]+/[0-9]+ -> [0-9]+/[0-9]+, slots [0-9]+/[0-9]+, zombies [0-9]+/[0-9]+$' "$LOG" | head -1 || true)
if [[ -n "$counters" ]]; then
    numbers=$(echo "$counters" | grep -oE '[0-9]+')
    read -r frames_before frames_after heap_before_heap heap_before_free heap_after_heap heap_after_free \
        slots_before slots_after zombies_before zombies_after <<< "$(echo "$numbers" | tr '\n' ' ')"
    if [[ "$frames_before" -eq "$frames_after" &&
          "$heap_before_heap" -eq "$heap_after_heap" &&
          "$heap_before_free" -eq "$heap_after_free" &&
          "$slots_after" -eq 0 && "$zombies_after" -eq 0 ]]; then
        echo "  ok   stress: $frames_before frames free, heap $heap_after_heap/$heap_after_free, $slots_after slots, $zombies_after zombies"
    else
        echo "  FAIL stress counters differ: $counters"
        fail=1
    fi
else
    echo "  FAIL no valid stress counter marker"
    fail=1
fi

grep -qxF -- "[ofs-kernel] stress self test passed" "$LOG" \
    || { echo "  FAIL stress self test did not pass"; fail=1; }

if grep -qF -- "[ofs-kernel] PANIC" "$LOG"; then
    echo "  FAIL kernel panicked"
    fail=1
fi

if [[ "$QEMU_STATUS" -ne 33 ]]; then
    echo "  FAIL QEMU exit status $QEMU_STATUS (expected 33 from isa-debug-exit 0x10)"
    fail=1
fi

if [[ "$fail" -ne 0 ]]; then
    echo
    echo "--- serial log (last 40 lines) ---"
    tail -40 "$LOG"
    echo
    echo "FAIL: stress test"
    exit 1
fi

echo
echo "PASS: stress test ($MODE, ${SECONDS_TARGET}s target)"
echo "artifact kept in $OUT"
echo "serial log: $(wc -l < "$LOG") lines"
