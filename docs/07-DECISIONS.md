# 07 — Decision Log

Architecture decisions in ADR style. Format: identifier, decision, rationale,
consequences. Decisions are append-only: superseded entries are marked, never
deleted.

---

## D1 — Own kernel with a Linux syscall ABI

**Decision.** OFS ships its own kernel. The kernel implements the Linux syscall
ABI as a first-class personality, so unmodified Linux software can run.

**Rationale.** KDE Plasma, GNOME and the entire Linux application ecosystem are
built against the Linux ABI. A kernel without it cannot host them without
porting every application. A Linux-ABI personality also provides the namespace
and ioctl surface that sandboxes and graphics stacks need.

**Consequences.** The ABI is a compatibility contract that must be maintained
forever. Linux uAPI quirks become our bugs. In exchange we inherit a working
application ecosystem instead of an empty one.

---

## D2 — Zero third-party runtime dependencies; payload exception

**Decision.** OFS Core (bootloader, kernel, libc, init, drivers, graphics,
package manager, store, Win32 runtime, Android runtime) is written by us. No
external library ships in an OFS image. Programs that the OS exists to run
(Plasma, `.exe`, `.apk`) are *payload*: compiled against our ABI, unmodified
where possible, with every patch documented.

**Rationale.** Literal zero-dependency in every layer contradicts the goal of
running real Plasma. Splitting core from payload keeps the rule meaningful.

**Consequences.** Every library payload needs must be reimplemented by us
(glibc ABI, libstdc++, zlib, font rasteriser, libwayland, libxkbcommon, ...).
This is the main cost driver of the project, but each library is written once
and serves native, Plasma, Windows and Android targets.

---

## D3 — Integrated Win32 runtime, no prefixes

**Decision.** Windows support is a runtime personality inside OFS: own PE
loader, own `ntdll`/`kernel32`/`user32`, native call path into the OFS kernel,
one global registry with per-application user layers, one filesystem namespace.

**Rationale.** The requirement is that Windows applications behave like native
applications, not like a separate installation of Windows.

**Consequences.** No `drive_c`, no per-application prefix, no separate
"bottles". Isolation is provided by capabilities and state overlays instead.
Windows applications can share files and the clipboard naturally, which also
means a compromised application is only as contained as its capabilities.

---

## D4 — Android via a ported ART runtime

**Decision.** Android applications run on a ported ART with a
bionic-compatible C library, not on a CPU emulator.

**Rationale.** Emulation is too slow for old hardware. Native execution is the
only path to acceptable performance, and it forces us to implement the bionic
ABI properly.

**Consequences.** Android processes must be strictly isolated from glibc
processes (one personality per process). ART becomes a long-running porting
project, tracked as its own subsystem.

---

## D5 — Hardware baseline

**Decision.** x86_64 only. UEFI and Legacy BIOS. Minimum 2 GB RAM. Explicit
support for Intel HD 3000/4000 and AMD OLAND class GPUs.

**Rationale.** x86_64 covers the target machines; ARM64 would double boot,
driver and toolchain work for no near-term benefit. Old GPUs are a product
requirement, not an afterthought.

**Consequences.** Graphics must work without modern acceleration (see D8).
Firmware differences force two boot paths from day one.

---

## D6 — Own init, no systemd

**Decision.** `ofs-init` is PID 1. It uses declarative units, a dependency
graph, socket activation and resource domains. systemd is not used at any
layer.

**Rationale.** Full user control over the boot process is a stated requirement,
and systemd's scope conflicts with a from-scratch system.

**Consequences.** We must provide the interfaces desktop software expects:
`logind`, D-Bus activation, journal-compatible logging, udev uevents, and a
login manager. KDE's Plasma Login Manager is tightly bound to systemd, so OFS
ships `ofs-greeter` instead.

---

## D7 — Plasma 6 as the primary desktop, no native shell product

**Decision.** The desktop target is real KDE Plasma 6 on Wayland. A minimal
debugging shell exists for bring-up only; it is not a product surface.

**Rationale.** Owner's choice. It keeps development effort focused on
compatibility rather than on building and maintaining a second desktop.

**Consequences.** There is no usable desktop until the L1–L5 ladder is complete
(preliminary estimate 30–48 months). Early graphical work is validated with
test clients. The Qt 6 build must be attempted as early as possible to discover
missing ABI surface, even before it can run a full session.

---

## D8 — Graphics tiers: firmware framebuffer first

**Decision.** Four tiers: T0 firmware framebuffer, T1 generic KMS with dumb
buffers, T2 GPU-specific KMS subset, T3 3D acceleration. Every tier must run a
complete session.

