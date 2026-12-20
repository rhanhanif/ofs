# Contributing to OFS

## Language

All code, comments, commit messages, documentation, specifications, issues and
pull requests are written in **English**. Local translations are kept outside
version control.

## Before you write code

1. Read [`README.md`](README.md) and [`docs/01-ARCHITECTURE.md`](docs/01-ARCHITECTURE.md).
2. Find the relevant contract in [`specs/`](specs/). If none exists, write the
   contract first (decision D15).
3. Check [`docs/07-DECISIONS.md`](docs/07-DECISIONS.md) — do not reopen settled
   decisions without new evidence.

## Non-negotiables

- **No third-party runtime dependencies.** Anything shipped in an OFS image is
  our code (decision D2). Build-time toolchains are the documented exception
  (D12).
- **Personality isolation.** A process has exactly one ABI personality. Never
  mix glibc, bionic or Win32 objects in one process.
- **Tests before features.** Every new syscall, ioctl, symbol or format rule
  needs a test tagged with its spec requirement, for example `[linabi/3.4]`.
- **Nothing lands that cannot boot.** If a change touches boot or kernel code,
  the QEMU smoke test must pass in both UEFI and BIOS modes.

## Commit style

```
<area>: <imperative summary>

<body: what changed and why, not how>

Spec: <spec-id>#<section>
Test: <test path or id>
```

Areas: `boot`, `kernel`, `mm`, `sched`, `vfs`, `ofsfs`, `init`, `services`,
`libc`, `linabi`, `win32`, `android`, `gfx`, `comp`, `x11`, `store`, `pkg`,
`docs`, `specs`, `ci`.

## Code style

| Language | Rules |
|---|---|
| Rust | `cargo fmt`, `cargo clippy -D warnings`, `unsafe` blocks carry a `// SAFETY:` comment |
| C | 4-space indent, no tabs, `-Wall -Wextra -Werror`, no implicit conversions |
| Assembly | one instruction per line, comment every non-obvious instruction |

## Reporting compatibility bugs

Include: application name and version, OFS version, personality, the exact
failing call (`strace`-like log from `ofs-trace`), and the expected behaviour.
Every fixed bug must gain a regression test under `tests/regress/`.
