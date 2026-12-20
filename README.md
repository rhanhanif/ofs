# OFS — an operating system built from scratch

> Status: **specification phase (pre-alpha)**. No kernel code yet — see
> [`docs/06-ROADMAP.md`](docs/06-ROADMAP.md) for the build order.
>
> `OFS` stands for **Operating System From Scratch**.
>
> License: **GPL-3.0-or-later** (see [`LICENSE`](LICENSE)).

## 1. What this is

OFS is an operating system written from zero: bootloader, kernel, C library,
init system, package manager, app store, a Windows application layer, and an
Android application layer. One desktop runs Linux, Windows and Android
applications side by side, on old hardware (2 GB RAM, Intel HD 3000/4000,
AMD OLAND), with full user control down to the root of the system.

Nothing is imported as a runtime dependency: no Wine, no Android emulator, no
Mesa, no systemd, no glibc binaries, no GRUB.

## 2. Design decisions

| # | Topic | Decision |
|---|-------|----------|
| D1 | Kernel foundation | Own kernel plus a Linux syscall ABI implementation, so unmodified Linux software (Qt, Plasma) can run |
| D2 | "From scratch" boundary | Zero third-party runtime dependencies. Internet used for reference only |
| D3 | Windows support | Own PE loader and Win32 API, **integrated** into the system (no per-app prefix directories) |
| D4 | Android support | Ported ART and Android framework (no CPU emulation) |
| D5 | Hardware | x86_64, UEFI **and** Legacy BIOS, 2 GB RAM+, old GPUs (HD 3000/4000, OLAND) |
| D6 | Init | Own init, **no systemd** |
| D7 | Desktop | KDE Plasma 6 (Wayland) as the primary target, plus X11 |
| D8 | Packages | Native `.ofs` format with sandbox (`.deb`/`.rpm`/`.AppImage` are compatibility inputs only) |
| D9 | Store | One unified store: Linux, Windows, Android |
| D10 | Customisation | Fully mutable, with snapshot/rollback |
| D11 | Languages | ASM for entry code, Rust for kernel and userspace, C only where an ABI layout must be byte-exact |
| D12 | Bootstrap | Host compilers (rustc/clang/nasm) may build OFS; they are never shipped |

## 3. Two truths to accept up front

**(a) "Zero dependencies" and "run real KDE Plasma 6" cannot both be literal.**
Plasma 6 is third-party code (Qt 6, KDE Frameworks 6, KWin). If none of it may
be used, what we build is a Plasma look-alike, not Plasma. OFS therefore splits
into:

- **OFS Core** — 100% our code: bootloader, kernel, C library, init, drivers,
  graphics stack, package manager, store, Win32 runtime, Android runtime.
- **Payload** — the programs the OS exists to run: Plasma itself, `.exe`
  applications, `.apk` applications. Payload is compiled against our ABI.
  Sources are unmodified unless unavoidable, and every patch is documented.

Every library the payload needs is **written by us** as part of OFS Core
(a glibc-ABI libc, libstdc++, zlib, a font rasteriser, libwayland, libxkbcommon
and so on). Those are OS components, not external dependencies. See the
[compatibility ladder](docs/03-COMPATIBILITY.md).

**(b) The schedule is long, and that is fine.**
Every phase produces something usable. There is no five-year wait for a first
demo.

## 4. Honest difficulty per requirement

Scale 1–10 (10 = years of research). Estimates assume one developer plus AI
assistance, part time.

| Requirement | Difficulty | Time to usable |
|---|---|---|
| UEFI + BIOS boot, kernel, shell | 5 | 2–4 months |
| Full kernel (MM, scheduler, VFS, COW FS, snapshots) | 7 | 8–14 months |
| Own init and system services (D-Bus, logind, udev, audio) | 6 | 6–10 months |
| Graphics: KMS, compositor, toolkit, software GLES | 8 | 12–20 months |
| Linux ABI good enough for glibc binaries | 8 | 18–30 months |
| Real KDE Plasma 6 session | 9 | 30–48 months |
| Integrated Win32 (GUI applications) | 10 | 36–60 months |
| Win32 installers (`.msi`/`.msix`) and `.bat` | 9 | +12 months after `.exe` |
| `.ps1` (needs .NET) | 10 | +24 months, low priority |
| Android: ART + framework + native APK | 10 | 36–60 months |
| Store, sandbox, rollback | 4 | 4–6 months (parallel) |

A *useful* milestone — a real graphical system, light enough for old hardware,
installing native applications — is realistic in **12–18 months**. Plasma and
Win32 are multi-year programs built on that foundation.

## 5. Documentation

| Document | Contents |
|---|---|
| [`docs/01-ARCHITECTURE.md`](docs/01-ARCHITECTURE.md) | Principles, layers, the personality model, language split, repository layout |
| [`docs/02-KERNEL.md`](docs/02-KERNEL.md) | Bootloader, kernel, memory, scheduler, IPC, OFSFS, init and services |
| [`docs/03-COMPATIBILITY.md`](docs/03-COMPATIBILITY.md) | Linux ABI ladder, integrated Win32, ART/Android, `.bat`/`.ps1` |
| [`docs/04-GRAPHICS.md`](docs/04-GRAPHICS.md) | DRM/KMS, EGL/GLES, compositor, Plasma prerequisites, X11, old GPUs |
| [`docs/05-PACKAGES.md`](docs/05-PACKAGES.md) | `.ofs` format, sandbox, snapshots, unified store, threat model |
| [`docs/06-ROADMAP.md`](docs/06-ROADMAP.md) | Phases P0–P9 with acceptance criteria, estimates, risks |
| [`docs/07-DECISIONS.md`](docs/07-DECISIONS.md) | Decision log (ADR-style), including open questions |
| [`specs/`](specs/) | Normative specifications: boot protocol, syscalls, package format, sandbox, Win32, bionic, Wayland shims |

## 6. Working rules

1. **Nothing lands that cannot boot.** Every milestone runs in QEMU or on real
   hardware and is verified.
2. **No "later".** Each compatibility surface is written as a contract
   (header plus tests) before implementation.
3. **Tests before features.** Every subsystem ships with tests that run
   headless in CI.
4. **The docs are true.** If implementation diverges, the document is updated
   in the same commit.
5. **Every patch to payload code is documented** in `docs/patches/`.

## 7. Building (phase P0)

Requirements on a Linux host: Rust (with the `x86_64-unknown-uefi` and
`x86_64-unknown-none` targets), QEMU with KVM/TCG, and OVMF firmware.

```sh
rustup target add x86_64-unknown-uefi x86_64-unknown-none
make test
```

`make test` builds the bootloader (`boot/uefi`) and the kernel (`kernel`),
stages an EFI system partition, boots OVMF headless in QEMU, and asserts the
handoff on the serial port. What it proves today:

- our own PE32+ EFI application runs and talks to firmware services,
- the kernel ELF is loaded segment by segment from the ESP,
- the boot info block validates (magic, version, size, CRC-32C),
- the kernel executes in long mode, reads the memory map, the framebuffer and
  the ACPI RSDP from that block, and powers the machine off.

If your OVMF images live elsewhere, point the test at them:

```sh
OVMF_CODE=/usr/share/OVMF/OVMF_CODE_4M.fd \
OVMF_VARS=/usr/share/OVMF/OVMF_VARS_4M.fd make test
```

What is not there yet: the firmware framebuffer is reported to the kernel but
not drawn on, there is no interrupt controller setup, no memory allocator and
no allocation of the kernel's own page tables (the firmware identity map is
still in use). Those are the next P0/P1 slices.
