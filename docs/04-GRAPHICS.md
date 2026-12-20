# 04 — Graphics, Compositor, Desktop

Goal: get a picture on screen **on any GPU** (including Intel HD 3000/4000 and
AMD OLAND), then raise acceleration step by step until KDE Plasma 6 and
Windows/Android applications can be displayed.

Decision **D7** makes Plasma 6 the primary desktop target. There is therefore
no native desktop shell to fall back on: the graphics stack is proven with
focused test clients, then Qt, then KWin.

## 1. Graphics tiers (T0–T3)

The most important decision for old hardware: **do not wait for GPU drivers to
have a working display**.

| Tier | Name | Mechanism | Hardware that works | Performance |
|---|---|---|---|---|
| T0 | `efifb` | Framebuffer from UEFI GOP / VBE; memory copy | **every** x86_64 machine | enough for 2D |
| T1 | `ofs-kms` generic | Mode already set by firmware; dumb buffers, page flip, vblank | every GPU with GOP support | smooth 2D |
| T2 | `i915` / `amdgpu` KMS subset | Our own kernel drivers: modeset, planes, cursor, page flip, 2D blit | HD 3000/4000, OLAND, many others | very smooth 2D |
| T3 | 3D acceleration | `ofs-gles2` hardware backend, later driver-level 3D | long-term target | 3D |

Project rule: **every tier must be able to run a full session**. T3 only adds
speed; it is never a requirement.

## 2. DRM/KMS uAPI in the kernel

Linux graphics clients (`libdrm`, Mesa, KWin, Qt) call DRM `ioctl`s. Research
confirms that modern Mesa drivers (iris, radv, anv) do not always go through
`libdrm` — they issue kernel ioctls directly. The OFS kernel must therefore
provide the uAPI **identically**, not approximately.

Implemented subset (what KWin plus GLES needs):

| Group | ioctl | Tier |
|---|---|---|
| Device | `GET_VERSION`, `GET_CAP`, `SET_CLIENT_NAME`, `GEM_CLOSE` | T1 |
| Dumb buffers | `MODE_CREATE_DUMB`, `MODE_MAP_DUMB`, `MODE_DESTROY_DUMB` | T1 |
| KMS | `MODE_GETRESOURCES`, `GETCONNECTOR`, `GETENCODER`, `GETCRTC`, `GETFB2`, `ADDFB2`, atomic `MODE_ATOMIC` (commit and `TEST_ONLY`), `PAGE_FLIP` plus events | T1/T2 |
| Sync | `SYNCOBJ_CREATE`/`DESTROY`, timeline subset | T2 |
| Prime | `PRIME_HANDLE_TO_FD`, `PRIME_FD_TO_HANDLE` (zero-copy between processes) | T2 |
| Driver specific | the `I915_*` / `AMDGPU_*` requests used by GLES | T3 |

Device nodes: `/dev/dri/card0` (KMS) and `/dev/dri/renderD128` (render node, for
sandboxed applications without display access).

Honest consequence: T3 with the real Intel driver means mirroring **hundreds of
i915 ioctls**. That is a project in itself, which is why T1/T2 are designed to
carry the entire UI.

## 3. `ofs-egl` + `ofs-gles2` — our own OpenGL

Qt 6 and KWin **require** OpenGL (at least GL 2.0 / GLES 2.0). Without it Plasma
cannot render. Since D2 forbids Mesa, we write the renderer ourselves.

- `ofs-egl`: EGL 1.4/1.5 subset — display, config, context, surfaces
  (window/pbuffer), `eglSwapBuffers`, `EGL_EXT_platform_base`,
  `EGL_KHR_image_base` (DMABUF import), `EGL_KHR_fence_sync`.
- `ofs-gles2`: full GLES 2.0 plus a GLES 3.0 subset:
  - GLSL ES compiler to an internal IR (no LLVM).
  - Shader execution: SIMD vector interpreter (SSE4/AVX2), light JIT later.
  - Rasteriser: tile/bin based, 4x MSAA, blending, depth/stencil, textures
    (2D, cubemap, mipmaps, ETC1/ETC2, RGBA8), FBO, vertex buffers.
  - Performance target: **UI 1080p ≥ 60 fps** on Ivy Bridge class CPU;
    simple 3D scenes at 720p ≥ 30 fps.
- Hardware backend (T3): `ofs-gles2-hw` issues minimal GPU commands (blit, fill)
  through the T2 driver; shaders stay software until real 3D drivers exist.

This also gives Android (GLES) and Windows (D3D translated to GLES) the same
renderer.

## 4. `ofs-comp` — compositor and Wayland server

