# 01 — Architecture

## 1. Design principles

1. **One kernel, many personalities.** Every process carries an ABI tag:
   `OFS`, `LINUX`, `WIN32`, `BIONIC`. The syscall dispatcher selects the
   matching table. This is what makes Windows and Android applications
   *integrated* instead of caged in a Wine-style prefix.
2. **Pragmatic microkernel (hybrid).** GPU, network and audio drivers run in
   userspace; storage and input drivers stay in the kernel. A driver crash must
   not kill the machine — critical on old hardware.
3. **Capability-based security.** There is no implicit root. Access is an
   explicit, revocable capability. Developer Mode unlocks everything (the
   "tweak it to the root" requirement) behind a deliberate switch that is
   logged and snapshotted.
4. **Copy-on-write everywhere.** Filesystem, packages, snapshots and sandboxes
   share one COW mechanism. Rollback is a pointer move, not a restore job.
5. **Lighter before faster.** First target: a usable graphical system in 512 MB
   RAM with no 3D acceleration. GPU acceleration is added in tiers.
6. **ABI is a public contract.** Syscalls, package format and service protocols
   are versioned specifications, not implementation details.

## 2. Layer diagram

```
┌──────────────────────────────────────────────────────────────────────┐
│ APPLICATIONS                                                         │
│  OFS native (ELF)  │  Windows (PE / msi / msix)  │  Android (APK/DEX) │
│  Linux .deb / .AppImage (glibc ELF)                                  │
├──────────────────────────────────────────────────────────────────────┤
│ RUNTIME / PERSONALITY                                                │
│  ofsrt (native)  │ ofs-win32 (ntdll/kernel32/user32/registry)        │
│  ofs-art (ART + Android framework)  │ ofs-libc (glibc/musl ABI)      │
├──────────────────────────────────────────────────────────────────────┤
│ SYSTEM SERVICES (userspace daemons)                                  │
│  ofs-dbus  ofs-logind  ofs-udev  ofs-audiod  ofs-netd  ofs-portal    │
│  ofs-store  ofs-snap  ofs-polkit  ofs-log                            │
├──────────────────────────────────────────────────────────────────────┤
│ DESKTOP & GRAPHICS                                                   │
│  KWin / Plasma 6 (payload)  │  ofs-x11 (X11 server)                  │
│  ofs-comp (Wayland server)  ofs-egl / ofs-gles2 (software + hardware)│
│  libdrm-ABI  libwayland-ABI  libinput-ABI  libxkbcommon-ABI          │
├──────────────────────────────────────────────────────────────────────┤
│ INIT                                                                 │
│  ofs-init (PID 1): unit graph, socket activation, resource domains    │
├──────────────────────────────────────────────────────────────────────┤
│ KERNEL (ofs-kernel)                                                  │
│  syscall dispatcher ─┬─ ofs_abi    (native)
│                      ├─ linux_abi  (Linux syscall → native operation)
│                      ├─ win_abi    (NT syscall subset → native operation)
│                      └─ bionic_abi (bionic libc subset → native operation)
│  mm │ sched │ ipc/caps │ vfs + ofsfs │ drm/kms │ net │ usb │ pci │ acpi│
├──────────────────────────────────────────────────────────────────────┤
│ BOOT                                                                 │
│  ofs-boot: UEFI (own PE32+ application)  │  BIOS (MBR stage1 + stage2)│
└──────────────────────────────────────────────────────────────────────┘
```

The exact handoff between bootloader and kernel is specified in
[`specs/boot-protocol.md`](../specs/boot-protocol.md).

## 3. The personality model

This is the mechanism behind the requirement that Windows support must be
"integrated, not a separate folder".

```rust
struct Proc {
    abi: Abi,                  // Ofs | Linux | Win32 | Bionic
    ns: Namespace,             // root, mount, pid, net, ipc, user
    caps: CapSet,              // capabilities, not uid == 0
    paths: PathMap,            // per-ABI path translation
    signal_model: SignalModel, // POSIX signals vs NT APC/SEH vs Java exceptions
    // ...
}
```

`PathMap` for a Win32 process:

| Windows name | OFS location |
|---|---|
| `C:\Program Files\Foo` | `/apps/com.vendor.foo/root/` (read-only, hash-verified) |
| `C:\Users\<u>\AppData\Roaming\Foo` | `/state/com.vendor.foo/roaming/` |
| `HKLM\Software\Foo` | `/system/registry/machine/Software/Foo` (database, capability-gated) |
| `HKCU\Software\Foo` | `/state/com.vendor.foo/registry/user/Software/Foo` |
| `C:\Windows\System32` | `/system/win32/system32/` (our DLL implementations) |

There is no `~/.wine/drive_c`. Windows applications install into
`/apps/<id>/` through the same store, appear in the same launcher, open files
from the same home directory, and use the same file manager. State isolation
still exists, but it is invisible unless the user opens
*Settings → Apps → Foo → State*.

