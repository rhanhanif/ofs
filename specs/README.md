# Specifications

Normative documents. Code must match these documents; where it cannot, the
document changes first.

## Rules

1. **Versioning.** Each spec carries `Version` and `Status`
   (`draft`, `stable`, `deprecated`). Breaking changes bump the major version.
2. **Normative language.** `MUST`, `MUST NOT`, `SHOULD`, `MAY` follow RFC 2119.
3. **One contract, one test.** Every normative requirement is traceable to a
   test in `tests/` tagged with the spec identifier and requirement number,
   for example `[linabi/3.4]`.
4. **No silent expansion.** Implementing an unlisted syscall, ioctl or symbol
   requires a spec change in the same pull request.

## Index

| Spec | Scope | Status |
|---|---|---|
| [`boot-protocol.md`](boot-protocol.md) | Bootloader to kernel handoff, boot info block, memory map | draft |
| [`address-space.md`](address-space.md) | Kernel virtual layout, direct map, mapping and frame rules | draft |
| [`interrupts.md`](interrupts.md) | PIC/APIC setup, ACPI MADT discovery, IO APIC routing, timer and tick rules | draft |
| [`keyboard.md`](keyboard.md) | PS/2 8042 controller, scancode sets, the keyboard ring buffer | draft |
| [`tty.md`](tty.md) | `tty_read`/`tty_write`, blocking for input, waking a reader, the shell | draft |
| [`heap.md`](heap.md) | Kernel heap window, block format, alignment and coalescing rules | draft |
| [`user-mode.md`](user-mode.md) | Ring 3 entry and exit, ELF64 loading, the syscall entry path | draft |
| [`scheduler.md`](scheduler.md) | Per-process address spaces, kernel stacks, preemptive round-robin | draft |
| [`process-lifecycle.md`](process-lifecycle.md) | `proc_fork`, `proc_wait`, blocking inside a syscall, zombies | draft |
| [`exec.md`](exec.md) | `proc_exec`: replacing a process's image, argument passing | draft |
| [`ramfs.md`](ramfs.md) | Flat in-memory namespace, handles, `file_*` calls | draft |
| [`pipe.md`](pipe.md) | Anonymous pipes: the ring, the end counts, blocking and end of file | draft |
| [`shell.md`](shell.md) | The shell's line, its four commands, and `proc_list` | draft |
| [`threads.md`](threads.md) | Threads: one process, several contexts, one address space | draft |
| [`cow.md`](cow.md) | Four-KiB pages, demand fill, pages shared until one side writes | draft |
| [`smp.md`](smp.md) | Four CPUs, per-CPU state, one kernel lock, AP bring-up | draft |
| [`vma.md`](vma.md) | A process's user memory as regions; `mmap`/`munmap`; faults over regions | draft |
| [`tickless.md`](tickless.md) | A TSC-backed clock and a one-shot, deadline-driven timer; idle without a tick | normative for P1 |
| [`block.md`](block.md) | Block devices, virtio-blk over modern PCI, the GPT partition table | draft |
| [`ofsfs.md`](ofsfs.md) | OFSFS v1 on-disk format: superblock, checksummed COW B-trees, snapshots, free space | draft |
| [`higher-half.md`](higher-half.md) | Kernel at `0xFFFF_FFFF_8000_0000`, no identity map | draft |
| [`syscall-ofs.md`](syscall-ofs.md) | Native syscall numbering and conventions | draft |
| [`linux-abi.md`](linux-abi.md) | Linux syscall coverage, personality rules, vDSO | draft |
| [`signals.md`](signals.md) | Linux signal calls, frames, masks, delivery, fault signals, fork/exec inheritance | normative |
| [`pkg-ofs.md`](pkg-ofs.md) | `.ofs` package container, manifest, signatures | draft |
| [`sandbox.md`](sandbox.md) | Capability names, namespace behaviour, syscall filter | draft |
| [`generations.md`](generations.md) | Store, profiles, garbage collection, rollback | draft |
| [`store-api.md`](store-api.md) | Store service interface and catalogue metadata | draft |
| [`win32-abi.md`](win32-abi.md) | PE loading, NT syscall subset, DLL status matrix | draft |
| [`registry.md`](registry.md) | Virtual Windows registry model | draft |
| [`bionic-abi.md`](bionic-abi.md) | Android bionic surface and process isolation | draft |
| [`wayland-shim.md`](wayland-shim.md) | libwayland, libdrm, libinput, libxkbcommon ABI subset | draft |

## Naming conventions used throughout

| Term | Meaning |
|---|---|
| **Core** | Code shipped as part of OFS, written by the project |
| **Payload** | Third-party programs OFS is designed to run (Plasma, `.exe`, `.apk`) |
| **Personality** | The ABI a process executes under (`OFS`, `LINUX`, `WIN32`, `BIONIC`) |
| **Capability** | An explicit, revocable permission token such as `cap.fs.read:/apps/x` |
| **Generation** | An immutable snapshot of the active package set |
| **Resource domain** | Kernel object that accounts and limits RAM/CPU/IO for a group of processes |
