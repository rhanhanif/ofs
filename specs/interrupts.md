# Interrupts, timers and the local APIC

Status: normative for phase P1. This document is the contract the kernel's
interrupt path is written against, and what the boot test asserts.

## 1. Scope

Covers the path from "interrupts are off and the 8259s are in an unknown state"
to "a periodic timer interrupt increments a counter the scheduler can use".

Out of scope for now: the IO APIC (no device interrupts yet), SMP bring-up (only
the boot processor is started), MSI/MSI-X, and the PIT as a running timebase.

## 2. Why this exists

Phase P0/P1 proved the kernel can handle a fault and return. That is not the
same as handling *asynchronous* interrupts: every fault so far happened at a
known place, with the CPU already interrupted by an instruction it had just
executed. Preemption needs a source of interrupts that the kernel does not
control, and a clock. This slice provides both and is the prerequisite for the
scheduler in P1.

## 3. Requirements

### 3.1 Legacy 8259 PICs

R1. The kernel MUST take control of the 8259 pair before enabling interrupts.

R2. Both PICs MUST be remapped so that no IRQ can arrive on a vector that the
exception table treats as a CPU exception. Vectors `0x20..0x2F` are reserved for
this purpose and MUST NOT be used for anything else while the PICs exist.

R3. All 16 IRQ lines MUST be masked. A masked PIC cannot deliver an interrupt,
so the only possible arrival is a spurious IRQ7/IRQ15, which lands on an unused
vector and is reported rather than silently mis-dispatched.

R4. The PIC MUST NOT be relied on for timekeeping once the local APIC timer is
running. Two timebases drift against each other and there is no benefit.

### 3.2 APIC discovery

R5. The local APIC MUST be located through the ACPI MADT (signature `APIC`),
found via the RSDP in the boot info block. A hard-coded `0xFEE0_0000` is not
acceptable: firmware is allowed to relocate it and the MSR is the authority.

R6. The RSDP checksum, and the checksum of every described table used, MUST be
verified. An unverified ACPI table is attacker-controlled data in the boot path.

R7. Both the RSDP revision 0 path (RSDT, 32-bit entries) and the revision 2+
path (XSDT, 64-bit entries) MUST be supported. Firmware that sets revision 2 and
leaves the XSDT address zero MUST fall back to the RSDT.

R8. CPUID leaf 1 `EDX[9]` (APIC present) MUST be checked before touching any
APIC register. A machine without an APIC MUST fail loudly with the reason, not
by faulting on an unmapped MMIO page.

R9. The APIC MMIO window MUST be mapped before first access, even though it lies
above the direct map's guaranteed floor (the guaranteed region is the first
4 GiB, and the default APIC base is at 4.17 GiB). The mapping MUST go through
the kernel's own direct map, not a second alias.

### 3.3 Local APIC

R10. The local APIC MUST be enabled through `IA32_APIC_BASE` (MSR `0x1B`), with
the global enable bit set. The base address MUST be read back and compared with
the MADT value; a disagreement is a bug worth reporting.

R11. The spurious-interrupt vector register MUST be programmed with a valid
vector and bit 8 (APIC software enable) set, and the task priority register MUST
be zero, so that no interrupt is held off by priority.

R12. Interrupts MUST NOT be enabled globally (`RFLAGS.IF`) until the APIC, the
timer and the IDT entries they will use are all in place.

### 3.4 Timer

R13. The local APIC timer MUST be calibrated against the PIT, because the PIT
frequency is a documented constant (1.193182 MHz) and the APIC bus frequency is
not.

R14. The PIT MUST be used in one-shot polling mode on channel 2 for calibration
and MUST NOT be left generating interrupts.

R15. The tick rate MUST be 100 Hz (10 ms), sufficient for scheduling and
encoding the tick count in human-scale units without a division on every read.

R16. The timer MUST run in periodic mode after calibration, so that the kernel
does not have to reprogram it every tick.

R17. The tick counter MUST be monotonic and MUST NOT go backwards, and it MUST
be readable without disabling interrupts.

R18. The measured calibration MUST be checked against a plausible lower bound
before it is used. A measurement of a few counts means the PIT expired before the
timer started, and a timer built from that number would still tick — at a rate
wrong by orders of magnitude, with every later timeout wrong with it.

R19. A mask that stops interrupts MUST actually stop them. The self test checks
that the tick counter does not move while interrupts are disabled, because an
interrupt path that ignores `RFLAGS.IF` would otherwise be invisible.

## 4. Design

```
vector layout (IDT, 256 entries)

0x00..0x1F   CPU exceptions            (already present)
0x20..0x2F   reserved for the 8259s    (never used, PICs are masked)
0x40..0x4F   hardware IRQs from the APIC (16 slots, one used: the timer)
0xFF         catch-all for everything else
```

The 8259s are remapped to `0x20..0x2F` first, in the canonical ICW1–ICW4
sequence, and masked immediately afterwards. That keeps a spurious IRQ off the
exception vectors even on firmware that leaves the PICs programmed from a
previous boot.

The APIC timer vector is `0x40`. The calibration:

1. program the PIT channel 2 for a 10 ms one-shot (`count = 11932`) and start it;
2. start the APIC timer as a one-shot with the largest possible count;
3. poll the PIT channel 2 output bit until it goes high;
4. read the APIC timer's current count: `elapsed = start - current` is the
   number of APIC cycles in 10 ms;
5. program the APIC timer as periodic with `count = elapsed`, i.e. 10 ms.

The APIC timer divide configuration is set to 16 before calibrating and is not
changed afterwards, so the calibrated count stays valid.

## 5. Verification

`scripts/test-boot*.sh` assert, on every boot path:

| Marker | Proves |
|---|---|
| `pic: remapped and masked` | R1, R2, R3 |
| `acpi: rsdp ok` | R6 |
| `acpi: madt lapic` | R5, R7 |
| `apic: enabled at` | R8, R9, R10, R11 |
| `timer: calibrated` | R13, R14 |
| `timer: 100 Hz periodic` | R15, R16 |
| `interrupts: enabled` | R12 |
| `timer self test: N ticks` | the interrupt actually fires and returns |
| `timer: rate` | R18 |
| `timer self test passed` | R17, R19 |

A machine that cannot satisfy these MUST stop with a message naming the missing
capability, and the boot test MUST fail: a kernel that boots with interrupts
off is not the same kernel.
