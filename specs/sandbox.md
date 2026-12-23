# Sandbox and Capabilities

**Version:** 0.1 · **Status:** draft · **Applies to:** `ofs-kernel`,
`ofs-store`, `ofs-init`, `ofs-portal`

## 1. Scope

Defines how an application's access is expressed, granted, enforced and audited.
Everything an application can touch is a capability; there is no ambient root.

## 2. Capability naming

```
cap.<class>[.<subclass>][:<object>]
```

| Class | Example | Grants |
|---|---|---|
| `fs.read` | `cap.fs.read:/apps/x/**` | read files matching a glob |
| `fs.write` | `cap.fs.write:/state/x/**` | write files matching a glob |
| `fs.exec` | `cap.fs.exec:/apps/x/bin/*` | execute matching files |
| `net.out` | `cap.net.out` | outbound connections (any host) |
| `net.listen` | `cap.net.listen:8080` | bind a port |
| `input` | `cap.input.keyboard`, `cap.input.pointer` | read input devices |
| `display` | `cap.display.window`, `cap.display.capture` | draw windows, capture screen |
| `audio` | `cap.audio.play`, `cap.audio.record` | audio playback, capture |
| `camera` | `cap.camera.capture` | camera frames |
| `device` | `cap.device.usb:0x1234:0x5678` | raw device access |
| `gpu` | `cap.gpu.render`, `cap.gpu.kms` | render node, modeset |
| `proc` | `cap.proc.inspect:<pid-range>` | inspect another process |
| `ipc` | `cap.ipc.<bus>` | connect to a named service |
| `system` | `cap.system.module`, `cap.system.mount`, `cap.system.time` | administrative operations |
| `app` | `cap.app.launch:<id>` | start another application |

Glob rules: `*` matches within one path component, `**` matches recursively.
Capabilities are matched against resolved real paths, never against symlinks as
written. `..` is resolved before matching.

## 3. Default set

An application with an empty `caps` block receives:

```
cap.fs.read:/apps/{app}/**
cap.fs.read:/state/{app}/**
cap.fs.write:/state/{app}/**
cap.ipc.session
cap.display.window        (only if the app declares a display entry)
cap.audio.play            (only if the app declares an audio entry)
```

It does **not** receive network access, input device access, clipboard read, or
any path outside its own directories.

## 4. Enforcement points

This slice has one: `file_open` on a path under `/disk/`, which is the store. The decision is
`storage::sandbox::allows` and the refusal is `-EACCES` before the filesystem is asked anything.
The caller's capability list comes from `sched::current_app()`, which `proc_exec` sets from the
path it executes — a program launched from `/apps/<id>/…` is that application, and one launched
from anywhere else is not, so it may open nothing in the store.

Enforcing against **resolved** paths (§2) has a consequence the default set did not carry: the
app view's `root` points into `/system`, so an application that only held
`cap.fs.read:/apps/<id>/**` could not read the objects it was installed from. The installed
capability list therefore includes `cap.fs.read:/system/**`, and that is a finding rather than a
detail: a capability set written against the paths a program *sees* is a different set from one
written against the paths it *touches*, and the second is the one that enforces.

| Point | Mechanism |
|---|---|
| Path resolution | VFS checks the capability set on every lookup with a resolved path |
| Handle rights | rights are attached to handles; `dup` cannot add rights |
| Fork/exec | the child inherits the intersection of parent capabilities and its own manifest |
| Namespace | mount namespace contains only the paths the app may see |
| Syscall filter | deny list by default; the allow list is derived from the personality |
| Resource domain | RAM/CPU/IO limits enforced on the domain, not per syscall |
| Portal | file, camera and screencast access only via user-mediated dialogs |

No enforcement point may be bypassed by `ptrace`, `/proc/self/mem`, or a
`memfd` opened by another process; the kernel checks capability at handle
creation, not only at use.

## 5. Namespaces

| Namespace | Behaviour |
|---|---|
| mount | private; `/` contains only the app view, `/state/<id>`, `/tmp` (tmpfs), `/run` subset |
| pid | app sees itself as PID 1; `kill` outside the namespace returns `ESRCH` |
| net | private loopback by default; outbound requires `cap.net.out` |
| ipc | private; shared memory only with explicit handle transfer |
| uts | host hostname visible read-only |
| user | identity mapped 1:1; `setuid` inside has no effect outside |

## 6. Syscall filter

- A small BPF-like program per application, compiled by the store from the
  manifest, attached at `exec`.
- Default action: allow, with an explicit deny list of dangerous calls
  (`mount`, `ptrace`, `bpf`, `kexec_load`, `init_module`, `perf_event_open`,
  `io_uring_setup` for untrusted apps).
- A denied syscall terminates the process with `SIGSYS` and writes an audit
  record; it does not merely return `EPERM`.
- Filter programs are immutable after `exec` and cannot be relaxed by the
  process itself.

## 7. Permission UI flow

1. Application calls a resource (for example `open` on `/home/u/Photos/x.jpg`).
2. If the path is not covered, the VFS returns `EACCES` with a "requestable"
   marker.
3. The runtime asks `ofs-portal` for a grant hint; the portal shows a dialog
   naming the exact path and the action.
4. On approval, a time-limited capability is added to the process (default:
   single use, or session-long if the user chooses).
5. The decision is recorded in `ofs-log` and can be revoked in Settings.

Silent access is never granted: no dialog, no access.

## 8. Developer and Root levels

| Level | Additional capabilities | Guards |
|---|---|---|
| User | default set only | – |
| Developer | `cap.system.mount`, `cap.system.module`, `cap.proc.inspect:*`, `cap.device.*` | physical confirmation, snapshot before entry, session expiry after reboot |
| Root/Rescue | all | boot-menu only, full audit, snapshot before entry |

Entering Developer Mode is itself an audited action recorded with timestamp,
user, and the snapshot id created beforehand.

## 9. Audit records

Every grant, denial, escalation and capability drop writes a record:

```json
{"ts":"2026-01-01T00:00:00Z","pid":4242,"app":"com.vendor.foo",
 "op":"deny","cap":"cap.fs.write:/home/u/.ssh/**","reason":"not in manifest"}
```

## 10. Compliance tests

| ID | Test |
|---|---|
| `[sandbox/2.3]` | `..` and symlink escape attempts denied |
| `[sandbox/3.1]` | default set matches exactly; no network by default |
| `[sandbox/4.2]` | `dup` cannot elevate rights |
| `[sandbox/5.2]` | `kill` outside PID namespace returns `ESRCH` |
| `[sandbox/6.2]` | denied syscall raises `SIGSYS` and logs |
| `[sandbox/7.4]` | no silent grant path exists (fuzzed) |
| `[sandbox/8.1]` | Developer Mode expires on reboot |
