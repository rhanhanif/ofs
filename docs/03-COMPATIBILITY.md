# 03 — Compatibility Ladder: Linux, Windows, Android

This is the decisive document: every "runs foreign applications" feature stands
or falls here.

## 0. One ladder, three worlds

Linux applications (glibc), Plasma 6 and Android applications (bionic) all need
*different* C libraries. So we build a ladder:

```
L6  Plasma 6 / KWin / Qt6 / KF6         ── needs L0..L5 + Wayland + GL
L5  .deb / .AppImage applications       ── needs L0..L4
L4  Desktop stack: libwayland, libxkbcommon, libinput, libdrm, D-Bus client
L3  Graphics: EGL, GLES2/3, font rasteriser, libpng
L2  libstdc++ / libgcc / libm / pthread / zlib / ICU subset
L1  ofs-libc: glibc ABI (loader, TLS, dlopen, NSS, locale, pthread)
L0  Kernel plus Linux syscall ABI (personality dispatcher)
```

Bionic (Android) is a **branch** of L1: `libbionic` provides bionic symbols, and
a bionic process must never mix glibc symbols. Research is unambiguous: two C
libraries in one process is a disaster. Hence exactly one personality per
process.

## 1. Linux ABI in the kernel

Baseline: **Linux 6.x, x86_64**. Required for unmodified glibc binaries:

| Area | Content |
|---|---|
| Process | `clone`/`clone3`, `fork`, `execve`, `wait4`, `exit_group`, `set_tid_address` |
| Memory | `mmap`, `munmap`, `mprotect`, `mremap`, `brk`, `madvise`, `msync`, `mlock` |
| Files | `openat`, `statx`, `read`/`write`, `pread`/`pwrite`, `ioctl`, `dup`, `fcntl`, `getdents64`, `renameat2`, `linkat`, `symlinkat`, `unlinkat`, `copy_file_range`, `splice` |
| Sync | `futex`, `epoll_create1`/`wait`/`pwait`, `eventfd`, `timerfd`, `signalfd`, `inotify`, `pidfd` |
| Signals | full POSIX semantics, `rt_sigaction`, `rt_sigreturn`, altstack, `ptrace` later |
| Time | `clock_gettime` (vDSO), `nanosleep`, `gettimeofday`, POSIX timers |
| Identity | `getuid`/`setuid` and friends mapped onto capabilities, not real root |
| Namespaces | `unshare`/`setns` for sandboxes: mount, pid, net, ipc, uts, user |
| Misc | `uname` (must report `Linux`), `sysinfo`, `prctl`, `seccomp` (our own filter), `getrandom` |
| Virtual FS | `procfs` and `sysfs` subset (`cpuinfo`, `meminfo`, `mounts`, `self/`, `net/`) |
| Devices | devtmpfs-like tree, `/dev/dri/*`, `/dev/input/event*`, `/dev/kmsg` |
| Netlink | `NETLINK_KOBJECT_UEVENT` (libudev), `NETLINK_ROUTE` subset |

**vDSO is mandatory.** Many glibc binaries take `clock_gettime` from the vDSO;
a missing or broken vDSO produces subtle wrong behaviour (a failure mode
observed in real projects). The kernel supplies its own vDSO image.

**ioctl is king.** Real applications live and die by ioctls: `DRM_IOCTL_*`
(see [`04-GRAPHICS.md`](04-GRAPHICS.md)), `EVIOCG*` for input, `TCGETS`/`TCSETS`
for terminals, `FS_IOC_*` for file attributes. The approach is to implement the
Linux uAPI **as-is**: identical structs, identical ioctl numbers, identical
error semantics.

## 2. `ofs-libc` (L1) — a C library with the glibc ABI

- C headers identical to glibc, generated from our specification rather than
  copied.
- Symbols: `malloc`/`free`, `pthread_*`, `dlopen`/`dlsym`/`dlmopen`, TLS and
  initial-exec TLS, locale, iconv, `getaddrinfo` and NSS, `backtrace`, ctype,
  the full `printf` family, `atfork`, `__libc_start_main`, `IFUNC`/`IRELATIVE`.
- `ofs-ld.so`: our own ELF loader supporting `DT_NEEDED`, `RPATH`, `$ORIGIN`,
  symbol versioning (`GLIBC_2.34` and friends), `LD_PRELOAD`,
  `LD_LIBRARY_PATH`.
- Symbol versioning is the central trick: a `.deb` binary asks for
  `GLIBC_2.31@libc.so.6`, so we export that versioned symbol and back it with
  our implementation.
- Tests: `tests/linabi/` runs binaries taken from real distributions
  (coreutils, bash, and where needed python) headless.

## 3. `.deb`, `.AppImage`, `.rpm` (compatibility inputs)

`.ofs` is the primary format. Foreign formats install through
`ofs-compat-linux`:

| Format | Approach |
|---|---|
| `.deb` | read ar + tar, extract into a content-addressed prefix `/compat/linux/<hash>/`, run maintainer scripts inside a sandbox, resolve dependencies from Debian repositories only if the user enables it |
| `.AppImage` | extract (no FUSE), run with `ofs-ld.so`, sandboxed, emulate `--appimage-*` flags |
| `.rpm` | read cpio, run scriptlets in a sandbox |
| Isolation | all of the above run in a mount namespace with explicit capabilities and never touch `/system` |

This differs from a Wine prefix: there is no permanent distribution-inside-a-
distribution. A package only gets a prefix while it needs one, and the prefix is
registered as a derived `.ofs` package so it can be rolled back.

## 4. Windows: `ofs-win32` — integrated, not caged

### 4.1 Architecture