Android applications follow the same shape: `/apps/<id>/` with
`runtime = "android"` and data in `/state/<id>/`.

## 4. Language allocation

| Component | Language | Reason |
|---|---|---|
| Bootloader stage1, CPU entry code | x86_64 assembly | Byte-level control, 512-byte MBR limit |
| Bootloader logic, loader | Rust `no_std` | Safe parsing of GPT/FAT/ELF |
| Kernel core (mm, sched, ipc, vfs) | Rust `no_std` + minimal asm | Memory safety in the most critical code |
| Kernel drivers (block, input, ACPI) | Rust | Safe, debuggable |
| Userspace drivers (GPU, net, USB) | Rust | Crash isolation, shared crates |
| ABI shims (`linux_abi`, `win_abi`, `bionic_abi`) | C for struct layouts, Rust for logic | Structs must match byte for byte |
| `ofs-libc` | C headers, Rust implementation | Header ABI must match glibc |
| init and daemons (dbus, logind, store, snap) | Rust | Concurrency safety, fast iteration |
| Toolkit, compositor, X11 server | Rust | Complex UI logic without memory bugs |
| `ofs-gles2` software renderer | Rust + SIMD intrinsics | Safe code, hand-tuned hot paths |
| `ofs-win32` (PE loader, user32) | C for ABI structs, Rust for logic | Win32 layouts are exact |
| `ofs-art` (ported ART) | C++ from AOSP + C glue | ART is C++; rewriting it is not realistic |
| Build and packaging tools | Rust | Parsing, sandboxing, signing |

Rule: **C is used only where a struct layout must be byte-identical.** All new
logic is Rust. Assembly is used only for mode transitions and routines that
cannot be expressed safely.

## 5. Bootstrap exemption

No project can bootstrap a compiler without a compiler. OFS therefore declares
an explicit, documented exception:

1. **Phases P0–P6:** OFS is built on a Linux host with `rustc`, `clang`, `nasm`
   and `ld`. These are build tools, never shipped in an image.
2. **Phase P9:** write `ofs-cc` (C subset compiler) and `ofs-as` (assembler),
   then self-host: OFS builds OFS inside OFS.
3. After self-hosting, the host toolchain is used only to produce a bootstrap
   image whose hashes are published.

This decision is recorded as **D12** in [`07-DECISIONS.md`](07-DECISIONS.md).

## 6. Repository layout

```
OFS/
├── README.md
├── LICENSE
├── docs/                  # design documents (English, normative)
│   └── id/                # Indonesian translations (not published in git)
├── specs/                 # normative specifications (English)
├── boot/
│   ├── uefi/              # EFI application (Rust + asm)
│   └── bios/              # stage1 (asm), stage2 (Rust)
├── kernel/
│   ├── arch/x86_64/       # entry, gdt, idt, paging, syscall
│   ├── mm/  sched/  ipc/  vfs/  drivers/  net/
│   ├── abi/{ofs,linux,win,bionic}/
│   └── fs/ofsfs/
├── libc/                  # ofs-libc (headers + implementation)
├── runtime/
│   ├── native/            # ofsrt
│   ├── win32/             # ofs-win32
│   └── android/           # ofs-art + framework glue
├── services/
│   ├── init/  dbus/  logind/  udev/  audiod/  netd/  portal/
│   └── store/  snap/  polkit/  log/
├── desktop/
│   ├── comp/              # Wayland server / compositor
│   ├── shell/             # minimal session shell and greeter
│   ├── toolkit/           # widget toolkit
│   └── gfx/{egl,gles2,drm-abi,x11}/
├── tools/
│   ├── ofs-pkg/  ofs-build/  ofs-mkfs/  ofs-snapctl/
├── tests/                 # unit, QEMU integration, hardware smoke tests
└── scripts/
```

## 7. Contracts written before code

1. `specs/boot-protocol.md` — boot info structure, memory map, handoff rules.
2. `specs/syscall-ofs.md` — native syscall numbers, semantics, error codes.
3. `specs/linux-abi.md` — supported Linux syscalls, target baseline, mapping.
4. `specs/win32-abi.md` — implemented DLLs, NT syscall subset, status matrix.
5. `specs/bionic-abi.md` — bionic symbols provided, process isolation rules.
6. `specs/pkg-ofs.md` — package format, signature, dependency rules, manifest.
7. `specs/registry.md` — virtual Windows registry schema.
8. `specs/sandbox.md` — capability list, namespace behaviour.
9. `specs/generations.md` — install profiles, garbage collection, rollback.
10. `specs/store-api.md` — store service API.
11. `specs/wayland-shim.md` — libwayland/libdrm/libinput/libxkbcommon ABI subset.

Each contract has a **compliance test**: a small program that exercises every
entry point and verifies behaviour. This prevents "looks like it works" from
turning into crashes in real applications.