| Feature | Protocol | Used by |
|---|---|---|
| Surfaces, subsurfaces | `wl_compositor`, `wl_subcompositor` | every toolkit |
| Windows | `xdg-shell` | Qt, GTK, Plasma |
| Buffers | `wl_shm`, `linux-dmabuf`, legacy `wl_drm` | Qt, KWin |
| Outputs | `wl_output`, `zxdg_output_v1` | HiDPI, multi-monitor |
| Input | `wl_seat`, `wl_pointer`, `wl_keyboard`, `wl_touch` | everything |
| Data | `wl_data_device` (clipboard, drag and drop) | everything |
| Decorations | `xdg-decoration`, `server-decoration` | Qt |
| Scaling | `wp_fractional_scale_v1`, `wp_viewporter` | Qt 6 HiDPI |
| Layer shell | `zwlr_layer_shell_v1` | Plasma panels |
| Capture | portal plus PipeWire-compatible stream | screenshot, screencast |
| Locking | `ext_session_lock_v1` | lock screen |

- Backends: T0/T1/T2 (dumb buffers or GBM-like allocation).
- Memory design: one ARGB canvas per output, SIMD compositing, damage tracking
  (only changed regions are redrawn) — this is what makes 2 GB machines
  comfortable.
- Compositor budget: **< 120 MB** for two 1080p outputs.

## 5. `ofs-ui` — toolkit (greeter, store, settings)

- Rust, retained mode, declarative (a light QML-like model).
- Theme engine: colour, radius, motion, dark/light, accessibility (contrast,
  scale).
- Widgets: windows, buttons, lists, text. Text requires `ofs-text`: our own font
  loading, shaping and rasterisation (FreeType is not available under D2).
- Used by `ofs-greeter`, `ofs-store` GUI, Settings, and diagnostics tools.

A minimal debugging shell (`desktop/shell`) exists for early bring-up, but it is
**not** a product surface: the desktop is Plasma 6.

## 6. KDE Plasma 6 — real prerequisites

| Plasma/KWin requirement | Provided by | Target phase |
|---|---|---|
| glibc ABI plus libstdc++ | `ofs-libc` L1/L2 | P4 |
| D-Bus (bus plus client) | `ofs-dbus` | P3 |
| logind (`org.freedesktop.login1`) | `ofs-logind` | P3 |
| udev plus uevent netlink | `ofs-udev` | P3 |
| libinput (ABI) | `libinput-ABI` (ours) | P4 |
| DRM/KMS plus GBM | kernel plus `libdrm-ABI` | P4 |
| EGL plus GLES2/GL (GL 2.0 minimum) | `ofs-egl` / `ofs-gles2` | P4 |
| libxkbcommon | `libxkbcommon-ABI` | P4 |
| fontconfig-like configuration plus rasteriser | `ofs-text`, `libfontconfig-ABI` | P4 |
| Wayland client and server libraries | `libwayland-ABI` | P4 |
| polkit | `ofs-polkit` | P4 |
| PulseAudio protocol | `ofs-audiod` | P4 |
| Qt 6 (Core/Gui/Widgets/Qml/Quick) | compiled against our ABI | P5 |
| KF6, KWin, Plasma | compiled | P5 |

Login flow: Plasma Login Manager is tightly bound to systemd, and shims are not
a guaranteed substitute. OFS uses `ofs-greeter`, which authenticates via
`ofs-logind` and then starts KWin as the session compositor.

## 7. X11 (`ofs-x11`)

Decision **D13**: the X11 server is written from scratch (no Xwayland payload).

- X11 server core protocol plus extensions: XRender, XKB, XTest, Xinerama,
  Composite, GLX (backed by `ofs-gles2`).
- X11 clients render into buffers that `ofs-comp` composites as ordinary
  Wayland surfaces, so old applications coexist with native Wayland clients.
- Scope control: only extensions that real applications request are
  implemented; a conformance suite (`tests/x11/`) drives the list.

## 8. Memory and performance budget (hard targets)

| Component | RAM | Notes |
|---|---|---|
| Kernel plus drivers | 60 MB | minimal page cache |
| `ofs-init` plus core services | 45 MB | dbus, logind, udev, audiod, netd |
| Compositor | 120 MB | 1080p, damage tracking |
| Greeter plus toolkit | 90 MB | only before session start |
| Store (idle) | 40 MB | |

Targets: Plasma session usable in **1.5 GB** (zram helps on 2 GB machines);
the system must reach `ofs-greeter` in **512 MB**.

## 9. Verification

- `tests/gfx/framebuffer` — every tier produces identical output (golden image).
- `tests/gfx/perf` — UI frame time p95 < 16 ms at 1080p on HD 4000.
- `tests/wl/conformance` — Wayland protocol subset suite passes.
- `tests/gl/conformance` — GLES 2.0 subset, pixel-exact.
- `tests/x11/` — X11 client compatibility suite.
