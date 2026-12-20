# Win32 Personality (`win_abi`)

**Version:** 0.1 · **Status:** draft · **Applies to:** `ofs-win32`,
`ofs-kernel`, `ofs-store`

## 1. Scope

Defines how a Windows PE application executes inside OFS: the loader, the NT
syscall subset, the DLL layers, path and registry mapping, and the compatibility
status matrix used by the store.

Goal: Windows applications behave like native OFS applications. There is no
prefix directory and no per-application Windows installation.

## 2. Process model

| Aspect | Rule |
|---|---|
| Personality | `WIN32`, fixed for process lifetime |
| Entry | `ofs-win32` loader maps the PE image; the kernel's ELF loader is not involved |
| Syscall path | DLLs → `ntdll.dll` (ours) → `syscall` with NT numbers → kernel `win_abi` dispatcher |
| Linux syscalls | MUST NOT be issued from a `WIN32` process; doing so raises `SIGSYS` |
| Handles | NT `HANDLE` values are per-process indices into a table owned by `ofs-win32`, backed by native handles |
| Exceptions | SEH via `ntdll` frame unwinding; POSIX signals never delivered |
| Threads | created through `kernel32` → native threads with NT start semantics |

## 3. PE loader requirements

1. Support PE32 and PE32+ images for `x86_64` and `i386` (WoW64 later).
2. Resolve imports by name and by ordinal against our built-in DLL table, then
   against application-local DLLs.
3. Support delay-loaded imports, TLS callbacks, relocations (`DIR64`, `HIGHLOW`),
   bound imports (validated and ignored if stale), and section alignment rules.
4. Apply loader locks correctly: a DLL may not be unloaded while another thread
   executes inside it.
5. Refuse images with a subsystem other than `WINDOWS_GUI` or `WINDOWS_CUI`.
6. Refuse images whose import table references an unimplemented DLL; the error
   is reported to the store as `E_UNSUPPORTED_DLL` with the missing name.

## 4. NT syscall subset (phase W1–W2)

| Group | Calls |
|---|---|
| Files | `NtCreateFile`, `NtOpenFile`, `NtReadFile`, `NtWriteFile`, `NtQueryInformationFile`, `NtSetInformationFile`, `NtClose`, `NtQueryVolumeInformationFile` |
| Memory | `NtAllocateVirtualMemory`, `NtFreeVirtualMemory`, `NtProtectVirtualMemory`, `NtQueryVirtualMemory`, `NtMapViewOfSection`, `NtUnmapViewOfSection` |
| Process | `NtCreateProcessEx`, `NtCreateThreadEx`, `NtTerminateProcess`, `NtTerminateThread`, `NtQueryInformationProcess`, `NtSetInformationProcess` |
| Sync | `NtCreateEvent`, `NtSetEvent`, `NtWaitForSingleObject`, `NtWaitForMultipleObjects`, `NtCreateMutant`, `NtReleaseMutant`, `NtCreateSemaphore` |
| Registry | `NtOpenKey`, `NtQueryValueKey`, `NtSetValueKey`, `NtEnumerateKey`, `NtCreateKey`, `NtDeleteKey` |
| Misc | `NtQuerySystemTime`, `NtDelayExecution`, `NtQuerySystemInformation` (subset), `NtDeviceIoControlFile` (subset) |

Calls outside this table return `STATUS_NOT_IMPLEMENTED`; the loader logs the
call name once per process to drive the roadmap.

## 5. DLL status matrix

The store refuses to install a package whose required DLLs are below the stated
level. Status values: `stub`, `partial`, `usable`, `complete`.