**Rationale.** Waiting for i915/amdgpu parity would block the project for years.
Firmware framebuffers work on every machine and are fast enough for a
composited 2D desktop.

**Consequences.** Two rendering paths to maintain (software and accelerated).
Performance work concentrates on the software path, which also benefits
low-end hardware.

---

## D9 — `.ofs` is the primary package format

**Decision.** Native `.ofs` packages with signatures, SBOM, capabilities and
sandbox integration. `.deb`, `.rpm` and `.AppImage` are compatibility inputs
handled by `ofs-compat-linux`, never the system's own format.

**Rationale.** One format can carry native, Windows and Android payloads with
uniform signing, sandboxing and rollback. Foreign formats cannot express
capabilities or generations.

**Consequences.** Foreign packages get content-addressed prefixes. Users who
want distribution packages are supported, but the store and the OS never depend
on them.

---

## D10 — Fully mutable system with snapshots

**Decision.** The system is mutable by default. Snapshots, generations and
one-file restore provide the safety net, plus an explicit Developer Mode that
unlocks kernel modules and system writes.

**Rationale.** The owner requires the ability to modify anything, down to the
root. Immutable-base designs were rejected.

**Consequences.** The system can be broken by its user; recovery must be
excellent (boot to previous generation, snapshot browser, rescue shell).
Automatic snapshots before risky operations are mandatory.

---

## D11 — Language allocation

**Decision.** Assembly for CPU entry and mode transitions; Rust for kernel and
userspace; C only where a struct layout must be byte-identical to an external
ABI; C++ only for ported AOSP code.

**Rationale.** Memory safety in the most critical code, with pragmatic escapes
where the ABI demands exact layout.

**Consequences.** Two build systems coexist (Cargo plus a C/C++ build for ABI
shims). Rust `no_std` kernel code needs a curated core subset.

---

## D12 — Bootstrap exemption for host toolchains

**Decision.** Host compilers (`rustc`, `clang`, `nasm`, `ld`) may build OFS but
are never shipped. Self-hosting (`ofs-cc`, `ofs-as`) is a P9 goal.

**Rationale.** No project can build a compiler without a compiler. Pretending
otherwise stops the project at step zero.

**Consequences.** Build reproducibility depends on pinned host toolchains until
self-hosting lands. The exemption applies only to build-time tools.

---

## D13 — X11 server written from scratch

**Decision.** `ofs-x11` is our own X11 server built on `ofs-comp`. Xwayland is
not used as a payload.

**Rationale.** Consistency with D2, and control over the extension set that
legacy applications actually need.

**Consequences.** Legacy X11 applications do not work until `ofs-x11` matures.
Scope is bounded by a conformance-driven extension list rather than aiming for
full X.Org parity on day one.

---

## D14 — Documentation language and publication

**Decision.** The public repository is entirely in English: documentation,
specifications, commit messages, code comments, issues. Indonesian working
copies may live in `docs/id/` but are excluded from version control. The
repository is public from the start.

**Rationale.** Owner's requirement, and it keeps the project accessible to
contributors and to search engines.

**Consequences.** All new documentation is written in English first. Local
translations are maintained privately and may drift.

---

## D15 — Specifications before implementation

**Decision.** Every compatibility surface and data format has a normative
document in `specs/` plus a compliance test before implementation starts.

**Rationale.** Compatibility work fails when behaviour is discovered by trial
and error. Written contracts make progress measurable and regressions visible.

**Consequences.** Slightly slower starts, drastically fewer reworks. Specs carry
version numbers and changelogs like code.

---

## D16 — Name and license

**Decision.** `OFS` stands for **Operating System From Scratch**. The project is
licensed under **GPL-3.0-or-later**.

**Rationale.** The name states the project's defining constraint. Copyleft keeps
the OS, the compatibility layers and any derived distribution open, which
matches the goal of a system the user can inspect and change to the root.

**Consequences.** Contributions are accepted under GPL-3.0-or-later only.
Payload compiled against our ABI keeps its own upstream license; the GPL
applies to OFS Core. Any distribution of a modified OFS must publish its
sources.

---

## Open items

| # | Item | Proposed answer |
|---|---|---|
| O1 | Expansion of the name `OFS` | **resolved: Operating System From Scratch** |
| O2 | License | **resolved: GPL-3.0-or-later** |
| O3 | Kernel module ABI policy | rebuild per release |
| O4 | Windows (P7) before Android (P8) | yes |
| O5 | ext4 write support | read-only first |
| O6 | `.ps1` support depth | late, subset only |
| O7 | Primary hardware test machine | undecided |
