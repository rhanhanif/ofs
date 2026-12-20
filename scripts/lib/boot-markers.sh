#!/usr/bin/env bash
# Shared assertions for the boot smoke tests.
#
# Every boot path (UEFI from disk, BIOS from disk, either firmware from the ISO)
# must reach the *same* kernel and produce the *same* kernel log. The kernel
# markers therefore live in one place, so a new boot path cannot quietly assert
# a weaker set than the existing ones.
#
# Source this after the serial log path is known:
#
#   source "$ROOT/scripts/lib/boot-markers.sh"
#   check_marker "$LOG" "[ofs-kernel] entry reached in long mode"
#   check_kernel  "$LOG" "$QEMU_STATUS" || fail=1

# check_marker LOG TEXT
#
# Prints "ok" or "FAIL" and returns non-zero on failure, so callers can
# accumulate a result instead of exiting on the first miss.
check_marker() {
    local log="$1"
    local text="$2"
    if grep -qF -- "$text" "$log"; then
        echo "  ok   $text"
        return 0
    fi
    echo "  FAIL $text"
    return 1
}

# check_kernel LOG QEMU_STATUS
#
# The kernel bring-up markers, the panic guard, and the exit status. QEMU is
# asked to exit through isa-debug-exit: the kernel writes 0x10 for a clean
# shutdown, which QEMU reports as status 33, and a panic writes 0x1F (status
# 63). So a crash can never be mistaken for a pass, and a hang shows up as the
# timeout status instead of a silent success.
check_kernel() {
    local log="$1"
    local status="$2"
    local fail=0

    check_marker "$log" "[ofs-kernel] entry reached in long mode" || fail=1
    check_marker "$log" "[ofs-kernel] boot info checksum ok" || fail=1
    check_marker "$log" "[ofs-kernel] gdt loaded" || fail=1
    check_marker "$log" "[ofs-kernel] idt loaded" || fail=1
    check_marker "$log" "[ofs-kernel] paging: own tables" || fail=1
    check_marker "$log" "[ofs-kernel] direct map probe at" || fail=1
    check_marker "$log" "[ofs-kernel] frame allocator self test passed" || fail=1
    check_marker "$log" "page fault handler recovered" || fail=1
    check_marker "$log" "resuming after breakpoint" || fail=1
    check_marker "$log" "[ofs-kernel] console self test passed" || fail=1

    # --- interrupts: the machine can now preempt the kernel ---------------
    # specs/interrupts.md §5 maps each of these to the requirement it proves.
    check_marker "$log" "[ofs-kernel] pic: remapped and masked" || fail=1
    check_marker "$log" "[ofs-kernel] acpi: rsdp ok" || fail=1
    check_marker "$log" "[ofs-kernel] acpi: madt lapic" || fail=1
    check_marker "$log" "[ofs-kernel] apic: enabled at" || fail=1
    check_marker "$log" "[ofs-kernel] timer: calibrated" || fail=1
    check_marker "$log" "[ofs-kernel] timer: 100 Hz periodic" || fail=1
    check_marker "$log" "[ofs-kernel] interrupts: enabling" || fail=1
    check_marker "$log" "[ofs-kernel] timer self test: " || fail=1
    check_marker "$log" "[ofs-kernel] timer self test passed" || fail=1

    # --- the heap: allocation, coalescing, and the arena's own invariants --
    # specs/heap.md §5 maps each marker to the requirement it proves.
    check_marker "$log" "[ofs-kernel] frame allocator: huge page at" || fail=1
    check_marker "$log" "[ofs-kernel] heap: window at" || fail=1
    check_marker "$log" "[ofs-kernel] heap self test: " || fail=1
    check_marker "$log" "[ofs-kernel] heap self test: coalesced" || fail=1
    check_marker "$log" "[ofs-kernel] heap self test: alignment ok" || fail=1
    check_marker "$log" "[ofs-kernel] heap self test: realloc ok" || fail=1
    check_marker "$log" "[ofs-kernel] heap self test passed" || fail=1

    # --- user mode: ring 3, syscalls, and a fault the kernel survives ------
    # specs/user-mode.md §6 maps each marker to the requirement it proves.
    check_marker "$log" "[ofs-kernel] user: msrs configured" || fail=1
    check_marker "$log" "[ofs-kernel] user: window " || fail=1
    check_marker "$log" "[ofs-kernel] user: entering ring 3 at" || fail=1
    check_marker "$log" "[ofs-user] hello from ring 3" || fail=1
    check_marker "$log" "[ofs-user] unmapped pointer returned EFAULT" || fail=1
    check_marker "$log" "[ofs-kernel] user: exit status 0" || fail=1
    check_marker "$log" "[ofs-user] attempting a privileged instruction" || fail=1
    check_marker "$log" "ring 3 fault caught: vector 13" || fail=1
    check_marker "$log" "[ofs-kernel] user: task terminated by vector 13" || fail=1
    check_marker "$log" "[ofs-kernel] user: kernel still running" || fail=1
    check_marker "$log" "[ofs-kernel] user: all " || fail=1
    check_marker "$log" " free frames still free" || fail=1
    check_marker "$log" "[ofs-kernel] user self test passed" || fail=1

    check_marker "$log" "[ofs-kernel] P1 slice complete" || fail=1

    if grep -qF -- "[ofs-kernel] PANIC" "$log"; then
        echo "  FAIL kernel panicked"
        fail=1
    fi

    if [[ "$status" -ne 33 ]]; then
        echo "  FAIL QEMU exit status $status (expected 33 from isa-debug-exit 0x10)"
        fail=1
    fi

    return "$fail"
}

# report_fail LOG
#
# Dumps the serial log so a CI run explains itself without a second download.
report_fail() {
    local log="$1"
    echo
    echo "--- serial log ---"
    cat "$log"
}