| DLL | Phase target | Status |
|---|---|---|
| `ntdll.dll` | W1 | stub |
| `kernel32.dll` | W2 | stub |
| `msvcrt.dll` | W2 | stub |
| `user32.dll` | W3 | – |
| `gdi32.dll` | W3 | – |
| `advapi32.dll` | W4 | – |
| `comctl32.dll` | W4 | – |
| `shell32.dll` | W4 | – |
| `ole32.dll`, `oleaut32.dll` | W4 | – |
| `msi.dll`, `msiexec.exe` | W5 | – |
| `d3d9.dll`, `dxgi.dll` | W7 | – |
| `d3d11.dll` | W7 | – |
| `bcrypt.dll`, `crypt32.dll` | W5 | – |
| `ws2_32.dll` | W4 | – |

## 6. Path mapping

| Windows | OFS |
|---|---|
| `C:\` | virtual root |
| `C:\Program Files\<Vendor>\<App>` | `/apps/<id>/root/` (read-only) |
| `C:\ProgramData\<Vendor>` | `/state/<id>/programdata/` |
| `C:\Users\<user>\AppData\Roaming\<Vendor>` | `/state/<id>/roaming/` |
| `C:\Users\<user>\AppData\Local\<Vendor>` | `/state/<id>/local/` |
| `C:\Users\<user>\Documents` | `/home/<user>/Documents/` (requires `cap.fs.*`) |
| `C:\Windows\System32` | `/system/win32/system32/` (read-only, our DLLs) |
| `C:\Windows\Temp`, `%TEMP%` | `/state/<id>/tmp/` |

Rules:

1. Unknown drive letters map to `E_PATH_NOT_FOUND`.
2. Path comparison is case-insensitive; the store preserves creation case.
3. `..` traversal is resolved inside the mapping root only.
4. Short (8.3) names are generated on demand and are stable for the lifetime of
   the file.

## 7. Registry

See [`registry.md`](registry.md). `HKLM` is system-owned and requires
`cap.system.registry`; `HKCU` is per-application state. Registry writes that the
manifest did not anticipate are redirected into the application's state layer
and marked "virtualised", so uninstall removes them.

## 8. Window, input and theming bridge

- `user32` creates surfaces through `ofs-comp` using `xdg-shell`; each top-level
  HWND owns one surface.
- DPI: the system scale factor is presented through `GetDpiForWindow`; Per-Monitor-V2
  awareness is emulated.
- Input: keyboard and pointer events arrive as Wayland events and are converted
  into `WM_KEYDOWN`, `WM_MOUSEMOVE`, and friends; IME support maps to text-input.
- Clipboard, drag and drop use the native Wayland data device so Windows
  applications interoperate with native ones.
- Theming: `uxtheme` maps to the OFS theme engine; Windows applications follow
  dark/light mode.

## 9. Installers (W5)

- `.msi`: `msiexec` executes install sequences with a restricted action set.
  Custom actions that run arbitrary binaries are permitted only with
  `cap.fs.exec` inside the package's own directory.
- `.msix`/AppX: converted at install time into a `.ofs` package; the virtual
  filesystem and registry redirection are discarded and replaced with OFS
  equivalents.
- Every installer run is preceded by a snapshot so a failed install is
  reversible.

## 10. Compatibility levels reported to the store

| Level | Meaning |
|---|---|
| `W1` | console application runs |
| `W2` | console application with file and process APIs runs |
| `W3` | GUI window appears and responds |
| `W4` | GUI application with common controls and COM runs |
| `W5` | installer completes |
| `W6` | 32-bit application runs under WoW64 |
| `W7` | Direct3D application renders |
| `W8` | batch and PowerShell script support |

## 11. Compliance tests

| ID | Test |
|---|---|
| `[win/3.5]` | non-GUI/console subsystem rejected with a clear error |
| `[win/3.6]` | missing DLL reported as `E_UNSUPPORTED_DLL` |
| `[win/4.x]` | per-group tests using small purpose-built PE binaries |
| `[win/6.3]` | traversal outside mapping root returns `E_PATH_NOT_FOUND` |
| `[win/7.2]` | registry writes outside manifest are virtualised and removed on uninstall |
| `[win/8.3]` | clipboard interop between a PE app and a Wayland client |
