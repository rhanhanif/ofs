# 05 — Packages, Store, Sandbox, Snapshots

## 1. The `.ofs` package format

One format for everything: native applications, runtimes, drivers, themes,
Windows applications, wrapped Android applications and kernel updates.

```
┌────────────────────────────────────────────┐
│ magic "OFSPKG" | format version | length   │
├────────────────────────────────────────────┤
│ header: canonical CBOR                     │
│   id, version, type, arch, deps, caps      │
├────────────────────────────────────────────┤
│ manifest.toml (human readable)             │
├────────────────────────────────────────────┤
│ payload: ofsarc (compressed blocks)        │
├────────────────────────────────────────────┤
│ SBOM: file list with BLAKE3 hashes         │
├────────────────────────────────────────────┤
│ signature: Ed25519 (repository and author) │
└────────────────────────────────────────────┘
```

Example manifest (a Windows application):

```toml
[app]
id = "com.vendor.notepadpp"
name = "Notepad++"
runtime = "win32-x86_64"      # or "native", "android", "linux-elf"
entry = "notepad++.exe"
version = "8.7.1"

[requires]
ofs_api = ">=1.2"
runtimes = ["ofs-win32>=1.0"]

[caps]
fs = ["/state/{app}/**", "/home/{user}/Documents/**"]
net = []
input = ["keyboard", "pointer"]
display = ["window"]

[win32]
compat = ["comctl32>=6", "riched20"]
registry_seed = "HKCU/Software/Notepad++"

[android]
sdk_min = 24
abis = ["x86_64"]
native_libs = ["libfoo.so"]
```

Full normative definition: [`specs/pkg-ofs.md`](../specs/pkg-ofs.md).

## 2. Installation: content-addressed store plus generations

```
/system/store/<blake3>      # immutable file content, deduplicated
/system/profiles/g42        # list of active packages (a generation)
/system/profiles/current -> g42
/apps/<id>/root -> /system/store/<hash>   # read-only symlink
/state/<id>/                # application data (writable, COW)
```

- Installing extracts into the store (immutable) and adds entries to a new
  profile.
- Updating creates a new generation instead of overwriting. Rollback activates
  the previous generation instantly because the old files still exist.
- Removing a package detaches it from the profile, then garbage collection
  reclaims store objects no generation references.
- GC is scheduled and can be triggered manually; every GC run logs what it
  removed.

Normative definition: [`specs/generations.md`](../specs/generations.md).

## 3. Sandbox

| Layer | Mechanism |
|---|---|
| Namespaces | mount, pid, net, ipc, uts, user (kernel-implemented) |
| Filesystem | COW overlay: `/system` read-only, `/state/<id>` writable, nothing else visible |
| Capabilities | explicit list from the manifest; no capability means `EACCES` |
| Syscall filter | our own seccomp-like filter, deny by default for untrusted apps |
| Resources | RAM/CPU/IO limits per resource domain |
| Portal | file access through a user dialog, not direct paths |
| Devices | `/dev/dri/renderD128` only (no KMS), audio via `ofs-audiod`, camera via portal |

Principle: **applications start with access to nothing.** The user grants
permissions; nothing is revoked by default.

Normative definition: [`specs/sandbox.md`](../specs/sandbox.md).

## 4. Unified store

One application (GUI `ofs-store` plus a daemon) with three catalogues:

| Catalogue | Source | Key metadata |
|---|---|---|
| `ofs` | official OFS repository plus community repositories | native, fully signed |
| `win32` | `.ofs` packages wrapping Windows applications and installers | compatibility level W1..W8 |
| `android` | wrapped APKs plus an F-Droid-style index | badge: Native / Java-only / Needs GPlay / Broken |

Features:

- One search across name, category and format; results annotated with
  "runs on this machine" based on hardware test results.
- One-click install: sandbox created, permissions requested, shortcut added.
- Delta updates: block-based binary patches instead of full downloads.
- Repository metadata is signed (a compact TUF model: root, targets, snapshot,
  timestamp) so metadata cannot be forged.
- Offline mode: catalogue cached locally.
- Reviews and ratings are optional and never block installation.

API: [`specs/store-api.md`](../specs/store-api.md).

## 5. Rollback, snapshots, recovery

| Event | Automatic action |
|---|---|
| Before a system update | snapshot `/system` and the profile |
| Before a large package install | snapshot `/system` |
| Boot fails twice | boot the previous generation automatically |
| Application crashes repeatedly | offer to reset only `/state/<id>` |
| User enables Developer Mode | snapshot first, then unlock |
| Kernel change | snapshot plus a backup boot entry |

`ofs-snap` provides `list`, `create`, `activate`, `diff` and
`restore <file>` — restoring a single file from a snapshot is the feature that
saves users most often.

## 6. Security model and "tweak it to the root"

| Level | Access | How to enter |
|---|---|---|
| User | normal capabilities, no root | default |
| Developer | `/system` mounted writable, unsigned kernel modules, `ptrace`, full `/dev` | Settings → Developer Mode (physical confirmation plus snapshot) |
| Root/Rescue | full root shell, protections disabled | boot menu or `ofs-root` override |

Every change at Developer or Root level is recorded in `ofs-log` with a reason
and can be rolled back. Freedom without amnesia.

## 7. Threat model

| Threat | Mitigation |
|---|---|
| Forged packages | Ed25519 signatures plus TUF metadata; repository keys in `/system/keys` |
| Malicious Windows applications | capability sandbox, restricted registry, no real `C:\Windows` |
| Malicious APKs | permissions mapped to capabilities, no direct device access, network opt-in |
| GPU driver crash | drivers in userspace; compositor restarts automatically |
| Kernel panic | lightweight crash dump plus latest snapshot plus previous generation boot |
| Build supply chain | reproducible builds, SBOM per package, published hashes |
| Data loss | scheduled snapshots plus `ofs-snap restore <file>` |

## 8. Specifications to write before code

1. [`specs/pkg-ofs.md`](../specs/pkg-ofs.md) — byte layout, canonical CBOR rules, versions.
2. `specs/ofsarc.md` — archive and compression format.
3. [`specs/store-api.md`](../specs/store-api.md) — store service API.
4. [`specs/sandbox.md`](../specs/sandbox.md) — capability and namespace tables.
5. [`specs/generations.md`](../specs/generations.md) — profile semantics, GC, rollback.
6. `specs/tuf-lite.md` — signed repository metadata.
