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

# check_marker_count LOG TEXT COUNT
#
# Requires the text to appear exactly COUNT times. Where `check_marker` proves
# that something happened, this proves it happened once -- the difference between
# "a reader took the character" and "every reader took the same character".
check_marker_count() {
    local log="$1"
    local text="$2"
    local want="$3"
    # Occurrences, not lines: `tty_write` does not end a line, so two readers that
    # both report can print on the same one, and `grep -c` would count them once.
    local got
    got=$(grep -oF -- "$text" "$log" | wc -l)
    if [[ "$got" -eq "$want" ]]; then
        echo "  ok   $text (x$want)"
        return 0
    fi
    echo "  FAIL $text (expected $want, found $got)"
    return 1
}

# check_line LOG TEXT
#
# Requires TEXT to be a whole line of the log, not a substring of one. The shell's
# transcript is checked this way: `motd` as part of `cat motd` proves nothing about
# what `ls` printed, and a substring test would pass on a shell that never named a
# file at all.
check_line() {
    local log="$1"
    local text="$2"
    if grep -qxF -- "$text" "$log"; then
        echo "  ok   $text"
        return 0
    fi
    echo "  FAIL $text (not a line of its own)"
    return 1
}

# check_absent LOG TEXT
#
# Requires the text to appear nowhere in the log. One assertion needs this: the
# thread test's survivor prints only if the leader's exit failed to end it, so the
# line's absence is the proof. A timeout would be the same fact 60 seconds later
# and would say less about which fact it was.
check_absent() {
    local log="$1"
    local text="$2"
    if grep -qF -- "$text" "$log"; then
        echo "  FAIL $text (present, and it must not be)"
        return 1
    fi
    echo "  ok   no $text"
    return 0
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
    # specs/higher-half.md §5: the kernel runs in the top 2 GiB, and the low half
    # it used to run in is gone — the probe below has to fault, which is the one
    # assertion a passing boot cannot fake.
    check_marker "$log" "[ofs-kernel] higher half: kernel linked at" || fail=1
    check_marker "$log" "[ofs-kernel] paging: low memory unmapped" || fail=1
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
    # T11: the timer is one-shot, so the line that used to say "100 Hz periodic"
    # now says how many cycles of calibration became its first deadline.
    one_shot=$(grep -oE 'timer: one-shot, calibrated count [0-9]+' "$log" | head -1)
    if [[ "$one_shot" =~ timer:\ one-shot,\ calibrated\ count\ ([0-9]+) ]]; then
        if [[ "${BASH_REMATCH[1]}" -gt 0 ]]; then
            echo "  ok   one-shot timer calibrated to ${BASH_REMATCH[1]} cycles per deadline"
        else
            echo "  FAIL one-shot timer calibrated to zero cycles"
            fail=1
        fi
    else
        echo "  FAIL no one-shot timer marker"
        fail=1
    fi
    # T2/T10/T11: the period, measured instead of claimed. One quantum armed, timed
    # against the TSC clock, must land within a tenth of the tenth of a second it
    # was asked for -- and the line that follows says the timer is one deadline at a
    # time, which is the answer to what used to be a periodic tick.
    quantum=$(grep -oE 'timer: one quantum [0-9]+ us against [0-9]+ us asked for' "$log" | head -1)
    if [[ "$quantum" =~ timer:\ one\ quantum\ ([0-9]+)\ us\ against\ ([0-9]+)\ us\ asked\ for ]]; then
        measured=${BASH_REMATCH[1]}
        asked=${BASH_REMATCH[2]}
        if [[ "$asked" -eq 10000 && "$measured" -ge 9000 && "$measured" -le 11000 ]]; then
            echo "  ok   one quantum measured $measured us against $asked us asked for"
        else
            echo "  FAIL one quantum measured $measured us against $asked us asked for"
            fail=1
        fi
    else
        echo "  FAIL no valid one-quantum line"
        fail=1
    fi
    check_marker "$log" "[ofs-kernel] timer: rate" || fail=1
    deadline=$(grep -oE 'one deadline at a time at [0-9]+ Hz' "$log" | head -1)
    if [[ "$deadline" == "one deadline at a time at 100 Hz" ]]; then
        echo "  ok   one deadline at a time at 100 Hz"
    else
        echo "  FAIL the timer does not say it is one deadline at a time at 100 Hz"
        fail=1
    fi
    check_marker "$log" "[ofs-kernel] interrupts: enabling" || fail=1
    check_marker "$log" "[ofs-kernel] timer self test: " || fail=1
    # T1/T16: the clock is the TSC, so a CPU that masked interrupts still spends
    # time. The number is the host's, so what is asserted is the shape and the two
    # facts a break would move: the clock advanced, and nothing was preempted.
    masked=$(grep -oE 'timer: clock [0-9]+ tick\(s\) with interrupts off, [0-9]+ preemption\(s\)' "$log" | head -1)
    if [[ "$masked" =~ timer:\ clock\ ([0-9]+)\ tick\(s\)\ with\ interrupts\ off,\ ([0-9]+)\ preemption\(s\) ]]; then
        if [[ "${BASH_REMATCH[1]}" -gt 0 && "${BASH_REMATCH[2]}" -eq 0 ]]; then
            echo "  ok   the clock advanced ${BASH_REMATCH[1]} tick(s) with interrupts off and preempted nothing"
        else
            echo "  FAIL with interrupts off the clock moved ${BASH_REMATCH[1]} and preempted ${BASH_REMATCH[2]}"
            fail=1
        fi
    else
        echo "  FAIL no masked-clock line"
        fail=1
    fi
    # T16's other half, and the line that found a bug rather than confirmed one: the
    # busy wait measures itself. The value is asserted in the kernel, where it can
    # panic; here the assertion is that the measurement exists at all and the number
    # is put in the log, because a marker that re-checked a bound the kernel already
    # panics on would be a check that can never differ.
    spin=$(grep -oE 'timer: thirty milliseconds of spinning took [0-9]+ us' "$log" | head -1)
    if [[ -n "$spin" ]]; then
        echo "  ok   the busy wait measured itself: ${spin#timer: }"
    else
        echo "  FAIL the busy wait did not say how long it took"
        fail=1
    fi
    check_marker "$log" "[ofs-kernel] timer self test passed" || fail=1

    # --- the IO APIC, and a key from the controller into a buffer ----------
    # R23: the MADT's own mapping, printed rather than assumed. IRQ 0 is GSI 2 on
    # a PC-compatible machine, which is why the key's line and the timer's number
    # are not the same number.
    check_marker "$log" "[ofs-kernel] acpi: irq 0 -> gsi 2 " || fail=1
    # specs/interrupts.md R20-R27 and specs/keyboard.md K1-K15 map each marker to
    # the requirement it proves. The CI machine translates scancodes (set 1), so
    # the byte count is the set-1 one; the character count is not set-dependent.
    check_marker "$log" "[ofs-kernel] ioapic: id " || fail=1
    check_marker "$log" " redirection entries, gsi base " || fail=1
    check_marker "$log" "[ofs-kernel] kbd: controller ready, scancode set 1 (translated)" || fail=1
    # R23/R24: IRQ 1 reaches GSI 1 and vector 0x41 -- looked up, not assumed.
    check_marker "$log" "[ofs-kernel] kbd: irq 1 -> gsi 1 on vector " || fail=1
    # R25/R26: unmasked only after the handler existed.
    check_marker "$log" "[ofs-kernel] kbd: irq 1 unmasked" || fail=1
    # K5-K7/K12/K13: nine bytes, four characters, one release.
    check_marker "$log" "[ofs-kernel] kbd: 9 bytes injected, 4 characters, 1 release" || fail=1
    # K9/K11/K13: in order, and the buffer can be read.
    check_marker "$log" "[ofs-kernel] kbd: the buffer holds \"ofs1\"" || fail=1
    # K14: the test leaves nothing behind.
    check_marker "$log" "[ofs-kernel] kbd: the buffer is empty again" || fail=1
    # K8/K16: a byte held while masked is served when they come back.
    check_marker "$log" "[ofs-kernel] kbd: a byte held while masked arrived when they came back" || fail=1
    # K9/K10/K15: capacity is 63, and the 64th is dropped, not an overwrite.
    check_marker "$log" "[ofs-kernel] kbd: 63 characters fit, the 1 after them was dropped rather than overwriting" || fail=1
    check_marker "$log" "[ofs-kernel] kbd: 1 byte(s) dropped since boot, and one of them on purpose" || fail=1
    check_marker "$log" "[ofs-kernel] kbd self test passed" || fail=1
    # R25/R26: nothing is enabled that nobody serves. A vector arriving with no
    # handler is reported, so its absence is an assertion of its own.
    if grep -qF -- "[ofs-kernel] irq: unhandled vector" "$log"; then
        echo "  FAIL an interrupt arrived on a vector with no handler"
        fail=1
    fi

    # --- the heap: allocation, coalescing, and the arena's own invariants --
    # specs/heap.md §5 maps each marker to the requirement it proves.
    check_marker "$log" "[ofs-kernel] frame allocator: huge page at" || fail=1
    check_marker "$log" "[ofs-kernel] heap: window at" || fail=1
    check_marker "$log" "[ofs-kernel] heap self test: " || fail=1
    check_marker "$log" "[ofs-kernel] heap self test: coalesced" || fail=1
    check_marker "$log" "[ofs-kernel] heap self test: alignment ok" || fail=1
    check_marker "$log" "[ofs-kernel] heap self test: realloc ok" || fail=1
    check_marker "$log" "[ofs-kernel] heap self test passed" || fail=1

    # --- user mode: ring 3 and the syscall path ---------------------------
    # specs/user-mode.md §6 maps these to the requirements they prove. The
    # transition is exercised by the scheduler, so the markers come from the
    # processes it runs.
    check_marker "$log" "[ofs-kernel] user: msrs configured" || fail=1
    check_marker "$log" "[ofs-user pid 1] hello from ring 3" || fail=1
    check_marker "$log" "[ofs-user pid 1] unmapped pointer returned EFAULT" || fail=1
    check_marker "$log" "[ofs-user pid 1] registers survived the syscall" || fail=1

    # --- processes: address spaces, kernel stacks, preemption -------------
    # specs/scheduler.md §6 maps each marker to the requirement it proves.
    check_marker "$log" "[ofs-kernel] sched: kernel stack arena at" || fail=1
    check_marker "$log" "[ofs-kernel] sched: process 1 created" || fail=1
    check_marker "$log" "[ofs-kernel] sched: pid 1: kernel stack " || fail=1
    check_marker "$log" "[ofs-kernel] sched: 3 of 3 test processes created" || fail=1
    # S3/S5: three processes at the same virtual addresses, each reading back its
    # own pid after the others have run.
    check_marker "$log" "[ofs-user pid 1] data page is still mine after preemption" || fail=1
    check_marker "$log" "[ofs-user pid 2] data page is still mine after preemption" || fail=1
    check_marker "$log" "[ofs-user pid 3] data page is still mine after preemption" || fail=1
    # S9/S15: the rogue process is killed by the CPU, the others are not.
    check_marker "$log" "[ofs-user pid 4] attempting a privileged instruction" || fail=1
    check_marker "$log" "[ofs-kernel] sched: pid 4 faulted, vector 13" || fail=1
    # S14: three exits, and 51 of the 54 switches came from the timer, which is
    # the only proof that a program was stopped without asking to be.
    check_marker "$log" "[ofs-kernel] sched: pid 1 exited with status 0" || fail=1
    check_marker "$log" "[ofs-kernel] sched: 4 outcomes" || fail=1
    check_marker "$log" " switches, " || fail=1
    check_marker "$log" " of them on the timer" || fail=1
    # S19: every frame the processes held is back.
    check_marker "$log" "[ofs-kernel] sched: frames returned," || fail=1
    check_marker "$log" "[ofs-kernel] sched self test passed" || fail=1

    # --- fork, wait, and blocking inside a syscall -------------------------
    # specs/process-lifecycle.md §6 maps each marker to the requirement it proves.
    # L2/L3/L5: the child's window pages are the parent's, shared until written.
    check_marker "$log" "[ofs-kernel] sched: pid 5 forked: pid 6 in slot 1, code " || fail=1
    check_marker "$log" "[ofs-kernel] sched: pid 6 shares 3 frame(s) with pid 5" || fail=1
    # L4/L6: the child sees what the parent wrote before the fork, and its own
    # write afterwards does not reach the parent.
    check_marker "$log" "[ofs-user pid 6] child says the copy is a copy" || fail=1
    # L10: the parent gave up the CPU instead of spinning.
    check_marker "$log" "[ofs-kernel] sched: pid 5 blocked in proc_wait for pid 6" || fail=1
    # L11/L12: the child ended first and stayed collectable.
    check_marker "$log" "[ofs-kernel] sched: pid 6 is collectable by pid 5" || fail=1
    # L8/L9: the parent got the pid and the status back.
    check_marker "$log" "[ofs-user pid 5] wait returned the child's pid and status" || fail=1
    check_marker "$log" "[ofs-kernel] sched: pid 6 exited with status 66" || fail=1
    check_marker "$log" "[ofs-kernel] sched: 1 fork(s), 1 block(s)" || fail=1
    check_marker "$log" "[ofs-kernel] sched: fork and wait self test passed" || fail=1

    # --- pages shared until written: copy-on-write and demand fill ---------
    # specs/cow.md §5 maps each marker to the requirement it proves.
    # C1/C3: the child read the frame the parent wrote, before either wrote to it.
    check_marker "$log" "[ofs-user pid 28] cow: the child read the page its parent wrote" || fail=1
    # C4: the child's write made a private copy -- the log line says which page,
    # for which process, and where the copy landed.
    check_marker "$log" "[ofs-kernel] sched: cow: page 0x0000000000601000 copied for pid 28" || fail=1
    # C4 again, from the other side: the parent's write did not reach the child,
    # and the child's did not reach the parent.
    check_marker "$log" "[ofs-user pid 28] cow: the parent's write after the child's did not reach the child" || fail=1
    check_marker "$log" "[ofs-user pid 27] cow: the child's write did not reach the parent" || fail=1
    # D1/D2/D3: the parent's stack page was a promise that a write filled, the
    # fork shared it, and the child found the value in it.
    check_marker "$log" "[ofs-kernel] sched: cow: page 0x00000000009fe000 filled for pid 27" || fail=1
    check_marker "$log" "[ofs-user pid 27] cow: the child's stack came back with the value it left there" || fail=1
    # P4/D2: the child's 12 KiB probe is a stack page neither side touched with an
    # instruction -- the kernel filled it because a syscall was handed it. A kernel
    # that trusted the tables alone would have answered EFAULT, and the run would
    # have died at the promise check instead of reaching this line.
    check_marker "$log" "[ofs-kernel] sched: cow: page 0x00000000009fd000 filled for pid 28" || fail=1
    # C2/D5: the counts, read out of the line by name, and exact: three pages
    # shared, the one page each side wrote copied, and the three pages the program
    # touched filled. An extra count is a page that arrived without a reason.
    counters=$(grep -oE 'sched: [0-9]+ frame[(]s[)] shared, [0-9]+ copied, [0-9]+ filled' "$log" | head -1)
    if [[ "$counters" =~ ([0-9]+)\ frame\(s\)\ shared,\ ([0-9]+)\ copied,\ ([0-9]+)\ filled ]]; then
        shared=${BASH_REMATCH[1]}
        copied=${BASH_REMATCH[2]}
        filled=${BASH_REMATCH[3]}
        if [[ "$shared" -eq 3 && "$copied" -eq 2 && "$filled" -eq 3 ]]; then
            echo "  ok   $shared frame(s) shared, $copied copied, $filled filled"
        else
            echo "  FAIL $shared shared, $copied copied, $filled filled"
            fail=1
        fi
    else
        echo "  FAIL no cow counters line of the expected form"
        fail=1
    fi
    # C2: a fork takes tables and nothing else. Three for the space, one per slot
    # that has pages: this program has pages in three of them.
    fork_frames=$(grep -oE 'sched: fork took [0-9]+ frame[(]s[)]' "$log" | head -1)
    if [[ "$fork_frames" =~ ([0-9]+)\ frame ]]; then
        if [[ "${BASH_REMATCH[1]}" -ge 3 && "${BASH_REMATCH[1]}" -le 6 ]]; then
            echo "  ok   the fork took ${BASH_REMATCH[1]} frames, all tables"
        else
            echo "  FAIL the fork took ${BASH_REMATCH[1]} frames"
            fail=1
        fi
    else
        echo "  FAIL no fork frame count in the log"
        fail=1
    fi
    # P2/P3: a page inside a slot that no segment covers, and an address outside
    # every slot, both end the process, and the kernel says which address it died
    # on. The two lines each program prints after its fault must never appear: a
    # kernel that answered either fault would let them run on.
    check_marker "$log" "[ofs-user pid 29] pagefault: reading a page no segment covers" || fail=1
    check_marker "$log" "address 0x00000000007f0000" || fail=1
    check_marker "$log" "[ofs-user pid 30] pagefault: reading an address outside the window" || fail=1
    check_marker "$log" "address 0x0000000000c00000" || fail=1
    check_absent "$log" "pagefault: a page no segment covers was mapped" || fail=1
    check_absent "$log" "pagefault: an address outside the window was served" || fail=1
    check_marker "$log" "[ofs-kernel] cow self test passed" || fail=1

    # --- the memory a program asks for: regions, mmap and munmap -----------
    # specs/vma.md §5 maps each marker to the requirement it proves. The program
    # runs twice, and the second run is the one that can be compared with itself:
    # the first grows the heap to hold 131 072 page states.
    # V4/§3.4: a mapping the kernel placed, page-aligned, above the stack and
    # inside the covered gigabyte.
    check_marker "$log" "[ofs-user pid 31] vm: mmap returned a page-aligned address in the mmap area" || fail=1
    # §3.4: successive placings grow downwards and stay adjacent.
    check_marker "$log" "[ofs-user pid 31] vm: the next mapping went below the first one" || fail=1
    # V4: MAP_FIXED puts the region where it was asked to.
    check_marker "$log" "[ofs-user pid 31] vm: MAP_FIXED mapped the address it was given" || fail=1
    # V5: half a gigabyte of promise on a machine with 128 MiB. An `mmap` that
    # allocated its pages here would have answered -ENOMEM instead.
    check_marker "$log" "[ofs-user pid 31] vm: half a gigabyte of promise cost no frame" || fail=1
    # V4: a range that cannot be placed is refused, and MAP_FIXED over somebody
    # else's mapping does not clobber it.
    check_marker "$log" "[ofs-user pid 31] vm: a mapping that cannot be placed answered ENOMEM" || fail=1
    check_marker "$log" "[ofs-user pid 31] vm: MAP_FIXED over a mapping was refused and the mapping survived" || fail=1
    # V4: the arguments the kernel will not guess at.
    check_marker "$log" "[ofs-user pid 31] vm: every argument the kernel cannot honour was refused" || fail=1
    # V5: the first touch of a promised page fills it, and the fill is zeroes.
    check_marker "$log" "[ofs-user pid 31] vm: two written pages kept what was written" || fail=1
    check_marker "$log" "[ofs-user pid 31] vm: an untouched page read as zero" || fail=1
    # V6: an unmap in the middle splits the region and leaves both halves usable.
    check_marker "$log" "[ofs-user pid 31] vm: munmap split a mapping in the middle" || fail=1
    # V6/V9: the hole is really a hole -- a child that reads it is killed by the
    # fault handler, with the vector the kernel names.
    check_marker "$log" "[ofs-user pid 31] vm: a read of the hole killed the child with a page fault" || fail=1
    check_marker "$log" "[ofs-kernel] sched: pid 32 faulted, vector 14" || fail=1
    # V11: `exec` builds a new space from the new image's segments. The child that
    # becomes `vmchild` looks for the parent's fixed mapping and dies instead of
    # finding it (`user/vmchild.asm`).
    check_marker "$log" "[ofs-user pid 31] vm: exec did not carry the old program's mapping over" || fail=1
    check_marker "$log" "[ofs-kernel] sched: pid 33 faulted, vector 14" || fail=1
    # V8/V10: the forks shared the parent's present pages, and its own values
    # survived both children.
    check_marker "$log" "[ofs-user pid 31] vm: the image still maps its own regions after the child ran" || fail=1
    # V6/V7: the ranges gave their frames back.
    check_marker "$log" "[ofs-user pid 31] vm: munmap returned every frame it took" || fail=1
    # V6/V7/V12: the counters, read out of the line by name and exact. Four
    # mappings, six ranges removed, five pages filled (four the program asked for
    # and one the kernel wrote for `exec`), one page copied (the `.bss` a wait
    # stores into), ten pages shared by the two forks. Both runs must print it, and
    # the frame count must be the same before and after each.
    #
    # The frame total is not a constant: it is what the firmware and the direct map
    # left over, and it differs between UEFI, BIOS and the ISO. What must hold is
    # that each run's own numbers are equal before and after, so both are read out
    # of the line and compared with each other.
    vm_runs=0
    vm_leaks=0
    while IFS= read -r line; do
        if [[ "$line" =~ sched:\ vm\ run\ [12]:\ 4\ mapping\(s\),\ 6\ removed,\ 5\ page\(s\)\ filled,\ 1\ copied,\ 10\ shared,\ frames\ ([0-9]+)\ -\>\ ([0-9]+),\ heap\ ([0-9]+)/([0-9]+)\ -\>\ ([0-9]+)/([0-9]+) ]]; then
            vm_runs=$((vm_runs + 1))
            if [[ "${BASH_REMATCH[1]}" != "${BASH_REMATCH[2]}" ]]; then
                echo "  FAIL a vm run took frames: ${BASH_REMATCH[1]} -> ${BASH_REMATCH[2]}"
                vm_leaks=1
            fi
            if [[ "${BASH_REMATCH[3]}/${BASH_REMATCH[4]}" != "${BASH_REMATCH[5]}/${BASH_REMATCH[6]}" ]]; then
                echo "  FAIL a vm run changed the heap: ${BASH_REMATCH[3]}/${BASH_REMATCH[4]} -> ${BASH_REMATCH[5]}/${BASH_REMATCH[6]}"
                vm_leaks=1
            fi
        fi
    done < <(grep 'sched: vm run ' "$log")
    if [[ "$vm_runs" -eq 2 && "$vm_leaks" -eq 0 ]]; then
        echo "  ok   both vm runs made 4 mappings, removed 6 and returned every frame"
    elif [[ "$vm_runs" -ne 2 ]]; then
        echo "  FAIL the vm counters line is not what two identical runs must print"
        fail=1
    else
        fail=1
    fi
    # V7: the tables a range used are given back. The last `munmap` of each run has
    # emptied every area the program's mappings were in, so the space is down to the
    # three regions the loader made and the two tables they need -- five, with the
    # two top levels and the directory. A `munmap` that only cleared entries would
    # leave two empty tables behind and this number would be seven.
    check_marker_count "$log" "[ofs-kernel] sched: pid 31 munmap 0x0000000010000000: 3 region(s), 5 page table(s)" 1 || fail=1
    check_marker_count "$log" "[ofs-kernel] sched: pid 34 munmap 0x0000000010000000: 3 region(s), 5 page table(s)" 1 || fail=1
    check_marker "$log" "[ofs-kernel] vm self test passed" || fail=1

    # --- exec: replacing a process's image ---------------------------------
    # specs/exec.md §5 maps each marker to the requirement it proves.
    # E1/E4: the child became a different image in a different address space.
    check_marker "$log" "[ofs-kernel] sched: pid 8 exec /exec-child: entry 0x" || fail=1
    # E8/E9/E14: the argument block is on the new stack with what the parent passed.
    check_marker "$log" "[ofs-kernel] sched: pid 8 exec: stack 0x" || fail=1
    check_marker "$log" ", argc 4, envc 1" || fail=1
    # D5 (`specs/cow.md`): the argument block lands in a promised stack page, so
    # `exec` fills one. The child touches the same page before it execs and again
    # after, so the page must arrive twice: once because a fault asked for it and
    # once because the kernel wrote the new image's arguments into it.
    # The pid is closed with its arrow, not left as a prefix: `pid 8` is a prefix of
    # `pid 83`, and the stress run below reaches three-digit pids and would be
    # counted here.
    arg_fills=$(grep -cE "sched: cow: page 0x00000000009ff000 filled for pid 8 -> 0x[0-9a-f]+$" "$log")
    if [[ "$arg_fills" -eq 2 ]]; then
        echo "  ok   exec filled the argument block page and said so"
    else
        echo "  FAIL the argument block page was filled ${arg_fills} time(s), not 2"
        fail=1
    fi
    # E7/E14: the new image's own view of the call.
    check_marker "$log" "[ofs-user pid 8] exec was given the arguments" || fail=1
    # E4: the address the previous image wrote is zero in the new one.
    check_marker "$log" "[ofs-user pid 8] the image before exec is gone" || fail=1
    # E7: no general purpose register survived.
    check_marker "$log" "[ofs-user pid 8] the registers before exec are gone" || fail=1
    # E2/E3: same pid on both sides of the change.
    check_marker "$log" "[ofs-user pid 8] exec kept my pid" || fail=1
    # E1/E12: a refused exec left the caller alone, and said why.
    check_marker "$log" "[ofs-user pid 7] a failed exec left this program alone" || fail=1
    check_marker "$log" "[ofs-kernel] sched: 1 exec(s), 2 attempted" || fail=1
    check_marker "$log" "[ofs-kernel] sched: pid 8 exited with status 66" || fail=1
    check_marker "$log" "[ofs-kernel] sched: exec self test passed" || fail=1

    # --- ramfs: the namespace and the file calls ---------------------------
    # specs/ramfs.md §5 maps each marker to the requirement it proves.
    # F4: the boot seed set, in the order it was created.
    check_marker "$log" "[ofs-kernel] fs: 10 entries, 8 of them images" || fail=1
    # F10/F16: a name selected a file, and what was read was what it holds.
    check_marker "$log" "[ofs-user pid 9] read the seeded file" || fail=1
    # F15: the offset moved with the seek, not with something else.
    check_marker "$log" "[ofs-user pid 9] seek moved the offset" || fail=1
    # F5: a closed handle is `EBADF`, not a second life.
    check_marker "$log" "[ofs-user pid 9] a closed handle is not a handle" || fail=1
    # F12: a file the program wrote itself.
    check_marker "$log" "[ofs-user pid 9] wrote and read back its own file" || fail=1
    # F13: a read-only entry refused the write and kept its bytes.
    check_marker "$log" "[ofs-user pid 9] a read-only entry kept its bytes" || fail=1
    # F17: a buffer too small for a record is refused, and moves nothing.
    check_marker "$log" "[ofs-user pid 9] a short buffer gets no half record" || fail=1
    # F4/F17: the namespace lists what it has, in creation order.
    check_marker "$log" "[ofs-user pid 9] the namespace lists what it has" || fail=1
    # F18: a directory handle cannot be read and a file handle cannot be listed.
    check_marker "$log" "[ofs-user pid 9] the wrong kind of handle is refused" || fail=1
    # F11: the range is checked before the first byte is copied.
    check_marker "$log" "[ofs-user pid 9] a bad pointer is not a buffer" || fail=1
    # F19: exec takes a file, and only an executable one.
    check_marker "$log" "[ofs-user pid 9] exec refuses what is not an image" || fail=1
    # F2: a name longer than the namespace allows.
    check_marker "$log" "[ofs-user pid 9] a long name is refused" || fail=1
    # F7: the child has the same body and its own offset.
    check_marker "$log" "[ofs-user pid 9] a forked child shares the body, not the offset" || fail=1
    # F5/F14/F20: both tables are limits, and both refuse rather than truncate.
    check_marker "$log" "[ofs-user pid 9] the tables fill and refuse" || fail=1
    # F9: nothing is still open once the process that held it has ended.
    check_marker "$log" "[ofs-kernel] fs: 0 handles open, 16 inodes, 24 bytes owned" || fail=1
    check_marker "$log" "[ofs-kernel] fs self test passed" || fail=1

    # --- the console, input side: a process can ask for a character --------
    # specs/tty.md §5 maps each marker to the requirement it proves.
    # T10/T11: the shell prompted and echoed what was typed at it.
    check_marker "$log" "ofs> " || fail=1
    # T12: the command it knows printed its argument. The typed line has to be a
    # line of its own, not a substring of some longer line: a substring test would
    # pass even if the shell echoed each character on a line of its own, and a
    # kernel that echoed as well turns the line into `eecchhoo hhii`.
    # The typed line is the prompt and the echo and nothing else. The test types
    # ahead of the shell, so the line is deterministic; a kernel that echoed as
    # well would print `ofs> eecchhoo hhii`, and a shell that echoed each character
    # on a line of its own would print `ofs> e` first (`specs/resilience.md` R9).
    if ! grep -qxE -- "ofs> echo hi" "$log"; then
        echo "  FAIL echo hi (the typed line is not on a line of its own)"
        fail=1
    else
        echo "  ok   echo hi"
    fi
    if ! grep -qxF -- "hi" "$log"; then
        echo "  FAIL hi (no line of its own after the command)"
        fail=1
    else
        echo "  ok   hi"
    fi
    # ...and the one it does not know said so instead of doing something.
    check_marker "$log" "bogus: no such command" || fail=1

    # --- specs/shell.md: the four commands and the one call they needed ---
    # Every line below is the transcript itself: the boot test typed it through the
    # keyboard controller, so a shell that printed nothing fails here even if the
    # kernel is entirely correct.
    #
    # S5: `ls` with no argument listed the namespace. `ofs> ls` happens twice --
    # once bare, once with `motd` after it as the not-a-directory case.
    check_marker_count "$log" "ofs> ls" 3 || fail=1
    # The entries are lines of their own, not substrings of the echo of the command.
    check_line "$log" "motd" || fail=1
    check_line "$log" "hello.txt" || fail=1
    # S6: `cat` printed the file and nothing else, newline included.
    check_marker "$log" "ofs> cat motd" || fail=1
    check_line "$log" "OFS is a kernel, not a distribution." || fail=1
    # S7/S10: `ps` printed a header and the shell's own row, in the running state.
    check_marker "$log" "ofs> ps" || fail=1
    check_line "$log" "PID  PPID STATE" || fail=1
    if grep -qE '^[0-9]+ +[0-9]+ +running$' "$log"; then
        echo "  ok   a ps row says running"
    else
        echo "  FAIL a ps row says running (no <pid> <ppid> running line)"
        fail=1
    fi
    # S5/S6: a name that is not there, and one that is a file, are told apart.
    check_marker "$log" "ls: motd: not a directory" || fail=1
    check_marker "$log" "cat: nosuch: no such file" || fail=1
    # S2: what follows the command word is the argument, spaces and all.
    check_marker "$log" "ls:  motd: no such file" || fail=1
    # S3: an unknown command is reported by its first word, not by the line.
    check_marker_count "$log" "bogus: no such command" 1 || fail=1
    # S2: a line of only spaces is an unknown command with an empty word, so the
    # complaint starts at the colon.
    check_line "$log" ": no such command" || fail=1
    # S9: a name longer than the namespace allows is refused, not truncated.
    check_marker "$log" "cat: the name is longer than the namespace allows" || fail=1
    # S11: `proc_list` refuses a short count and a bad buffer, and its records are
    # whole and about this process (`user/fs.asm` asks it what a program can).
    check_marker "$log" "[ofs-user pid 9] the process table arrives in whole records" || fail=1
    # S8: `help` listed all six commands.
    check_line "$log" "echo <text>  print the rest of the line" || fail=1
    check_line "$log" "ls [path]    list a directory" || fail=1
    check_line "$log" "cat <path>   print a file" || fail=1
    check_line "$log" "ps           list the processes" || fail=1
    check_line "$log" "help         this list" || fail=1
    check_line "$log" "exit         end the shell" || fail=1
    # T13: the shell ended by itself, with status 0.
    check_marker_count "$log" "tty: shell pid " 1 || fail=1
    check_marker "$log" "[ofs-kernel] tty: the shell ran, echoed and exited" || fail=1
    # T2: both readers asked for a character at an address they may not write,
    # were refused, and were still handed their own character afterwards.
    check_marker_count "$log" "tty: reader refused a bad buffer" 2 || fail=1
    # T15: an unreadable range printed nothing and was refused rather than read.
    check_marker_count "$log" "tty: reader refused a bad write" 2 || fail=1
    # T4: both readers printed exactly one block -- which is what "it stopped
    # instead of spinning" looks like from outside. The shell is not in this count:
    # the test types its first character before the shell runs, so a shell that is
    # fed ahead legitimately never waits (`specs/resilience.md` R9).
    check_marker_count "$log" " blocked on input" 2 || fail=1
    # T5: at least one of them had to be made runnable again, because a parked
    # process runs only after a wake.
    check_marker "$log" " block(s), " || fail=1
    check_marker "$log" " wake(s)" || fail=1
    # T6/T14: two readers, two characters, and each character reached exactly one
    # of them -- the count is what makes "one reader" an assertion.
    check_marker_count "$log" 'tty: reader got "x"' 1 || fail=1
    check_marker_count "$log" 'tty: reader got "y"' 1 || fail=1
    check_marker_count "$log" "tty: reader pid " 2 || fail=1
    check_marker "$log" "[ofs-kernel] tty: one character reached one reader, the other waited for the next" || fail=1
    check_marker "$log" "[ofs-kernel] tty self test passed" || fail=1

    # P13: exec replaces the image and keeps the handle table, so a pipe made
    # before the call is the same pipe with the same byte afterwards.
    check_marker "$log" "exec: the pipe survived the new image" || fail=1

    # --- pipes: two processes and one queue --------------------------------
    # specs/pipe.md §5 maps each marker to the requirement it proves.
    # P4/P5: a pipe is two handles in the one table.
    check_marker "$log" "pipe: read end and write end are different handles" || fail=1
    # P7: the wrong end of a pipe is a wrong question, not an empty answer.
    check_marker "$log" "pipe: the wrong end is a bad handle" || fail=1
    # P10: a pipe has no size and no position, and says so.
    check_marker "$log" "pipe: a pipe has no position" || fail=1
    # P6: an empty pipe with a writer still open is a wait, not an end of file.
    check_marker "$log" "pipe: a reader waited for the first byte" || fail=1
    # P4: the destination is checked before anything is created.
    check_marker "$log" "pipe: a bad pointer creates nothing" || fail=1
    # P6/P8/P11/P16: 1025 bytes -- one more than the ring holds -- crossed from
    # one process to the other through a handle table that was copied by fork.
    check_marker_count "$log" "pipe: 1025 bytes crossed the pipe" 1 || fail=1
    check_marker "$log" "pipe: the bytes arrived in order and none were lost" || fail=1
    # P9/P12: the last writer closed, and what the reader got was the end of the
    # file rather than another wait.
    check_marker "$log" "pipe: end of file after the last writer closed" || fail=1
    # P8/P9: a write with no reader is refused instead of silently succeeding.
    check_marker "$log" "pipe: writing to a pipe with no reader is refused" || fail=1
    # P9: a closed handle is not a handle.
    check_marker "$log" "pipe: a closed handle is not a handle" || fail=1
    # P9: every end closed means the pipe and its slot are free again -- the
    # same handles come back from the next pipe.
    check_marker "$log" "pipe: the pipe was freed and the slot reused" || fail=1
    # P3/P9: and the slot itself comes back, not just the handles: twelve pipes
    # served out of a pool of eight.
    check_marker "$log" "pipe: eight slots served twelve pipes" || fail=1
    # P12: an end held by a process that ends closes with it, so a reader is not
    # left waiting for a writer that no longer exists.
    check_marker "$log" "pipe: a process that ends closes its end" || fail=1
    # P9/P14: a reader blocked when the last writer's process ends is woken by
    # that close, which is the only thing that can end the wait.
    check_marker "$log" "pipe: a reader waiting when the writer ends is woken" || fail=1
    # P18: every process ended cleanly. The block and wake counters are printed
    # as evidence and not asserted, because which side waits depends on the
    # interleaving and every interleaving that delivers the bytes is correct.
    check_marker_count "$log" "[ofs-kernel] pipe: pid " 5 || fail=1
    if ! grep -qE '^\[ofs-kernel\] pipe: [0-9]+ block\(s\), [0-9]+ wake\(s\)$' "$log"; then
        echo "  FAIL the pipe counters line is not of the form N block(s), M wake(s)"
        fail=1
    else
        echo "  ok   pipe counters line"
    fi
    check_marker "$log" "[ofs-kernel] pipe self test passed" || fail=1

    # --- threads: several contexts in one process -------------------------
    # specs/threads.md §5 maps each marker to the requirement it proves.
    # T6: the new context started at the entry the caller named, with its argument
    # in %rdi and its own stack in %rsp.
    check_marker "$log" "thread: the new context started at its entry with its argument" || fail=1
    # T1: a write from one thread is visible in another with no call in between.
    check_marker "$log" "thread: the thread found the main thread's memory" || fail=1
    # T2: the handle the leading thread opened is usable, and its position is
    # shared, so the two reads see consecutive bytes of one file.
    check_marker "$log" "thread: the thread read the handle the main thread opened" || fail=1
    # T3: a thread is not a process, so the pid is the process's.
    check_marker "$log" "thread: the thread was told the process's pid" || fail=1
    # T13: a yield returns zero, and (T18) every yield that had a ready context to
    # go to switched -- the two counters are equal.
    check_marker "$log" "thread: yield returned zero" || fail=1
    # The two equalities are the assertion: every thread that was created ended,
    # and every yield that had somewhere to go switched. The numbers come out of
    # the line by name, so a change to the wording fails the match instead of
    # shifting a positional parameter onto the wrong comparison.
    counters=$(grep -oE 'sched: [0-9]+ thread[(]s[)] created, [0-9]+ ended, [0-9]+ yield[(]s[)], [0-9]+ switched' "$log" | head -1)
    if [[ "$counters" =~ ([0-9]+)\ thread\(s\)\ created,\ ([0-9]+)\ ended,\ ([0-9]+)\ yield\(s\),\ ([0-9]+)\ switched ]]; then
        created=${BASH_REMATCH[1]}
        ended=${BASH_REMATCH[2]}
        yields=${BASH_REMATCH[3]}
        switched=${BASH_REMATCH[4]}
        if [[ "$created" -eq 5 && "$created" -eq "$ended" && "$yields" -gt 0 && "$yields" -eq "$switched" ]]; then
            echo "  ok   $created thread(s) created and ended, $yields yield(s) and switched"
        else
            echo "  FAIL $created created, $ended ended, $yields yield(s), $switched switched"
            fail=1
        fi
    else
        echo "  FAIL no thread counters line of the expected form"
        fail=1
    fi
    # T8/T9: a thread ended on its own and the process went on using its pid, its
    # handles and its memory.
    check_marker "$log" "thread: a thread ended and the process kept running" || fail=1
    # T16/T17: two live contexts, one row in the process table.
    check_marker "$log" "thread: ps showed one process with two threads" || fail=1
    # T5: every create that cannot be honoured is refused before a slot is taken.
    # The count below is the check on "creating nothing": five, not more.
    check_marker "$log" "thread: every create that could not be honoured was refused" || fail=1
    # T11: both calls are refused in a thread, because each would have to touch an
    # address space another context is standing in.
    check_marker "$log" "thread: fork and exec are refused in a thread" || fail=1
    # T14/T16: the leading thread blocks in `proc_wait`, a thread of the same
    # process runs, and `ps` reports the process as running because that thread is.
    check_marker "$log" "thread: ps showed the process running while the main thread waited" || fail=1
    # T10: a fault in a thread ends the whole process, with the faulting vector as
    # its outcome; and the thread that executed the invalid instruction never
    # reaches the end of its own spin.
    check_marker "$log" "thread: a fault in a thread ends its process" || fail=1
    check_absent "$log" "thread: the process survived a fault in its thread" || fail=1
    if ! grep -qE '^\[ofs-kernel\] sched: pid [0-9]+ faulted, vector 6$' "$log"; then
        echo "  FAIL no process reported an invalid opcode as its outcome"
        fail=1
    else
        echo "  ok   a fault in a thread ended its process with vector 6"
    fi
    # Five threads were created, and the kernel counted every one of them ending.
    # A thread-created line names the process the thread belongs to, and the SMP
    # test creates four threads of its own further down the same log (three
    # writers and the spinner), so the count is scoped to the two processes the
    # thread test runs.
    # The stress run at the end of the boot creates a thread per iteration, so these
    # counts are taken over the log before it started. The number is still the nine
    # the thread test and the SMP test create; what it must not become is a count
    # that includes a loop's threads, which is why the cut is named.
    pre_stress=$(mktemp)
    sed -n '1,/\[ofs-kernel\] stress: target/p' "$log" > "$pre_stress"
    check_marker_count "$pre_stress" "thread tid " 9 || fail=1
    check_marker_count "$pre_stress" "of pid 19, entry" 4 || fail=1
    check_marker_count "$pre_stress" "of pid 20, entry" 1 || fail=1
    rm -f "$pre_stress"
    # T15: the mask is accepted for a thread of this process and refused for a
    # mask without CPU 0 and for a tid that is not a thread here.
    check_marker "$log" "thread: affinity was accepted, and a zero mask and a stranger's tid refused" || fail=1
    check_marker "$log" "thread: the process is still alive with one thread left" || fail=1
    # T9's harder half, as an absence: the thread the leader was still holding when
    # it exited never runs again, so it never prints.
    check_absent "$log" "thread: the spinner survived the leader" || fail=1
    check_marker "$log" "[ofs-kernel] thread self test passed" || fail=1

    # --- SMP: four CPUs, per-CPU state, and one kernel lock ----------------
    # specs/smp.md §5 maps each marker to the requirement it proves.
    check_marker "$log" "[ofs-kernel] smp self test" || fail=1
    # M9/M10: four CPUs came from the MADT, the three APs started, and each
    # announced itself online as a line of its own.
    check_marker "$log" "[ofs-kernel] smp: 4 cpu(s) enumerated, starting 3" || fail=1
    check_marker "$log" "[ofs-kernel] smp: 4 cpu(s) online" || fail=1
    # T5/T6/T7: every application processor measured its TSC against the marker the
    # boot CPU wrote before its SIPI. The marker is written before the SIPI and the
    # AP reads its TSC after the trampoline, so the offset is *behind* by the time
    # the SIPI and the trampoline took: strictly positive (a trampoline is not
    # instantaneous) and small (not a clock at a different origin). A zero offset
    # is what a CPU that never measured anything reports, and it passed here before
    # the sign was asserted -- QEMU synchronises its TSCs, so `0` was plausible.
    offsets=0
    offsets_bad=0
    clock_min=""
    clock_max=""
    while IFS= read -r line; do
        if [[ "$line" =~ timer:\ cpu\ ([1-3])\ offset\ ([0-9]+)\ us\ (behind|ahead),\ clock\ ([0-9]+)\ us\ at\ bring-up ]]; then
            offsets=$((offsets + 1))
            if [[ "${BASH_REMATCH[2]}" -lt 1 || "${BASH_REMATCH[2]}" -gt 200000 || "${BASH_REMATCH[3]}" != "behind" ]]; then
                offsets_bad=$((offsets_bad + 1))
            fi
            # T19: the AP read the clock, and the number is a plausible one. It is
            # not compared with the boot's total -- under TCG the guest's clocks are
            # the host's, and a boot that takes 18 s of host time takes 18 s of guest
            # time too. What must hold is that the three APs, brought up one after
            # another within the same second, read the same clock to within that
            # second: a clock that started at a different origin would not.
            if [[ "${BASH_REMATCH[4]}" -lt 1 ]]; then
                offsets_bad=$((offsets_bad + 1))
            fi
            if [[ -z "$clock_min" || "${BASH_REMATCH[4]}" -lt "$clock_min" ]]; then clock_min=${BASH_REMATCH[4]}; fi
            if [[ -z "$clock_max" || "${BASH_REMATCH[4]}" -gt "$clock_max" ]]; then clock_max=${BASH_REMATCH[4]}; fi
        fi
    done < <(grep -E '^\[ofs-kernel\] timer: cpu [1-3] offset [0-9]+ us (behind|ahead), clock [0-9]+ us at bring-up$' "$log")
    if [[ "$offsets" -eq 3 && "$offsets_bad" -eq 0 && $(( clock_max - clock_min )) -lt 1000000 ]]; then
        echo "  ok   3 application processors measured a TSC offset behind by 1 us..200 ms and read one clock (${clock_min}..${clock_max} us)"
    else
        echo "  FAIL $offsets offset line(s), $offsets_bad implausible, clocks ${clock_min}..${clock_max} us"
        fail=1
    fi
    online_apics=("" "" "" "")
    while IFS= read -r line; do
        if [[ "$line" =~ ^\[ofs-kernel\]\ smp:\ cpu\ ([1-3])\ online,\ apic\ id\ ([0-9]+)$ ]]; then
            online_apics[${BASH_REMATCH[1]}]="${BASH_REMATCH[2]}"
        fi
    done < <(grep -E '^\[ofs-kernel\] smp: cpu [0-9]+ online, apic id [0-9]+$' "$log")
    ap_online=$(grep -cE '^\[ofs-kernel\] smp: cpu [0-9]+ online, apic id [0-9]+$' "$log")
    if [[ "$ap_online" -eq 3 && -n "${online_apics[1]}" && -n "${online_apics[2]}" && -n "${online_apics[3]}" ]]; then
        echo "  ok   3 application processors announced themselves online"
    else
        echo "  FAIL $ap_online application processor online line(s), expected 3 for cpu 1..3"
        fail=1
    fi
    # M11: the trampoline is one page or less below 1 MiB, and the temporary
    # identity map was removed (the kernel's own probe after the unmap had to
    # fault, so this marker is only printed once the page is gone again).
    tramp=$(grep -oE '^\[ofs-kernel\] smp: trampoline [0-9]+ byte\(s\) at 0x[0-9a-f]+, low identity map removed$' "$log" | head -1)
    if [[ "$tramp" =~ trampoline\ ([0-9]+)\ byte\(s\)\ at\ 0x([0-9a-f]+),\ low\ identity\ map\ removed ]]; then
        tramp_bytes=${BASH_REMATCH[1]}
        tramp_addr=$((16#${BASH_REMATCH[2]}))
        if [[ "$tramp_bytes" -gt 0 && "$tramp_bytes" -le 4096 && "$tramp_addr" -lt $((0x100000)) && $((tramp_addr % 4096)) -eq 0 ]]; then
            echo "  ok   trampoline $tramp_bytes bytes below 1 MiB, identity map removed"
        else
            echo "  FAIL trampoline $tramp_bytes bytes at $tramp_addr: not <= 4096 bytes below 1 MiB"
            fail=1
        fi
    else
        echo "  FAIL no valid trampoline marker line"
        fail=1
    fi
    # M1/M2/M12: one block per CPU, %gs pointed at each, one bring-up stack per
    # AP, and one TSS and three IST stacks per CPU.
    per_cpu=$(grep -oE 'smp: per-cpu: [0-9]+ block\(s\), gs base ok, [0-9]+ ap stack\(s\), [0-9]+ tss, [0-9]+ ist set' "$log" | head -1)
    if [[ "$per_cpu" =~ smp:\ per-cpu:\ ([0-9]+)\ block\(s\),\ gs\ base\ ok,\ ([0-9]+)\ ap\ stack\(s\),\ ([0-9]+)\ tss,\ ([0-9]+)\ ist\ set ]]; then
        if [[ "${BASH_REMATCH[1]}" -eq 4 && "${BASH_REMATCH[2]}" -eq 3 && "${BASH_REMATCH[3]}" -eq 4 && "${BASH_REMATCH[4]}" -eq 4 ]]; then
            echo "  ok   per-cpu: 4 blocks, gs base ok, 3 ap stacks, 4 tss, 4 ist"
        else
            echo "  FAIL per-cpu counts ${BASH_REMATCH[1]} blocks, ${BASH_REMATCH[2]} ap stacks, ${BASH_REMATCH[3]} tss, ${BASH_REMATCH[4]} ist"
            fail=1
        fi
    else
        echo "  FAIL no valid per-cpu marker line"
        fail=1
    fi
    # M5/M6/M8: four writers' bytes each arrived exactly as often as sent, and
    # the kernel says the pipe holds the expected total. A missing lock shows up
    # as a wrong count here rather than as a hang.
    # The pid follows the vm test's six: the smp program is created after it, so a
    # test that adds processes moves this number and nothing else.
    # T11/T15/T20: a hundred milliseconds with nothing to run is ten ticks of
    # silence -- the sleep lasted the ten ticks it asked for, none of the three
    # parked CPUs took a timer interrupt, and all three had the timer masked. The
    # count of interrupts is the number this slice exists to make zero.
    idle=$(grep -oE 'timer: [0-9]+ tick\(s\) idle, [0-9]+ of [0-9]+ parked cpu\(s\) took a timer interrupt, [0-9]+ parked with the timer masked' "$log" | head -1)
    if [[ "$idle" =~ timer:\ ([0-9]+)\ tick\(s\)\ idle,\ ([0-9]+)\ of\ ([0-9]+)\ parked\ cpu\(s\)\ took\ a\ timer\ interrupt,\ ([0-9]+)\ parked\ with\ the\ timer\ masked ]]; then
        idle_ticks=${BASH_REMATCH[1]}
        noisy=${BASH_REMATCH[2]}
        parked=${BASH_REMATCH[3]}
        masked=${BASH_REMATCH[4]}
        if [[ "$idle_ticks" -ge 10 && "$noisy" -eq 0 && "$parked" -eq 3 && "$masked" -eq 3 ]]; then
            echo "  ok   $idle_ticks tick(s) idle, $noisy of $parked parked cpu(s) took a timer interrupt, $masked masked"
        else
            echo "  FAIL $idle_ticks tick(s) idle, $noisy of $parked parked cpu(s) took a timer interrupt, $masked masked"
            fail=1
        fi
    else
        echo "  FAIL no valid idle-silence line"
        fail=1
    fi
    # T13's other half: silence is not death. Each parked CPU is reached by an IPI
    # and answers it -- the wake path a masked timer depends on.
    woke=$(grep -oE 'timer: [0-9]+ of [0-9]+ parked cpu\(s\) answered a wake ipi' "$log" | head -1)
    if [[ "$woke" =~ timer:\ ([0-9]+)\ of\ ([0-9]+)\ parked\ cpu\(s\)\ answered\ a\ wake\ ipi ]]; then
        answered=${BASH_REMATCH[1]}
        asked=${BASH_REMATCH[2]}
        if [[ "$answered" -eq 3 && "$asked" -eq 3 ]]; then
            echo "  ok   $answered of $asked parked cpu(s) answered a wake ipi"
        else
            echo "  FAIL $answered of $asked parked cpu(s) answered a wake ipi"
            fail=1
        fi
    else
        echo "  FAIL no valid wake-ipi line"
        fail=1
    fi
    # T2/T11/T13/T17: the wait armed one deadline and one interrupt ended it, while
    # the three CPUs that had nothing to run took none. The number that would be
    # twenty under a periodic tick is zero for them, which is the whole claim of
    # this slice and the reason the old "wall delta equals timer delta" check is
    # gone: it compared a number with itself, then compared two clocks that both
    # counted the same interrupts.
    wall=$(grep -oE 'timer: [0-9]+ tick\(s\) of wall time, [0-9]+ timer interrupt\(s\) on cpu 0, [0-9]+ on [0-9]+ idle cpu\(s\)' "$log" | head -1)
    if [[ "$wall" =~ timer:\ ([0-9]+)\ tick\(s\)\ of\ wall\ time,\ ([0-9]+)\ timer\ interrupt\(s\)\ on\ cpu\ 0,\ ([0-9]+)\ on\ ([0-9]+)\ idle\ cpu\(s\) ]]; then
        wall_ticks=${BASH_REMATCH[1]}
        wall_timer=${BASH_REMATCH[2]}
        idle_timer=${BASH_REMATCH[3]}
        idle_cpus=${BASH_REMATCH[4]}
        if [[ "$wall_ticks" -ge 20 && "$wall_timer" -ge 1 && "$wall_timer" -le 2 && "$idle_timer" -eq 0 && "$idle_cpus" -eq 3 ]]; then
            echo "  ok   $wall_ticks tick(s) of wall time, $wall_timer timer interrupt(s) on cpu 0, $idle_timer on $idle_cpus idle cpu(s)"
        else
            echo "  FAIL $wall_ticks tick(s) of wall time, $wall_timer timer interrupt(s) on cpu 0, $idle_timer on $idle_cpus idle cpu(s)"
            fail=1
        fi
    else
        echo "  FAIL no wall-time-versus-timer line"
        fail=1
    fi
    check_marker "$log" "[ofs-user pid 37] smp: counts 0x11 0x22 0x33 0x44 total 0x00c0 00c0 00c0 00c0 0300" || fail=1
    check_marker "$log" "[ofs-user pid 37] smp: every writer's byte arrived exactly as often as it was sent" || fail=1
    check_marker "$log" "[ofs-kernel] sched: pid 31 exited with status 0" || fail=1
    # Per CPU: contexts, interrupts, timer ticks, preemptions, halts and APIC ID.
    # Every CPU has to show all of them, and each CPU's APIC ID must agree with
    # the one announced at bring-up (M9, M15, M16, M17).
    cpu_lines=()
    while IFS= read -r line; do cpu_lines+=("$line"); done < <(grep -E '^\[ofs-kernel\] smp: cpu [0-9]+ ran [0-9]+ context\(s\), took [0-9]+ interrupt\(s\), timer [0-9]+ tick\(s\), preempted [0-9]+ context\(s\), halted [0-9]+ time\(s\), apic id [0-9]+$' "$log")
    if [[ "${#cpu_lines[@]}" -ne 4 ]]; then
        echo "  FAIL ${#cpu_lines[@]} well-formed per-CPU line(s), expected 4"
        fail=1
    else
        seen_cpu=(0 0 0 0)
        cpu_apic=("" "" "" "")
        cpus_with_context=0
        preempt_total=0
        preempt_cpus=0
        per_cpu_ok=1
        for line in "${cpu_lines[@]}"; do
            if [[ "$line" =~ ^\[ofs-kernel\]\ smp:\ cpu\ ([0-9]+)\ ran\ ([0-9]+)\ context\(s\),\ took\ ([0-9]+)\ interrupt\(s\),\ timer\ ([0-9]+)\ tick\(s\),\ preempted\ ([0-9]+)\ context\(s\),\ halted\ ([0-9]+)\ time\(s\),\ apic\ id\ ([0-9]+)$ ]]; then
                cpu=${BASH_REMATCH[1]}
                contexts=${BASH_REMATCH[2]}
                interrupts=${BASH_REMATCH[3]}
                timer=${BASH_REMATCH[4]}
                preempted=${BASH_REMATCH[5]}
                halted=${BASH_REMATCH[6]}
                apic=${BASH_REMATCH[7]}
                if [[ "$cpu" -ge 0 && "$cpu" -lt 4 ]]; then
                    seen_cpu[$cpu]=$((seen_cpu[$cpu] + 1))
                    cpu_apic[$cpu]="$apic"
                    if [[ "$contexts" -gt 0 ]]; then cpus_with_context=$((cpus_with_context + 1)); fi
                    if [[ "$interrupts" -eq 0 || "$timer" -eq 0 || "$halted" -eq 0 ]]; then per_cpu_ok=0; fi
                    preempt_total=$((preempt_total + preempted))
                    if [[ "$preempted" -gt 0 ]]; then preempt_cpus=$((preempt_cpus + 1)); fi
                else
                    per_cpu_ok=0
                fi
            else
                per_cpu_ok=0
            fi
        done
        if [[ "$per_cpu_ok" -eq 1 && "${seen_cpu[0]}" -eq 1 && "${seen_cpu[1]}" -eq 1 && "${seen_cpu[2]}" -eq 1 && "${seen_cpu[3]}" -eq 1 ]]; then
            echo "  ok   4 well-formed per-CPU lines, each CPU once"
        else
            echo "  FAIL per-CPU lines missing, repeated, or with a zero counter"
            fail=1
        fi
        if [[ "$cpus_with_context" -eq 4 ]]; then
            echo "  ok   all 4 CPUs ran at least one context"
        else
            echo "  FAIL only $cpus_with_context of 4 CPUs ran a context"
            fail=1
        fi
        apic_ok=1
        for cpu in 0 1 2 3; do
            for other in 0 1 2 3; do
                if [[ "$cpu" -lt "$other" && "${cpu_apic[$cpu]}" == "${cpu_apic[$other]}" ]]; then apic_ok=0; fi
            done
        done
        for cpu in 1 2 3; do
            if [[ "${cpu_apic[$cpu]}" != "${online_apics[$cpu]}" ]]; then apic_ok=0; fi
        done
        if [[ "$apic_ok" -eq 1 ]]; then
            echo "  ok   four distinct APIC IDs, APs agree with their online lines"
        else
            echo "  FAIL per-CPU APIC IDs are not distinct or disagree with the online lines"
            fail=1
        fi
        # M15: preemption happened on more than one CPU, and the aggregate line
        # agrees with the per-CPU counts.
        agg=$(grep -oE 'smp: [0-9]+ preemption\(s\) over [0-9]+ cpu\(s\)' "$log" | head -1)
        if [[ "$agg" =~ smp:\ ([0-9]+)\ preemption\(s\)\ over\ ([0-9]+)\ cpu\(s\) ]]; then
            agg_total=${BASH_REMATCH[1]}
            agg_cpus=${BASH_REMATCH[2]}
            if [[ "$agg_total" -eq "$preempt_total" && "$agg_cpus" -eq "$preempt_cpus" && "$preempt_total" -gt 0 && "$preempt_cpus" -ge 2 ]]; then
                echo "  ok   $preempt_total preemption(s) over $preempt_cpus CPU(s)"
            else
                echo "  FAIL preemption totals: aggregate $agg_total/$agg_cpus, per-CPU $preempt_total/$preempt_cpus"
                fail=1
            fi
        else
            echo "  FAIL no aggregate preemption marker"
            fail=1
        fi
    fi
    # M5/M6: the lock was taken and contended. A boot where no other CPU ever
    # met this one proves nothing even if every other line is present.
    locks=$(grep -oE 'smp: [0-9]+ lock take\(s\), [0-9]+ contended' "$log" | head -1)
    if [[ "$locks" =~ smp:\ ([0-9]+)\ lock\ take\(s\),\ ([0-9]+)\ contended ]]; then
        takes=${BASH_REMATCH[1]}
        contended=${BASH_REMATCH[2]}
        if [[ "$takes" -gt 0 && "$contended" -gt 0 ]]; then
            echo "  ok   $takes lock take(s), $contended contended"
        else
            echo "  FAIL lock takes $takes, contended $contended"
            fail=1
        fi
    else
        echo "  FAIL no valid lock take/contended marker"
        fail=1
    fi
    # M7: nested takes counted depth 3 -> 2 -> 1 -> 0 and the last release freed it.
    check_marker "$log" "[ofs-kernel] smp: nested lock depth 3 -> 2 -> 1 -> 0, last release unlocked" || fail=1
    # M5 (the leaked-release side): every interrupt taken from ring 3 found the lock
    # free, and the count is what says the guard was reached. A kernel that leaked a
    # release would have panicked here with the vector and the depth instead of
    # thousands of dispatches later.
    ring3line=$(grep -oE 'smp: [0-9]+ interrupt\(s\) from ring 3 found the kernel lock free on [0-9]+ cpu\(s\)' "$log" | head -1)
    if [[ "$ring3line" =~ smp:\ ([0-9]+)\ interrupt\(s\)\ from\ ring\ 3\ found\ the\ kernel\ lock\ free\ on\ ([0-9]+)\ cpu\(s\) ]]; then
        if [[ "${BASH_REMATCH[1]}" -gt 0 ]]; then
            echo "  ok   ${BASH_REMATCH[1]} interrupt(s) from ring 3 found the kernel lock free on ${BASH_REMATCH[2]} cpu(s)"
        else
            echo "  FAIL no interrupt was ever taken from ring 3: the lock guard proved nothing"
            fail=1
        fi
    else
        echo "  FAIL no valid ring-3 lock-free marker"
        fail=1
    fi
    # M17/T13: one CPU had a deadline in the window and exactly one fired; the
    # other three had nothing to run and, with a one-shot timer and a masked LVT,
    # took no interrupt at all. This said "four of four" while the timer was
    # periodic, and asserting it again would mean asserting that tickless failed.
    tickline=$(grep -oE 'smp: timer\(s\) fired on [0-9]+ of [0-9]+ cpu\(s\) during the tick window, [0-9]+ with no deadline' "$log" | head -1)
    if [[ "$tickline" =~ smp:\ timer\(s\)\ fired\ on\ ([0-9]+)\ of\ ([0-9]+)\ cpu\(s\)\ during\ the\ tick\ window,\ ([0-9]+)\ with\ no\ deadline ]]; then
        timers=${BASH_REMATCH[1]}
        cpus=${BASH_REMATCH[2]}
        quiet=${BASH_REMATCH[3]}
        if [[ "$timers" -eq 1 && "$cpus" -eq 4 && "$quiet" -eq 3 ]]; then
            echo "  ok   $timers of $cpus timers fired during the tick window, $quiet cpu(s) with no deadline stayed silent"
        else
            echo "  FAIL $timers of $cpus timer(s) fired during the tick window, $quiet with no deadline"
            fail=1
        fi
    else
        echo "  FAIL no valid ticks marker"
        fail=1
    fi
    check_marker "$log" "[ofs-kernel] smp self test passed" || fail=1

    # --- resilience: the boot clock, the tty's cost, and the budget --------
    # specs/resilience.md §5 maps each marker to the requirement it proves.
    # R2/R3: the TSC was measured against the PIT's 10 ms window. A rate below
    # 100 MHz would have panicked in the kernel, so a well-formed line is the
    # assertion that the measurement was plausible.
    tsc=$(grep -oE '^\[ofs-kernel\] timer: tsc [0-9]+ cycles per 10 ms$' "$log" | head -1)
    if [[ "$tsc" =~ timer:\ tsc\ ([0-9]+)\ cycles\ per\ 10\ ms ]]; then
        tsc_cycles=${BASH_REMATCH[1]}
        if [[ "$tsc_cycles" -ge 1000000 ]]; then
            echo "  ok   tsc $tsc_cycles cycles per 10 ms ($((tsc_cycles / 10000)) MHz)"
        else
            echo "  FAIL tsc $tsc_cycles cycles per 10 ms is below 100 MHz"
            fail=1
        fi
    else
        echo "  FAIL no valid tsc marker"
        fail=1
    fi
    # R5: both boot numbers exist, are decimal microseconds, and the second covers
    # the first.
    kernel_up=$(grep -oE '^\[ofs-kernel\] boot: kernel up in [0-9]+ us$' "$log" | head -1)
    complete=$(grep -oE '^\[ofs-kernel\] boot: [0-9]+ us to P1 slice complete$' "$log" | head -1)
    if [[ "$kernel_up" =~ boot:\ kernel\ up\ in\ ([0-9]+)\ us ]]; then
        kernel_up_us=${BASH_REMATCH[1]}
    else
        kernel_up_us=""
    fi
    if [[ "$complete" =~ boot:\ ([0-9]+)\ us\ to\ P1 ]]; then
        complete_us=${BASH_REMATCH[1]}
    else
        complete_us=""
    fi
    if [[ -n "$kernel_up_us" && -n "$complete_us" ]]; then
        if [[ "$kernel_up_us" -gt 0 && "$kernel_up_us" -lt "$complete_us" ]]; then
            echo "  ok   boot: ${kernel_up_us} us to kernel up, ${complete_us} us to the last marker"
        else
            echo "  FAIL boot numbers ${kernel_up_us} us and ${complete_us} us are not increasing"
            fail=1
        fi
    else
        echo "  FAIL no valid boot time markers"
        fail=1
    fi
    # R6/R9: the shell test typed its whole script and cost under a second, which is
    # the budget a return to tick pacing (four and a half seconds) cannot meet.
    typed=$(grep -oE '^\[ofs-kernel\] tty: [0-9]+ characters typed in [0-9]+ us$' "$log" | head -1)
    if [[ "$typed" =~ tty:\ ([0-9]+)\ characters\ typed\ in\ ([0-9]+)\ us ]]; then
        typed_count=${BASH_REMATCH[1]}
        typed_us=${BASH_REMATCH[2]}
        if [[ "$typed_count" -eq 108 && "$typed_us" -lt 1000000 ]]; then
            echo "  ok   tty: $typed_count characters typed in $typed_us us (under 1 s)"
        else
            echo "  FAIL tty typed $typed_count characters in $typed_us us (expected 108 in under 1000000)"
            fail=1
        fi
    else
        echo "  FAIL no valid tty cost marker"
        fail=1
    fi
    # R9: the first reader character waited for both readers to block, and the
    # second for the first to be taken.
    check_marker "$log" "[ofs-kernel] tty: 2 reader(s) blocked before the first character" || fail=1
    reader_typed=$(grep -oE '^\[ofs-kernel\] tty: [0-9]+ reader character\(s\) typed in [0-9]+ us$' "$log" | head -1)
    if [[ "$reader_typed" =~ tty:\ ([0-9]+)\ reader\ character\(s\)\ typed ]]; then
        if [[ "${BASH_REMATCH[1]}" -eq 2 ]]; then
            echo "  ok   2 reader characters typed in script order"
        else
            echo "  FAIL ${BASH_REMATCH[1]} reader character(s) typed, expected 2"
            fail=1
        fi
    else
        echo "  FAIL no valid reader cost marker"
        fail=1
    fi

    # --- resilience: the stress run, and what it left behind ---------------
    # specs/resilience.md §3.4 and R11–R13. The loop runs on every boot with the
    # target `build.rs` defaults to, and the four counters are the kernel's own
    # account of the frames, heap, slots and zombies the loop did not take with it.
    # The keystroke script is cleared before the loop instead of counted: nothing in
    # it arms one, so a count of what is left could only read zero (§5.1).
    stress_target=$(grep -oE '^\[ofs-kernel\] stress: target [0-9]+ s$' "$log" | head -1)
    if [[ "$stress_target" =~ stress:\ target\ ([0-9]+)\ s ]]; then
        echo "  ok   stress: target ${BASH_REMATCH[1]} s"
    else
        echo "  FAIL no valid stress target marker"
        fail=1
    fi
    stress_line=$(grep -oE '^\[ofs-user pid [0-9]+\] stress: [0-9]+ iterations, no failure$' "$log" | head -1)
    if [[ "$stress_line" =~ stress:\ ([0-9]+)\ iterations ]]; then
        if [[ "${BASH_REMATCH[1]}" -ge 1 ]]; then
            echo "  ok   stress: ${BASH_REMATCH[1]} iterations, no failure"
        else
            echo "  FAIL the stress loop ran zero iterations"
            fail=1
        fi
    else
        echo "  FAIL no clean stress iteration line"
        fail=1
    fi
    stress_counters=$(grep -oE '^\[ofs-kernel\] stress: frames [0-9]+ -> [0-9]+, heap [0-9]+/[0-9]+ -> [0-9]+/[0-9]+, slots [0-9]+/[0-9]+, zombies [0-9]+/[0-9]+$' "$log" | head -1)
    if [[ -n "$stress_counters" ]]; then
        read -r frames_before frames_after heap_a heap_b heap_c heap_d slots_before slots_after \
            zombies_before zombies_after \
            <<< "$(echo "$stress_counters" | grep -oE '[0-9]+' | tr '\n' ' ')"
        if [[ "$frames_before" -eq "$frames_after" && "$heap_a" -eq "$heap_c" &&
              "$heap_b" -eq "$heap_d" && "$slots_after" -eq 0 &&
              "$zombies_after" -eq 0 ]]; then
            echo "  ok   stress: $frames_after frames free, heap $heap_c/$heap_d, $slots_after slots, $zombies_after zombies"
        else
            echo "  FAIL stress counters differ: $stress_counters"
            fail=1
        fi
    else
        echo "  FAIL no valid stress counter marker"
        fail=1
    fi
    check_marker "$log" "[ofs-kernel] stress self test passed" || fail=1

    # --- storage: specs/block.md, on the disk `scripts/mkdisk.py` wrote -----
    # Every line below is a requirement: B7 (a device named once, with capacity and
    # sector size), T4 (one queue of a size both sides accept), T5 (both numbers read
    # from the device), P1 (the MBR is protective), P2 (the header's own CRC).
    check_marker "$log" "[ofs-kernel] blk: virtio-blk at " || fail=1
    check_marker "$log" "[ofs-kernel] blk: features " || fail=1
    queue_line=$(grep -oE '^\[ofs-kernel\] blk: queue [0-9]+ descriptors, [0-9]+ sectors of [0-9]+ bytes' "$log" | head -1)
    if [[ "$queue_line" =~ queue\ ([0-9]+)\ descriptors,\ ([0-9]+)\ sectors\ of\ ([0-9]+)\ bytes ]]; then
        if [[ "${BASH_REMATCH[1]}" -eq 8 && "${BASH_REMATCH[2]}" -gt 0 && "${BASH_REMATCH[3]}" -eq 512 ]]; then
            echo "  ok   blk: ${BASH_REMATCH[1]} descriptors, ${BASH_REMATCH[2]} sectors of ${BASH_REMATCH[3]} bytes"
        else
            echo "  FAIL blk: unexpected queue size or geometry"
            fail=1
        fi
    else
        echo "  FAIL no virtio-blk geometry marker"
        fail=1
    fi
    check_marker "$log" "[ofs-kernel] gpt: primary header, crc ok" || fail=1
    # P3: the header's own numbers are used, so the line proves the array was read
    # where the header said and not at LBA 2 out of habit.
    table_line=$(grep -oE '^\[ofs-kernel\] gpt: vda has [0-9]+ entries of [0-9]+ bytes at lba [0-9]+, header at 1, [0-9]+ in use$' "$log" | head -1)
    if [[ "$table_line" =~ has\ ([0-9]+)\ entries\ of\ ([0-9]+)\ bytes\ at\ lba\ ([0-9]+),\ header\ at\ 1,\ ([0-9]+)\ in\ use ]]; then
        if [[ "${BASH_REMATCH[1]}" -eq 128 && "${BASH_REMATCH[2]}" -eq 128 && "${BASH_REMATCH[4]}" -ge 1 ]]; then
            echo "  ok   gpt: ${BASH_REMATCH[1]} entries of ${BASH_REMATCH[2]} bytes at lba ${BASH_REMATCH[3]}, ${BASH_REMATCH[4]} in use"
        else
            echo "  FAIL gpt: unexpected entry count, entry size or used entries"
            fail=1
        fi
    else
        echo "  FAIL no gpt table marker"
        fail=1
    fi
    # P7: found by type GUID, and the GUID is printed in the text form the image
    # tool wrote, so the host and the kernel agree about what is on the disk.
    check_marker "$log" "[ofs-kernel] gpt: partition 0 [34..16417] 8 MiB type 6f66732d-6673-7631-0000-000000000001" || fail=1
    check_marker "$log" "[ofs-kernel] gpt: ofsfs on partition 0, 16384 sectors" || fail=1
    # B4: the offset is real. A read that forgot it would return the MBR's zeroes,
    # so four bytes of the filesystem's magic are the proof that it did not. The name
    # is the partition's own -- `vda0`, not `vda` -- because that is the device the
    # filesystem will be handed.
    check_marker "$log" "[ofs-kernel] blk: vda0 block 0 reads 4f465346 (OFSF)" || fail=1
    # B4 again, from the other end: the last sector of the partition is addressable
    # in the partition's numbering, so the extent is the one the table named.
    last_line=$(grep -oE '^\[ofs-kernel\] blk: vda0 sector [0-9]+ is its last, and reads$' "$log" | head -1)
    if [[ "$last_line" =~ vda0\ sector\ ([0-9]+)\ is\ its\ last ]]; then
        if [[ "${BASH_REMATCH[1]}" -eq 16383 ]]; then
            echo "  ok   blk: vda0 sector ${BASH_REMATCH[1]} is its last, and reads"
        else
            echo "  FAIL blk: the partition's last sector is ${BASH_REMATCH[1]}, expected 16383"
            fail=1
        fi
    else
        echo "  FAIL no partition last-sector marker"
        fail=1
    fi
    # And the refusal: a read that starts where the partition ends must be the
    # layer's answer, not the next partition's first sector. Asked for on purpose.
    check_marker "$log" "[ofs-kernel] vda0: a read of 1 sector(s) at 16384 is past the partition's 16384 sectors" || fail=1
    check_marker "$log" "[ofs-kernel] blk: the read past the partition's end was refused" || fail=1
    # §6.1: the hash is asserted against the published vectors before anything trusts
    # it. The 1025-byte case is the one named because it is the first that needs a
    # parent node, which is where a tree mistake shows up first.
    check_marker "$log" "[ofs-kernel] blake3: 1025 bytes -> d00278ae47eb27b34faecf67b4fe263f" || fail=1
    check_marker "$log" "[ofs-kernel] blake3 self test passed" || fail=1
    # F1/F2: both copies verify, and the primary is used because the generations are
    # equal — which also proves the secondary was read, since a mount that stopped at
    # the first good copy could not name the other one's generation at all.
    check_marker "$log" "[ofs-kernel] ofsfs: primary superblock verifies, generation 1" || fail=1
    check_marker "$log" "[ofs-kernel] ofsfs: secondary superblock verifies, generation 1" || fail=1
    check_marker "$log" "[ofs-kernel] ofsfs: using the primary, generation 1 (the secondary says 1)" || fail=1
    # F1: `block_count` is the device's own size, and the mount line names both the
    # block size and the count so that a mount of half a filesystem is visible.
    check_marker "$log" "[ofs-kernel] ofsfs: mounted read-only, 64 KiB blocks, 128 blocks, uuid 0f535953-0001-4000-8000-0f5359530001" || fail=1
    # §7.2: the four trees, walked from the four roots the superblock names, with
    # every node's checksum verified before its bytes were used. The root tree is
    # three levels deep — one root, two internal nodes, three leaves — so these counts
    # are only reachable by a walk that descends, not by one that reads the root and
    # stops. The nine items are five inodes — a directory, three files, one of them
    # sparse, and a subdirectory — and the four dirents that name them.
    check_marker "$log" "[ofs-kernel] ofsfs: tree root: 6 nodes, 9 items (5 inode, 4 dirent)" || fail=1
    check_marker "$log" "[ofs-kernel] ofsfs: tree subvolumes: 1 node, 1 item (1 subvolume)" || fail=1
    check_marker "$log" "[ofs-kernel] ofsfs: tree free space: 1 node, 1 item (1 free run)" || fail=1
    # F10: a root of 0 is an empty tree and not a failure, which the boot has to say
    # out loud — otherwise "the walk passed" could mean "the walk had nothing to do".
    check_marker "$log" "[ofs-kernel] ofsfs: tree pending free: empty" || fail=1
    check_marker "$log" "[ofs-kernel] ofsfs: 4 trees, 8 nodes, 11 items, every node's checksum verified" || fail=1
    # §5: the roots as the superblock carries them, which is the image's layout and not
    # something the walk inferred from what it found.
    check_marker "$log" "[ofs-kernel] ofsfs: a superblock from the primary, generation 1, oldest live 1, roots 2 8 9 0" || fail=1
    # §7.4: the read path, which is the other half of the mount. Four questions with an
    # answer — a file's bytes, a directory's names in the tree's order, an empty
    # directory, a sparse file and its hole — and four whose answer is a refusal, asked
    # on purpose; the answered ones print six lines, because a file's metadata and its
    # bytes are two facts about one read. A mount that walked four trees and could not read a file would be a
    # mount of something this kernel cannot use.
    check_marker "$log" "[ofs-kernel] ofsfs: /hello.txt: inode 2, a regular file, 18 bytes, 1 extent" || fail=1
    check_marker "$log" "[ofs-kernel] ofsfs: /hello.txt reads \"Hello from OFSFS.\n\"" || fail=1
    # The names are in the tree's order, which is the hash's and not the alphabet's:
    # `fnv1a64` is stored little-endian and keys compare as bytes, so the low byte
    # decides first. A boot that printed them sorted would print an order it invented.
    check_marker "$log" "[ofs-kernel] ofsfs: /: inode 1, a directory of 4 names, in key order: \"readme.txt\", \"hello.txt\", \"docs\", \"sparse.bin\"" || fail=1
    check_marker "$log" "[ofs-kernel] ofsfs: /docs: inode 4, a directory of 0 names" || fail=1
    check_marker "$log" "[ofs-kernel] ofsfs: /sparse.bin: inode 5, a regular file, 65539 bytes, 2 extents and 1 hole" || fail=1
    # F19: the hole reads as zeroes, and the line prints the bytes on both sides of it
    # as well — a read that skipped the hole would print a shorter file, and one that
    # read block 15 instead of the hole would print its neighbour's bytes.
    check_marker "$log" "[ofs-kernel] ofsfs: /sparse.bin: bytes 0..3 are 4f4653, bytes 65536..65539 are 000000, and those 3 are the hole" || fail=1
    check_marker "$log" "[ofs-kernel] ofsfs: /nope.txt: no entry named \"nope.txt\" in inode 1" || fail=1
    check_marker "$log" "[ofs-kernel] ofsfs: /hello.txt/x: inode 2 is a regular file, and a path needs a directory here" || fail=1
    # F18: `..` is refused rather than guessed. A wrong `..` is a wrong file, and this
    # version has no parent pointer to be right about.
    check_marker "$log" "[ofs-kernel] ofsfs: /..: \"..\" is not resolved in this version, and a guess would be a wrong file" || fail=1
    check_marker "$log" "[ofs-kernel] ofsfs: /docs: inode 4 is a directory, and only a regular file has bytes to read" || fail=1
    # The probes are timed, and the number is the point: they run after the budget line
    # because ten questions are a test and not a boot, and a boundary that moved without
    # a number beside it would be a boundary that hid its cost. Matched by its text and
    # not its value, because the value is what the machine did that run.
    # §10: the limitation the whole-file read has, and the shape that removes it. A window
    # costs `length` bytes of buffer, not `size`, and it still refuses what the whole read
    # refuses -- the checks are the same checks, only the copying is narrower.
    check_marker "$log" "[ofs-kernel] ofsfs: /hello.txt bytes 6..11 are \"from \", /sparse.bin bytes 65536..65539 are 000000, and a window at 100 of an 18-byte file is 0 bytes" || fail=1
    # §10's missing interface, now present: a handle keeps the offset, so the second read
    # starts where the first stopped without the caller naming a position.
    check_marker "$log" "[ofs-kernel] ofsfs: opened /hello.txt, 18 bytes, offset 0" || fail=1
    check_marker "$log" "[ofs-kernel] ofsfs: three reads took 18 bytes and the offset is 18, a read at the end returned 0 and did not refuse" || fail=1
    # specs/ramfs.md F23: the disk filesystem is reachable from the namespace a program
    # uses, through the same `open` and `read` the syscalls call -- and the offset lives in
    # the handle, so the second read continues where the first stopped.
    check_marker "$log" "[ofs-kernel] ofsfs: /disk/hello.txt opened as handle 1 and read 7 bytes: \"Hello f\", then \"rom O\" from the same handle" || fail=1
    # specs/syscall-ofs.md F24/F25: the two calls a program uses for the acceptance line's
    # "instant snapshot and rollback". They are asked through the same functions the syscalls
    # call, and the id is read back from the record rather than computed -- the first version
    # answered 2 for a record that says 1, which is an id nothing can find again.
    # The two id lines are matched by shape and not by value: an id is the generation the
    # snapshot's record carries, and that number moves with however many commits the boot
    # made before the call -- pinning it here asserted the sequence rather than the rule,
    # and the sequence changed the moment the mount learned to carry its own generation.
    if ! grep -qE "^\[ofs-kernel\] ofsfs: snap_create made a snapshot, id [0-9]+$" "$log"; then
        echo "  FAIL ofsfs: snap_create made a snapshot, id N"
        fail=1
    else
        echo "  ok   ofsfs: snap_create made a snapshot, id N"
    fi
    check_marker "$log" "[ofs-kernel] ofsfs: snap_create of the same name is refused with 17" || fail=1
    if ! grep -qE "^\[ofs-kernel\] ofsfs: snap_activate rolled back to id [0-9]+$" "$log"; then
        echo "  FAIL ofsfs: snap_activate rolled back to id N"
        fail=1
    else
        echo "  ok   ofsfs: snap_activate rolled back to id N"
    fi
    check_marker "$log" "[ofs-kernel] ofsfs: snap_activate of an unknown id is refused with 2" || fail=1
    # specs/pkg-ofs.md §8.1: the kernel reads the package the host wrote, and both sides
    # have to print the same four numbers. A reader that disagreed with the writer would
    # install somebody else's bytes under a valid name, and no test of either alone sees it.
    check_marker "$log" "[ofs-kernel] pkg: the vector is 770 bytes, metadata at 64 (256), manifest at 320 (207), payload at 527 (98)" || fail=1
    # §8.2: each field damaged once, and each refusal named. A vector that is always correct
    # exercises none of the checks, which is why these five lines exist beside it.
    check_marker "$log" "[ofs-kernel] pkg: magic: its magic is 584653504b470000, not a package" || fail=1
    check_marker "$log" "[ofs-kernel] pkg: version: format 2.0, and this kernel reads 1.0" || fail=1
    check_marker "$log" "[ofs-kernel] pkg: header length: a header of 65 bytes, and this kernel reads 64" || fail=1
    check_marker "$log" "[ofs-kernel] pkg: total: it claims 1023 bytes and has 770" || fail=1
    check_marker "$log" "[ofs-kernel] pkg: manifest offset: the manifest is at 65344 for 207 bytes, past the file's 770" || fail=1
    # §5: the payload walked the way an install walks it. The first reader took a varint for
    # `file_count` where the format says `u32`, and the boot said `the payload ends inside a
    # record` -- the writer was right, which is the direction a cross-implementation vector
    # is for.
    check_marker "$log" "[ofs-kernel] pkg: the payload's hello.txt is 21 bytes: \"Hello from a package.\"" || fail=1
    # specs/pkg-ofs.md §8.3 and the acceptance line's "install, reboot, still present": the
    # payload is written through the commit path, and then read back through the read path.
    check_marker "$log" "[ofs-kernel] pkg: installed 3 files in one generation, at generation 9, 0 object(s) were already there" || fail=1
    # §3.1: the profile is the generation's manifest, written in the same transaction as the
    # objects it names, and read back by name through the read path.
    check_marker "$log" "[ofs-kernel] pkg: /system/store/profile-9 is 135 bytes of manifest" || fail=1
    # §4.4: a rollback needs the previous generation's package set, and the cheapest honest way
    # to say "the same packages" is the array's bytes verbatim -- re-encoding could differ in
    # key order, and canonical form is the one thing the profile may not differ in.
    check_marker "$log" "[ofs-kernel] pkg: its packages array is 78 bytes" || fail=1
    # The cross-implementation check this format owed: the host's `mkpkg.py` builds the same
    # canonical map for the same inputs, and the two hash to the same eight bytes.
    check_marker "$log" "[ofs-kernel] pkg: its bytes hash to 9291f8d75e931c42" || fail=1
    # docs/05-PACKAGES.md §2 and specs/sandbox.md §3: the app view exists, and its capability
    # list is readable -- a list nobody can find is a list that will not be enforced.
    check_marker "$log" "[ofs-kernel] pkg: the app view for com.example.hello is in inode 12, 178 bytes of capabilities" || fail=1
    check_marker "$log" "[ofs-kernel] pkg: /apps/com.example.hello/caps reads 178 bytes" || fail=1
    check_marker "$log" "[ofs-kernel] pkg: the state directory for com.example.hello is inode 16" || fail=1
    # The whole chain, with nobody handing a capability list over: the process is marked as the
    # application, `app_caps` reads that application's caps from the disk, and the object opens.
    # Then the mark is cleared and the same open is refused -- the property that makes the check
    # worth having. `specs/sandbox.md` §2 matches *resolved* paths, which is why the default set
    # needs `cap.fs.read:/system/**` to let an application read its own objects.
    check_marker "$log" "[ofs-kernel] sandbox: an application opens its own object with its own caps" || fail=1
    check_marker "$log" "[ofs-kernel] sandbox: the same file is refused once the app mark is cleared, with 13" || fail=1
    # specs/linux-abi.md §3: two number tables, one set of calls. A Linux-numbered `getpid` is
    # undefined in this kernel's table and answered in Linux's, and a number neither has is
    # refused with `ENOSYS` and said once per process.
    check_marker "$log" "[ofs-kernel] linux: a stat of 1024 bytes is 1024 bytes, mode 0x00000000000081a4, and a kernel path is refused with 7" || fail=1
    # specs/linux-abi.md §8 rule 3: `clone` rejects unknown flag bits rather than approximating
    # them. CLONE_VM promises a shared address space and a named stack promises a new one, and
    # neither is a promise this kernel can keep, so both are EINVAL and the boot says so.
    check_marker "$log" "[ofs-kernel] linux: 42 calls are translated, and the rest answer ENOSYS" || fail=1
    # specs/linux-abi.md §2 rule 3: this kernel's error numbers are not Linux's. Every native
    # error has a translated row, an error with no row is loud and answers EIO, and a success
    # value is left alone.
    check_marker "$log" "[ofs-kernel] linux: 20 native errors map to Linux numbers, an unknown one answers 5, and a success value is untouched" || fail=1
    check_marker "$log" "[ofs-kernel] linux: native error 99 has no Linux row; answering EIO" || fail=1
    # The probes above and below call the arms directly, so they see this kernel's numbers;
    # these four go through the dispatcher as a LINUX process does and must see Linux's.
    check_marker "$log" "[ofs-kernel] linux: through the table a bad close answers 9, dup 9, dup2 9, an unknown fcntl command 22, a readv of no vectors 22 and a readv list in kernel memory 14" || fail=1
    # specs/signals.md §6: kill and tgkill refuse what they cannot name -- a pid of zero, a
    # signal above 64, a dead pid, a tgid/tid pair that owns nothing -- and rt_sigaction
    # refuses SIGKILL, SIGSTOP, a wrong sigsetsize, an unknown flag and an unwritable oldact.
    check_marker "$log" "[ofs-kernel] linux: kill and signals through the table answer 22, 3, 22, 3, 22, 22, 22, 14, 22 and 22" || fail=1
    # specs/linux-abi.md §3.5: the identity calls answer zero, the same as root in a namespace.
    check_marker "$log" "[ofs-kernel] linux: uid, gid, euid, egid and sched_yield answer 0, 0, 0, 0 and 0" || fail=1
    check_marker "$log" "[ofs-kernel] linux: getppid says 0, clone of CLONE_VM is refused with 11 and a named stack with 11" || fail=1
    # specs/linux-abi.md §2 rule 4: sysname is Linux so software that parses it works, and the
    # release says OFS so a diagnostic does not pretend to be a distribution kernel.
    check_marker "$log" "[ofs-kernel] linux: uname says sysname \"Linux\", nodename \"ofs\", release \"1.0.0-ofs\", version \"#1 OFS operating system from scratch\"" || fail=1
    # … and the negative half: a buffer in kernel memory is refused, which is what a syscall
    # that writes to a user pointer owes every caller.
    check_marker "$log" "[ofs-kernel] linux: uname on a kernel pointer is refused with 7" || fail=1
    # specs/linux-abi.md §3, the startup group: `brk` answers where the heap is, answers the same
    # when asked again, and leaves the break alone when it cannot serve the request. Growth needs
    # an address space, and the boot's own context has none -- that is measured, not assumed.
    check_marker "$log" "[ofs-kernel] linux: brk says 0x0000000000600000 twice (0x0000000000600000) and a request below it answers 0x0000000000600000" || fail=1
    # specs/linux-abi.md §3: the rest of the startup group, asked the way `_start` asks. The tid is
    # the caller's, the robust list takes the one length this ABI defines and refuses others, and
    # `arch_prctl` refuses a code it does not implement instead of guessing.
    check_marker "$log" "[ofs-kernel] linux: startup group says tid 0, robust-list 0 for 24 bytes and 11 for 16, and arch_prctl of an unknown code 11" || fail=1
    # specs/linux-abi.md §4: the layout *is* the ABI. `st_size` sits at 48 and `st_mode` at 24 in
    # x86_64 Linux's `struct stat`, and a field in the wrong place is a wrong program -- so the
    # probe reads the numbers back through those offsets and not through the builder's own idea
    # of them.
    check_marker "$log" "[ofs-kernel] linux: number 39 is 18446744073709551600 in this kernel's table and 0 when it is Linux's getpid" || fail=1
    check_marker "$log" "[ofs-kernel] linux: pid 0 asked for an unimplemented call (334), which this kernel does not implement" || fail=1
    check_marker "$log" "[ofs-kernel] linux: number 334 is refused with 38" || fail=1
    # specs/signals.md §10: the user-mode half, run as a Linux-personality process. The
    # harness asserts all seven process outcomes and panics before this line otherwise.
    check_marker "$log" "[ofs-kernel] linux: user-mode self test passed: 7 processes ended as expected" || fail=1
    # specs/sandbox.md §2: the matcher that will enforce those capabilities, asked the two
    # questions a text prefix match gets wrong.
    check_marker "$log" "[ofs-kernel] sandbox: 6 capability questions answered as specified" || fail=1
    # specs/sandbox.md §4: the one enforcement point this slice has, asked both ways -- a caller
    # with no capability is refused with EACCES, and the same caller with the capability it
    # needs reads the file. A check that only ever says yes is not a check.
    check_marker "$log" "[ofs-kernel] sandbox: a caller with no capability is refused with 13" || fail=1
    # §4.4 at the package level: the new generation's package set is the previous one's,
    # copied byte for byte, and nothing is deleted.
    check_marker "$log" "[ofs-kernel] pkg: rolled back to generation 10, carrying 78 bytes of package set" || fail=1
    # The store is a directory, and the objects live inside it — `specs/generations.md` §2's
    # `/system/store/` as far as a flat-namespace filesystem can get, with the path resolving
    # through the directory the writer created.
    check_marker "$log" "[ofs-kernel] pkg: /system/store/obj-efb4b67d6da198caee12da63663df078 reads \"Hello from a package.\" after the install" || fail=1
    check_marker "$log" "[ofs-kernel] pkg: nothing to write, 2 object(s) were already there" || fail=1
    check_marker "$log" "[ofs-kernel] pkg: signed: flags 1, and this kernel does not verify signatures yet" || fail=1
    if ! grep -qE "^\[ofs-kernel\] ofsfs: the read path asked its questions in [0-9]+ us$" "$log"; then
        echo "  FAIL ofsfs: the read path asked its questions in N us"
        fail=1
    else
        echo "  ok   ofsfs: the read path asked its questions in N us"
    fi
    # §8.1: the allocator, after the read path, and for the same reason and the same
    # place -- outside the budget. The four allocations are a sequence, not four
    # independent facts: 112 blocks, then 111, then 106 in one run, then a request for
    # 107 refused with 106 still free, then the rest handed out and the list empty. A
    # line that printed the same total twice would pass four assertions about nothing.
    check_marker "$log" "[ofs-kernel] ofsfs: free space: 112 blocks in 1 run, the first at 16" || fail=1
    check_marker "$log" "[ofs-kernel] ofsfs: pending free: 0 blocks in 0 runs, so nothing waits for a snapshot" || fail=1
    check_marker "$log" "[ofs-kernel] ofsfs: the allocator handed out block 16, and 111 blocks remain" || fail=1
    check_marker "$log" "[ofs-kernel] ofsfs: the allocator handed out blocks 17..22, and 106 blocks remain in 1 run" || fail=1
    # First-fit has to refuse a request no single run can satisfy, and has to refuse it
    # without taking a piece: the line that follows proves the free space is unchanged.
    check_marker "$log" "[ofs-kernel] ofsfs: a 107-block request is refused, and 106 blocks are free" || fail=1
    check_marker "$log" "[ofs-kernel] ofsfs: the allocator handed out blocks 22..128, and the free space is empty" || fail=1
    if ! grep -qE "^\[ofs-kernel\] ofsfs: the allocator asked its questions in [0-9]+ us$" "$log"; then
        echo "  FAIL ofsfs: the allocator asked its questions in N us"
        fail=1
    else
        echo "  ok   ofsfs: the allocator asked its questions in N us"
    fi
    # §7, the other direction: the writer's first block. A leaf of two extents in the
    # free format is 128 bytes with one checksum, and `scripts/mkdisk.py` computes the
    # same sixteen bytes from its own code. While the kernel is the only thing that can
    # read what it writes, two implementations agreeing is the only evidence available.
    check_marker "$log" "[ofs-kernel] ofsfs: write leaf of 2 items is 128 bytes, checksum 16875adba41edd5e" || fail=1
    # F15 and F11: one snapshot, one commit. Two blocks are written -- the subvolume leaf
    # and the free-space leaf -- and then both superblock copies say generation 2. The
    # second mount is the proof: a commit that only touched a cache would leave the medium
    # at generation 1, and a mount reads the medium.
    # F8/F9/F15: a file is written by the kernel -- one data block, its extent leaf, the
    # root tree rebuilt, and the free-space leaf -- and then read back through the read
    # path after a second mount. The counts are the evidence that it is a real file: six
    # inodes and five dirents, one more of each than the image shipped with.
    check_marker "$log" "[ofs-kernel] ofsfs: write: generation 2 committed, 2 block(s) written" || fail=1
    check_marker "$log" "[ofs-kernel] ofsfs: write: generation 3 committed, 5 block(s) written" || fail=1
    check_marker "$log" "[ofs-kernel] ofsfs: the file committed" || fail=1
    check_marker "$log" "[ofs-kernel] ofsfs: /written.txt: no entry named \"written.txt\" in inode 1" || fail=1
    check_marker "$log" "[ofs-kernel] ofsfs: write: rolled back to \"snap1\", root 2, generation 1" || fail=1
    check_marker "$log" "[ofs-kernel] ofsfs: write: generation 4 committed, 3 block(s) written" || fail=1
    # F13: what the file's commit replaced is not free -- it is pending, keyed by the
    # generation that freed it, and it stays there while a snapshot older than that
    # generation is alive. On this image `oldest_live` is 1, so nothing is released and the
    # second mount counts three pending runs.
    check_marker "$log" "[ofs-kernel] ofsfs: write: 6 blocks are pending from generation 3, and the oldest live generation is 1" || fail=1
    check_marker "$log" "[ofs-kernel] ofsfs: write: 2 blocks are pending from generation 4, and the oldest live generation is 1" || fail=1
    check_marker "$log" "[ofs-kernel] ofsfs: tree pending free: 1 node, 3 items (3 free run)" || fail=1
    check_marker "$log" "[ofs-kernel] ofsfs: mounting again, to see what the medium says" || fail=1
    check_marker "$log" "[ofs-kernel] ofsfs: using the primary, generation 4 (the secondary says 4)" || fail=1
    check_marker "$log" "[ofs-kernel] ofsfs: tree subvolumes: 1 node, 2 items (2 subvolume)" || fail=1
    # Three nodes after the commit, not eight: the rebuild packs the eleven items into one
    # leaf, so the three-level tree the image shipped with becomes one node. Legal, and
    # cheaper than the eight it replaced -- a rebuild of a whole tree collapses what the
    # image built deep on purpose.
    check_marker "$log" "[ofs-kernel] ofsfs: tree root: 6 nodes, 9 items (5 inode, 4 dirent)" || fail=1
    if ! grep -qE "^\[ofs-kernel\] ofsfs: three commits took [0-9]+ us, and the third undid the second$" "$log"; then
        echo "  FAIL ofsfs: three commits took N us, and the third undid the second"
        fail=1
    else
        echo "  ok   ofsfs: three commits took N us, and the third undid the second"
    fi
    check_marker "$log" "[ofs-kernel] storage self test passed" || fail=1
    # B5: a write is not a commit and a flush is, so the write path is exercised in
    # both steps and the bytes are read back instead of trusted. It runs after the
    # budget line, because a flush waits for the host's disk and that wait is not
    # the kernel's boot time (`specs/block.md` §7).
    check_marker "$log" "[ofs-kernel] blk: sector 32 written, flushed and read back, " || fail=1
    check_marker "$log" "[ofs-kernel] storage write test passed" || fail=1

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
