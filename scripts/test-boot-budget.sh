#!/usr/bin/env bash
# Boot-budget test: boot the kernel and assert that the whole boot -- the same
# self tests the other scripts run -- fits in two seconds.
#
# Usage: scripts/test-boot-budget.sh [--keep]
#
# The number is the kernel's own: from the first instruction of `_start` to the
# marker printed immediately before `P1 slice complete`, measured with the TSC
# against the PIT's 10 ms window (`specs/resilience.md` R5, R7).
#
# Why the accelerator matters. Under KVM the guest's clock is the hardware's, so
# "two seconds" is a statement about the kernel. Under TCG the guest's clock is the
# host's and four emulated vCPUs are an order of magnitude slower than the 2013
# laptop this kernel aims at, so a two-second assertion there would be an assertion
# about QEMU's interpreter. This script therefore asserts the budget only when it
# ran accelerated, and says which mode it used either way: a TCG run can never be
# quoted as a pass.
#
# The same is true of an oversubscribed host, and for the same reason: under KVM the
# guest's clock is the host's, so a vCPU the host does not schedule is time the guest
# counts and never spends. The script prints the host load and, when it is above the
# CPU count, reports the number without asserting it.

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT="$ROOT/build/budget"
LOG="$OUT/serial.log"
ESP="$OUT/esp"
DISK="$OUT/disk.img"

OVMF_CODE="${OVMF_CODE:-/usr/share/edk2/x64/OVMF_CODE.4m.fd}"
OVMF_VARS="${OVMF_VARS:-/usr/share/edk2/x64/OVMF_VARS.4m.fd}"

BUDGET_US=2000000

# The artifact is always kept: the serial log is the evidence, and a run that deleted
# it would leave the number unquotable. `--keep` is accepted for symmetry with the
# boot scripts and means nothing here.

command -v qemu-system-x86_64 >/dev/null || { echo "missing qemu-system-x86_64"; exit 1; }
[[ -f "$OVMF_CODE" ]] || { echo "missing OVMF firmware: $OVMF_CODE"; exit 1; }

echo "[1/4] building bootloader"
(cd "$ROOT/boot/uefi" && cargo build --release --quiet)

echo "[2/4] building kernel"
(cd "$ROOT/kernel" && cargo build --release --quiet)
KERNEL="${CARGO_TARGET_DIR:-$ROOT/kernel/target}/x86_64-unknown-none/release/ofs-kernel"
[[ -f "$KERNEL" ]] || { echo "kernel binary not produced"; exit 1; }

echo "[3/4] preparing ESP"
rm -rf "$OUT"
mkdir -p "$ESP/EFI/BOOT" "$ESP/EFI/OFS"
cp "${CARGO_TARGET_DIR:-$ROOT/boot/uefi/target}/x86_64-unknown-uefi/release/bootx64.efi" "$ESP/EFI/BOOT/BOOTX64.EFI"
cp "$KERNEL" "$ESP/EFI/OFS/KERNEL.ELF"
cp "$OVMF_VARS" "$OUT/OVMF_VARS.fd"

# The ESP is this repository's own directory, served to the guest by QEMU's vvfat
# driver, which reads it on the host's clock like any other file. This repository
# lives on a spinning disk, so a cold read of a 1.2 MB kernel is a stall the guest
# would measure as boot time and the firmware would meet as a timeout: one run in
# ten produced no kernel output at all, and a run that did boot was a quarter of a
# second slower than the same run with the pages already in cache. Reading the two
# files here takes the storage device out of a number that is supposed to be about
# the kernel.
cat "$ESP/EFI/BOOT/BOOTX64.EFI" "$ESP/EFI/OFS/KERNEL.ELF" "$OUT/OVMF_VARS.fd" >/dev/null

# A disk is attached because the budget is what a product boot costs, and a product
# boot finds its disk. A measurement taken without the driver would be a number for
# a machine nobody will use (`specs/block.md` §7).
"$ROOT/scripts/mkdisk.py" --path "$DISK" >/dev/null

# KVM is used when this user can open it. Writing to /dev/kvm is the permission that
# matters, so the test is `-w`, not `-r`.
ACCEL_ARGS=()
MODE="tcg"
if [[ -w /dev/kvm ]]; then
    ACCEL_ARGS=(-machine "q35,accel=kvm" -cpu host)
    MODE="kvm"
