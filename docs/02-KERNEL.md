# 02 — Kernel, Filesystem and Init

This document covers the path from power-on to a running desktop. Everything
here is OFS Core.

## 1. Bootloader: `ofs-boot`

### 1.1 UEFI path (primary)

A self-contained **PE32+** EFI application written in Rust `no_std` plus an
assembly entry point. No GRUB, no systemd-boot.

1. Collect the full `EFI_MEMORY_DESCRIPTOR` map into memory that will not be
   overwritten.
2. Open `EFI_GRAPHICS_OUTPUT_PROTOCOL` and record the linear framebuffer. This
   is what lets *any* GPU display output before a native driver exists.
3. Read the GPT, locate the `OFS-Root` and `OFS-Boot` partitions by type GUID.
4. Parse `ofsfs` (read-only) or FAT32 to load `/boot/kernel.elf`.
5. Verify the kernel signature (Ed25519) unless Developer Mode is enabled.
6. Build the boot info block (memory map, framebuffer, ACPI RSDP, SMBIOS,
   command line), see [`specs/boot-protocol.md`](../specs/boot-protocol.md).
7. `ExitBootServices`, disable interrupts, set a temporary CR3 and jump to the
   kernel entry in long mode with a fresh stack.

### 1.2 Legacy BIOS path

```
MBR (446 bytes of assembly)
  └─ loads a 64 KiB stage2 from the reserved first 1 MiB (GPT BIOS-boot partition)
       └─ stage2 (Rust no_std):
            - int 13h extended read (LBA48)
            - E820 memory map
            - VBE: linear framebuffer 1024x768x32 (VGA text fallback)
            - enable A20, load GDT, enter protected mode
            - load kernel from OFSFS or FAT32
            - build identity + higher-half page tables
            - enter long mode, jump to kernel entry
```

Acceptance: boots in QEMU with SeaBIOS **and** on a real old laptop.

## 2. Kernel: `ofs-kernel`

Hybrid design: monolithic for hot paths (mm, sched, vfs, block and input
drivers), microkernel-style for risky drivers (GPU, USB, network run as
userspace servers).

### 2.1 CPU foundation

| Subsystem | Content |
|---|---|
| Entry | `_start` asm: stack, early GDT/IDT, CR0/CR4 (PAE, SMEP, SMAP, NX), CR3, SSE |
| Paging | 4-level, higher-half split, HHDM direct map, KASLR, guard pages, stack canaries |
| Interrupts | 8259 → APIC (IOAPIC + LAPIC), MSI/MSI-X, per-CPU IDT |
| Timers | TSC calibrated against HPET, LAPIC timer, tickless idle |
| SMP | ACPI MADT, AP trampoline, per-CPU data, spinlocks plus RCU-lite |
| Syscalls | `SYSCALL`/`SYSRET`, per-personality tables, `swapgs`, strict pointer validation |

#### 2.1.1 What the bring-up slice already does

The table above is the target. Today the kernel has, in its own code:

- `_start`: `cli`, stack already set by the loader, boot info pointer in `%rdi`;
- a GDT with ring 0/ring 3 code and data, plus a TSS carrying three IST stacks
  (double fault, NMI, machine check);
- an IDT with a stub for every vector: faults that carry an error code and
  faults that do not are normalised to one frame layout, all general purpose
  registers are saved, and the Rust handler can either panic with a full dump or
  return through `iretq`;
- page tables built by the kernel itself: a temporary identity map for the image
  and the loader's data, plus a direct map of RAM at `0xFFFF_8000_0000_0000`,
  with `NX` and `CR0.WP` enabled;
- a bitmap physical frame allocator covering up to 8 GiB, safe against double
  free, feeding frames through the direct map;
- a text console on the boot framebuffer, mirrored to serial, with a font stored
  as an editable 5x7 grid.

The layout and its invariants are normative in
[`specs/address-space.md`](../specs/address-space.md). The buddy allocator, the
heap, demand paging and the per-process VMA tree are P1 work and replace these
pieces without changing that layout.

### 2.2 Memory management

- Physical allocator: buddy plus per-CPU page cache.
- Virtual memory: per-process VMA tree; `mmap`, `munmap`, `mprotect`, `mremap`.
- Demand paging and COW `fork` (also used by snapshots and sandboxes).
- Typed slab allocator; Rust `Box`/`Vec` via `GlobalAlloc`.
- `madvise` subset, 2 MiB huge pages, memory pressure reclaim, in-memory
  compression (zram-like) — necessary for 2 GB machines.
- Accounting per *resource domain* (replacement for cgroups): RAM, CPU and IO
  limits per application.

### 2.3 Scheduler

- One runqueue per CPU with work stealing.
- Classes: `idle`, `normal` (EEVDF-lite), `realtime` (FIFO/RR, reserved for
  audio and the compositor).
- Nice levels −20..19 plus `cpu.weight` per resource domain.
- Latency: preemption points inside the kernel; no long-held locks on syscall
  paths.

### 2.4 IPC and capabilities

- **Ports** (endpoints) with message queues; handles (fd, memory, port) can be
  transferred between processes.
- Zero-copy shared memory (`shm_create`, `shm_map`).
- Every resource access requires a capability such as
  `cap.fs.read:/apps/x`, `cap.net.out`, `cap.input.global`, `cap.camera`.
- Futex-compatible wait/wake because glibc and ART require it.