```
┌─────────────── Windows application process (PE32/PE32+) ───────────────┐
│ app.exe → kernel32.dll (ours) → ntdll.dll (ours) → NT syscall          │
└────────────────────────────────┬───────────────────────────────────────┘
                                 │ dispatcher personality = WIN32
                      ┌──────────┴──────────┐
                      │  ofs-win32 core     │
                      │  registry, handles, │
                      │  windows → Wayland  │
                      └──────────┬──────────┘
                                 │
                     OFS kernel (native syscalls)
```

- Our `ntdll.dll` implements the NT syscall subset (`NtCreateFile`,
  `NtReadFile`, `NtWaitForSingleObject`, ...) by calling native OFS operations
  directly. No Linux syscall sits in this path.
- `kernel32.dll`, `user32.dll`, `gdi32.dll`, `msvcrt.dll`, `ole32.dll`,
  `comctl32.dll` and `shell32.dll` are written by us on top of `ntdll`.
- Windows: `user32` maps HWNDs onto Wayland surfaces via `ofs-comp`; the message
  loop is an OFS event loop. Clipboard, drag and drop, DPI and theming follow
  the host system, so Windows applications look and feel native.
- **Registry:** not a file per application. One global database
  `/system/registry` plus a per-application user layer. `HKLM` belongs to the
  system (capability required to write), `HKCU` lives in
  `/state/<id>/registry`.
- **No prefix.** `C:\Windows\System32` is a virtual directory mapped to
  `/system/win32/system32/`. Application files live in `/apps/<id>/`.
  Installation, removal, updates, sandboxing and launcher entries all go through
  `ofs-store`.

### 4.2 Staged implementation

| Stage | Content | Outcome |
|---|---|---|
| W1 | PE loader (imports, delay-load, TLS, relocations, SEH unwind) and minimal `ntdll` | simple console programs run |
| W2 | `kernel32` file/process/thread/sync/heap plus `msvcrt` CRT | real command-line tools |
| W3 | `user32`, `gdi32`, `ofs-comp` bridge, fonts | simple GUI applications appear |
| W4 | `comctl32`, `shell32`, `ole32` (basic COM), DnD, clipboard | everyday GUI applications |
| W5 | `msi.dll` + `msiexec` subset, `msix`/AppX converted to `.ofs` | installers work |
| W6 | WoW64 (32-bit on 64-bit) | older 32-bit applications |
| W7 | `d3d9`/`d3d11` subset over GLES | light games |
| W8 | `cmd.exe` clone for `.bat`, `.ps1` interpreter subset | scripting |

Reality check: do not expect Photoshop in year one. Realistic year-one targets
are Notepad++, 7-Zip CLI, internal line-of-business tools and small 2D games.

### 4.3 Why this is not Wine

Structural differences, not merely a different codebase:

1. **No prefix, no `drive_c`.** A single file namespace.
2. **Not a Linux syscall translator.** `ntdll` calls the OFS kernel directly.
3. **Not `.so` tricks.** DLLs are real implementations with Windows names.
4. **Integrated** with the store, sandbox, theming, permissions and snapshots.

## 5. Android: `ofs-android`

### 5.1 Architecture

```
APK ──► ofs-store ──► /apps/<id>/  (+ odex)
                          │
                ofs-artd (personality = BIONIC)
   ┌──────────────────────┼───────────────────────┐
   │ libbionic (ours)     │ ART runtime (AOSP)    │
   │ liblog libandroid    │ libart, libartbase    │
   │ libEGL/libGLESv2     │ JNI → native .so      │
   └──────────────────────┴───────────────────────┘
                          │
   Android framework (Java) on ART:
   ActivityManager  ◄─ ofs-androidd     SurfaceFlinger ◄─ ofs-comp bridge
   AudioFlinger     ◄─ ofs-audiod       PackageManager  ◄─ ofs-store adapter
   MediaStore/Contacts ◄─ OFS services
```

- **BIONIC personality:** Android processes use our `libbionic` and never see
  glibc symbols. This is mandatory for isolation.
- **Native libraries:** `lib/*/libfoo.so` from an APK link against our bionic;
  a compatible `libc++_shared.so` is provided.
- **Graphics:** Android uses EGL/GLES through the Android ABI; `ofs-egl`
  exposes the same surfaces as the compositor (zero copy).
- **Permissions:** `AndroidManifest.xml` maps to OFS capabilities; permission
  prompts use OFS UI, with identical outcomes.
- **dexopt:** `ofs-dex` (an AOT compiler in the spirit of dex2oat) runs at
  install time, with an interpreter for everything else — important on old
  hardware.

### 5.2 Accepted limitations

- No Google Play Services. Applications that depend on it need `com.google.*`
  reimplementations: a separate project with legal ambiguity.
- Sensors, camera and Bluetooth require drivers first.
- Applications with anti-tamper or DRM (banking, streaming) will refuse a
  non-official environment.

The Android catalogue therefore badges every entry as **Native** /
**Java-only** / **Needs GPlay** / **Broken**.

## 6. Compatibility testing strategy

- `tests/abi/` — per-symbol suite; every claimed symbol has a test.
- `tests/apps/` — tiered application targets (A/B/C) with automated
  install → run → screenshot → compare.
- `tests/regress/` — every real-world bug becomes a permanent test.
- Public dashboard: application × status × OFS version.

## 7. Priority order

1. Kernel plus basic Linux ABI → shell.
2. Graphics, compositor, EGL/GLES → a graphical session exists.
3. L1–L2 libc and libstdc++ → real Linux binaries.
4. L3–L5 → Plasma 6 prerequisites.
5. W1–W4 → Windows GUI applications.
6. Android native-only → popular APKs.
7. W5–W8, Vulkan, Play Services — after the above is stable.