else
    ACCEL_ARGS=(-machine q35 -cpu qemu64)
fi

# The guest's clock under KVM is the host's, so a vCPU the host does not schedule is
# time the guest counts and does not spend. A boot measured at load 4 on two cores is
# a measurement of the host's queue, not of the kernel, and quoting it as a pass would
# be a lie -- the same reason TCG is reported and not asserted. The number is still
# printed: it is the upper bound this run managed.
CPUS=$(nproc)
LOAD1=$(cut -d' ' -f1 /proc/loadavg)
OVERLOADED=0
# `load` is a gawk builtin name, so the variable is `queue` and not `load`: with the
# old name gawk printed a warning into every run's output and a reader had to know
# that the line was noise. The comparison is the same one.
awk -v queue="$LOAD1" -v cpus="$CPUS" 'BEGIN { exit !(queue > cpus) }' && OVERLOADED=1

echo "[4/4] booting QEMU ($MODE, headless)"
set +e
timeout 120 qemu-system-x86_64 \
    "${ACCEL_ARGS[@]}" \
    -smp 4 \
    -m 512 \
    -drive if=pflash,format=raw,readonly=on,file="$OVMF_CODE" \
    -drive if=pflash,format=raw,file="$OUT/OVMF_VARS.fd" \
    -drive format=raw,file=fat:rw:"$ESP" \
    -drive format=raw,file="$DISK",if=none,id=disk0 \
    -device virtio-blk-pci,drive=disk0,disable-legacy=on \
    -device isa-debug-exit,iobase=0x501,iosize=0x04 \
    -net none \
    -display none \
    -serial "file:$LOG" \
    -no-reboot \
    >/dev/null 2>&1
QEMU_STATUS=$?
set -e

fail=0

if [[ ! -s "$LOG" ]]; then
    echo "  FAIL no serial output captured"
    exit 1
fi

if ! grep -qF -- "[ofs-kernel] storage self test passed" "$LOG"; then
    echo "  FAIL the boot did not pass the storage self test"
    exit 1
fi

if ! grep -qF -- "[ofs-kernel] P1 slice complete" "$LOG"; then
    echo "  FAIL the boot did not reach P1 slice complete"
    fail=1
fi

if grep -qF -- "[ofs-kernel] PANIC" "$LOG"; then
    echo "  FAIL kernel panicked"
    fail=1
fi

if [[ "$QEMU_STATUS" -ne 33 ]]; then
    echo "  FAIL QEMU exit status $QEMU_STATUS (expected 33 from isa-debug-exit 0x10)"
    fail=1
fi

complete=$(grep -oE '^\[ofs-kernel\] boot: [0-9]+ us to P1 slice complete$' "$LOG" | head -1 || true)
kernel_up=$(grep -oE '^\[ofs-kernel\] boot: kernel up in [0-9]+ us$' "$LOG" | head -1 || true)

if [[ "$complete" =~ boot:\ ([0-9]+)\ us\ to\ P1 ]]; then
    complete_us=${BASH_REMATCH[1]}
    if [[ "$kernel_up" =~ kernel\ up\ in\ ([0-9]+)\ us ]]; then
        echo "  ok   kernel up in ${BASH_REMATCH[1]} us"
    fi
    if [[ "$MODE" == "kvm" && "$OVERLOADED" -eq 1 ]]; then
        echo "  ok   budget: kvm $complete_us us, not asserted (host load $LOAD1 on $CPUS cpus)"
    elif [[ "$MODE" == "kvm" ]]; then
        if [[ "$complete_us" -lt "$BUDGET_US" ]]; then
            echo "  ok   budget: kvm $complete_us us, under $BUDGET_US (host load $LOAD1 on $CPUS cpus)"
        else
            echo "  FAIL budget: kvm $complete_us us, over $BUDGET_US (host load $LOAD1 on $CPUS cpus)"
            fail=1
        fi
    else
        echo "  ok   budget: tcg $complete_us us, not asserted (no KVM on this machine)"
    fi
else
    echo "  FAIL no valid boot budget marker"
    fail=1
fi

if [[ "$fail" -ne 0 ]]; then
    echo
    echo "--- serial log ---"
    cat "$LOG"
    echo
    echo "FAIL: boot budget test"
    exit 1
fi

echo
echo "PASS: boot budget test ($MODE: $complete_us us from the first instruction to the last marker)"
echo "artifact kept in $OUT"
