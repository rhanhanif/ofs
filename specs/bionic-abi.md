# Bionic Personality (`bionic_abi`)

**Version:** 0.1 · **Status:** draft · **Applies to:** `libbionic`,
`ofs-artd`, `ofs-store`

## 1. Scope

Defines the Android process environment: which C library surface is provided,
how native libraries load, how ART is hosted, and which Android framework
services are replaced by OFS equivalents.

## 2. Isolation rule

A process with `personality = BIONIC`:

1. links only against `libbionic.so` and our bionic-compatible libraries;
2. MUST NOT resolve any `GLIBC_*` symbol; the loader rejects such imports with
   `ELIBBAD`;
3. receives Android semantics: Android `errno` numbers, Android `struct stat`
   layout, `__BIONIC__` feature macros, Android `pthread` behaviour;
4. sees `/system/lib64` mapped to `/system/android/lib64/`.

Mixing glibc and bionic objects inside one process is prohibited at the loader
level, because two libcs cannot coexist safely.

## 3. Provided library surface

| Library | Coverage target |
|---|---|
| `libc.so` (`libbionic`) | full libc surface used by NDK r26+ applications |
| `libm.so` | complete |
| `libdl.so` | `dlopen`/`dlsym`/`android_dlopen_ext`, namespace-aware |
| `liblog.so` | `__android_log_print`, `__android_log_write`, `ALOG*` |
| `libandroid.so` | `ANativeWindow`, `AAsset`, `ASensor` subset, `AConfiguration` |
| `libEGL.so`, `libGLESv2.so`, `libGLESv1_CM.so` | implemented by `ofs-egl`/`ofs-gles2` |
| `libOpenSLES.so`, `libaaudio.so` | thin wrappers over `ofs-audiod` |
| `libc++_shared.so` | our bionic-targeted C++ runtime |
| `libz.so` | our implementation |
| `libjnigraphics.so` | complete |
| `libnativehelper.so` | subset required by ART |

Explicitly absent in early phases: `libcamera2ndk`, `libmediandk`, `libvulkan`,
`libwebviewchromium`. Applications requiring them are marked `broken` in the
store rather than installed.

## 4. ART hosting

```
ofs-artd  (system service, personality BIONIC)
 ├─ loads libart.so + libartbase.so (AOSP sources, ported)
 ├─ owns the dex/odex store: /system/android/odex/<abi>/<hash>.odex
 ├─ forks app processes: each app gets a zygote-derived process
 └─ provides bridges to OFS services (see §6)
```

Requirements:

1. ART MUST be started once per ABI, with a shared zygote; per-application
   forking follows Android semantics (`fork` from a preloaded process).
2. AOT compilation (`ofs-dex`, dex2oat equivalent) runs at install time with a
   profile-guided re-compile on first launch.
3. If AOT fails, the interpreter MUST be used and the failure logged; the
   application still starts.
4. ART heap limits are derived from the resource domain (default 256 MB per
   application on 2 GB machines).

## 5. APK installation

1. Verify the APK signature (v2/v3 scheme) against the catalogue's trust set.
2. Parse `AndroidManifest.xml` (binary XML) for package name, SDK bounds, ABI,
   permissions and component list.
3. Reject or badge the package by permission mapping (§6.4).
4. Extract native libraries for `x86_64` only (v1), verify against the APK
   `lib` entries.
5. Run `ofs-dex` AOT compilation.
6. Produce the `.ofs` wrapper with `runtime = "android"`, capabilities derived
   from Android permissions, and launcher entries for activities with
   `android.intent.action.MAIN` + `LAUNCHER`.
7. Register content-provider and intent mappings in the OFS app database.

## 6. Service bridges

| Android service | OFS implementation |
|---|---|
| `SurfaceFlinger` | `ofs-comp` (buffer queue via `ANativeWindow`) |
| `AudioFlinger` | `ofs-audiod` (PulseAudio protocol underneath) |
| `PackageManager` | `ofs-store` adapter (install, list, resolve intents) |
| `ActivityManager` | `ofs-androidd` (task, lifecycle, back stack) |
| `WindowManager` | `ofs-comp` window rules, DPI from the compositor |
| `ContentService` (Contacts, MediaStore, Settings) | OFS services with Android-shaped providers |
| `InputManager` | Wayland input events translated to Android `MotionEvent`/`KeyEvent` |
| `NotificationManager` | OFS notification service |
| `LocationManager` | absent in v1; applications requesting it are badged |
| `SensorManager` | absent until drivers exist; badged |
| `Bluetooth` | absent in v1 |
| `Telephony`/`SmsManager` | absent; applications requiring them are badged |

### 6.4 Permission mapping

| Android permission | OFS capability |
|---|---|
| `INTERNET` | `cap.net.out` |
| `ACCESS_NETWORK_STATE` | `cap.net.state` |
| `READ_EXTERNAL_STORAGE` | portal-mediated file access (no blanket grant) |
| `WRITE_EXTERNAL_STORAGE` | portal-mediated write |
| `CAMERA` | `cap.camera.capture` |
| `RECORD_AUDIO` | `cap.audio.record` |
| `ACCESS_FINE_LOCATION` | unmapped in v1 → badge "limited" |
| `READ_CONTACTS` | portal-mediated provider access |
| `POST_NOTIFICATIONS` | `cap.ipc.notifications` |

Applications whose manifest requests an unmapped critical permission are
installed but badged, never silently granted.

## 7. Graphics path

- `ANativeWindow` wraps a Wayland surface owned by `ofs-comp`.
- `EGLSurface` from `ofs-egl` binds to that window; buffers are shared with the
  compositor without copies (`linux-dmabuf` when hardware buffers exist,
  `wl_shm` otherwise).
- Frame timing: `Choreographer` maps to compositor frame callbacks.

## 8. Requirements

1. A `BIONIC` process MUST NOT be able to `dlopen` a glibc-linked `.so`; the
   loader verifies `DT_NEEDED` entries against the bionic allow list.
2. ART MUST NOT be able to reach `/system` directly; its capabilities are the
   minimum needed to serve applications.
3. Every badged application MUST display the badge in the store and in the
   launcher's application info page.
4. Crash reports from ART MUST be captured and attributed to the application id.

## 9. Compliance tests

| ID | Test |
|---|---|
| `[bionic/2.2]` | glibc-linked `.so` refused with `ELIBBAD` |
| `[bionic/3.1]` | NDK smoke test binary using libc/libm/liblog/libandroid runs |
| `[bionic/4.2]` | AOT failure falls back to interpreter and app starts |
| `[bionic/5.3]` | package requiring unmapped permission is badged, not granted |
| `[bionic/7.2]` | zero-copy frame path verified by buffer identity check |
| `[bionic/9.1]` | two applications cannot see each other's `/state` |