### 2.5 VFS

| Filesystem | Target status | Why |
|---|---|---|
| `ofsfs` | native, read-write, snapshots | system filesystem |
| `ext4` | read (P3), write (P5) | dual-boot and reading Linux disks |
| `FAT32` | read-write | ESP, USB sticks |
| `exFAT` | read (P6) | large removable media |
| `iso9660` | read | installer and live media |
| `tmpfs`, `procfs`, `sysfs`, `devfs` | native | Linux ABI requirements |

### 2.6 Driver priority

| Phase | Drivers | Purpose |
|---|---|---|
| P1 | GOP/VBE framebuffer, PS/2 keyboard, 16550 serial | shell |
| P2 | PCI/PCIe, ACPI, AHCI, virtio-blk/net/gpu | QEMU plus real laptops |
| P3 | xHCI, USB HID, NVMe, RTC | real input and storage |
| P4 | Intel i915 (KMS subset), AMD amdgpu (KMS subset), HDA audio | old GPUs |
| P5 | e1000e/rtl8168, WiFi (subset), thermal and battery | mobility |
| P6+ | additional userspace drivers as needed | long term |

GPU drivers are the heaviest part of the project. The staged strategy is in
[`04-GRAPHICS.md`](04-GRAPHICS.md) §1: a dumb-buffer path that works on every
GPU comes first, acceleration later.

### 2.7 Networking

- The TCP/IP stack lives in **userspace** (`ofs-netd`); NIC drivers are
  userspace servers. Network bugs must not panic the kernel.
- The kernel provides the Linux socket ABI and forwards to `ofs-netd` over a
  shared ring.
- IPv4/IPv6, TCP, UDP, DHCP, DNS; TLS in the C library, not the kernel.

## 3. OFSFS — copy-on-write filesystem with snapshots

One mechanism for packages, sandboxes, rollback and atomic updates.

- COW B-tree, per-block checksum (truncated BLAKE3), 64 KiB blocks.
- **Subvolumes:** `/system`, `/apps`, `/state`, `/home`.
- **Snapshots:** O(1) per subvolume, read-only or writable.
- **Reflink/clone:** instant installation of packages.
- **Transparent compression:** fast LZ4-like for system data, zstd-like for
  user data.
- **Optional per-block dedup:** valuable when many Android and Windows
  applications share the same runtimes.
- **Scrub and self-heal** where redundant copies exist.
- Operations `snap create|list|delete|activate` are used by `ofs-snap` and by
  `ofs-store` (a package transaction is: snapshot, apply, commit, prune).

## 4. Init: `ofs-init` (PID 1) — no systemd

### 4.1 Model

- Units are declared in TOML with explicit dependencies (`after`, `requires`,
  `wants`) forming a target graph, not runlevels.
- Socket activation, watchdogs, restart policies, per-domain resource limits.
- Structured logging to `ofs-log` (ring buffer plus files). A journal-compatible
  read API is exposed for software that expects it.

```toml
[unit]
name = "ofs-audiod"
exec = "/system/bin/ofs-audiod --socket /run/audio/socket"
after = ["ofs-udev", "ofs-log"]
requires = ["ofs-log"]
restart = "on-failure"
domain.cpu_weight = 200
domain.mem_max = "64M"
caps = ["cap.device.audio", "cap.ipc.audio"]
```

### 4.2 Required services, and why

| Service | Function | Why it is required |
|---|---|---|
| `ofs-udev` | device manager, **uevent netlink-compatible** socket | libinput, Mesa and KWin subscribe to udev uevents |
| `ofs-dbus` | D-Bus bus daemon plus client ABI | Plasma, portals and logind are all D-Bus |
| `ofs-logind` | seats and sessions, `org.freedesktop.login1` | KWin and Plasma session management need it |
| `ofs-portal` | xdg-desktop-portal (file chooser, screenshot, screencast) | sandboxed apps and Plasma |
| `ofs-audiod` | audio server speaking the **PulseAudio protocol** | Qt Multimedia and Plasma use it |
| `ofs-netd` | network stack and resolver | every application |
| `ofs-store` | package installation and updates | the store |
| `ofs-snap` | snapshots and rollback | the "you can always go back" guarantee |
| `ofs-polkit` | privileged action authorisation | Plasma requires polkit |
| `ofs-greeter` | login and session start | avoids depending on Plasma Login Manager, which is tightly bound to systemd |

Research note: KDE's Plasma Login Manager (PLM) targets systemd's logind and
existing shims such as elogind are not a guaranteed drop-in. OFS therefore
ships its own greeter that talks to `ofs-logind` natively and then hands the
session to KWin.

## 5. Acceptance criteria

| Subsystem | Passing test |
|---|---|
| UEFI boot | QEMU plus real laptop reach a shell prompt in under 2 seconds |
| BIOS boot | QEMU with SeaBIOS plus an old laptop |
| MM | 1000 concurrent `fork`s, COW stress, zero leaks (leak detector) |
| Scheduler | 8 CPU-bound threads plus realtime audio for one hour without xruns |
| VFS/OFSFS | 1M files, 1000 snapshot generations, clean scrub, crash consistency |
| IPC | over 1M messages/second, under 5 µs latency |
| Init | clean reboot; a failed service never takes the system down |
| Linux ABI | `tests/linabi` suite passes for the claimed subset |
