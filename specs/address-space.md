# Kernel Address Space

**Version:** 0.1 · **Status:** draft · **Applies to:** `ofs-kernel`,
`ofs-boot`, kernel drivers, `ofs-libc` (for the syscall-visible parts)

## 1. Scope

Defines the virtual address space the kernel builds for itself, the physical
direct map, and the rules every other part of the system follows when it needs
to touch physical memory. It exists because "we have page tables" is not enough:
drivers, the allocator and the future user-mode loader all need to agree on where
things live.

## 2. Layout

All addresses are virtual, canonical x86_64. Page sizes are given in the table;
the current implementation uses 2 MiB pages exclusively.

| Range | Size | Contents | Page size |
|---|---|---|---|
| `0x0000_0000_0000_0000` – `0x0000_7FFF_FFFF_FFFF` | 128 TiB | user space (per process, once user mode exists) | 4 KiB |
| `0x0000_0000_0000_0000` – `0x0000_0000_0040_0000` | 4 MiB | **temporary** identity map of the kernel image | 2 MiB |
| `0xFFFF_8000_0000_0000` – `0xFFFF_8000_0000_0000 + phys_top` | up to 64 GiB | direct map (HHDM) of physical memory | 2 MiB |
| `0xFFFF_FFFF_8000_0000` – `0xFFFF_FFFF_FFFF_FFFF` | 2 GiB | kernel text and data once the kernel is relocated (P2) | 2 MiB |

`phys_top` is the highest physical address reported by the boot memory map,
rounded up to 2 MiB, clamped to `[4 GiB, 64 GiB]`.

### 2.1 The identity map is temporary

The kernel is linked at physical `0x100000` and the loader jumps to that physical
address. The first instructions after the `mov cr3` that installs our own tables
must therefore still find code and stack at those addresses, so the kernel
identity-maps:

- `[0, kernel_phys_end)`, aligned out to 2 MiB — the image itself;
- the boot info block, one page;
- the memory map buffer, `mmap_count × mmap_entry_size` bytes;
- the current stack window: the 2 MiB slot containing `%rsp` plus one slot either
  side, because the loader's 16 KiB stack may straddle a slot boundary.

No other low memory is mapped. In particular the zero page stays unmapped, so a
`NULL` dereference faults instead of silently working.

Relocating the kernel to `0xFFFF_FFFF_8000_0000` requires a position-independent
trampoline and is scheduled for P2; the identity windows disappear in that
commit. Until then, code MUST NOT assume that an arbitrary low physical address
is readable after `mem::paging::init`.

## 3. Direct map (HHDM)

- Every byte of physical RAM the boot memory map describes is mapped at
  `HHDM_BASE + phys`, `HHDM_BASE = 0xFFFF_8000_0000_0000`.
- Mapping is `PRESENT | WRITABLE | NX`: the direct map is data. Executing from it
  is a bug and faults.
- MMIO, including the framebuffer, is reached through the same base. The
  framebuffer is mapped `WRITABLE | NX` as well; a driver that needs a
  write-combining mapping MUST create its own mapping and document it.
- `phys_to_virt(p) = HHDM_BASE + p` and `virt_to_phys(v) = v - HHDM_BASE` are the
  only supported translations. Both are total functions on mapped memory; passing
  an address outside the map is undefined, and callers that cannot prove the
  range MUST check against the memory map first.

## 4. Mapping rules

| Requirement | Rule |
|---|---|
| `AS/4.1` | The kernel MUST NOT execute from writable memory once W^X is enforced (P3). Today only the direct map is `NX`, and the identity map is executable because it holds the image. |
| `AS/4.2` | `CR0.WP` MUST be set, so ring 0 cannot write to pages marked read-only. |
| `AS/4.3` | `IA32_EFER.NXE` MUST be enabled before any table using the `NX` bit is loaded. |
| `AS/4.4` | Every table MUST be zeroed before use; stale entries are a security bug, not a style bug. |
| `AS/4.5` | A mapping whose physical range is not described by the boot memory map MUST NOT be created implicitly by a helper. MMIO is mapped explicitly, by the driver that owns it. |
| `AS/4.6` | The kernel's own tables use static pools (`mem::paging`), which caps the kernel's tables at 96 × 1 GiB of 2 MiB mappings. A process's tables come from the frame allocator and are reached through the direct map (`mem::address_space`); the layout in §2 does not change. |
| `AS/4.7` | Switching `CR3` MUST happen at an instruction whose code, stack and data operands are all mapped in the new tables. |
| `AS/4.8` | A physical address is not a pointer. Every page-table address reached outside the kernel image MUST go through `phys_to_virt`; with one space per process, `%cr3` and every entry below it are physical, and the direct map is the only way to read them. |
| `AS/4.9` | A process's space MUST contain every kernel top-level entry, verbatim, and MUST replace exactly one page directory: the one that holds the user window. |

## 5. Kernel stack

- Each process has its own kernel stack, taken from a 2 MiB arena divided into
  256 KiB slots and installed on every context switch into both `TSS.RSP0` and the
  syscall entry stack. The loader-provided 16 KiB stack is the kernel's own and is
  never used by a process.
- The stack the scheduler uses to reach a saved context is the process's own: a
  process that is not running has its interrupt frame at the top of it.
- The TSS carries three IST stacks of 16 KiB each: double fault (1), NMI (2) and
  machine check (3). A double fault that finds no IST stack raises a triple fault
  and resets the machine with no diagnostic, which is exactly the outcome
  `docs/02-KERNEL.md` forbids.
- `TSS.RSP0` MUST be set before the first transition from ring 3.

## 6. Physical frames

- Frame size is 4 KiB; the allocator bitmap covers physical memory up to 8 GiB.
  Machines with more RAM report the excess as unusable until the bitmap is
  replaced with a dynamic structure (P2).
- Page 0 and everything below 1 MiB is never handed out: real-mode data, the
  EBDA, option ROMs and the VGA window live there whatever the firmware claims.
- Freeing a frame twice, or freeing an address that is not frame-aligned, is a
  kernel bug and panics. Silent corruption of the bitmap costs more debugging
  time than the panic does.

## 7. Verification

| Check | Where |
|---|---|
| Boot info validates before any field is used | `kernel/src/bootinfo.rs`, `[boot/6]` |
| Direct map read-back of a usable frame matches the write | `mem::frame::self_test` |
| `virt_to_phys(phys_to_virt(p)) == p` | `mem::frame::self_test` |
| An unmapped canonical address faults and the handler recovers | `cpu::idt::self_test` |
| Text reaches the framebuffer (pixel count) | `console::self_test` |
| The translated map has at least one usable entry | `mem::frame::init` (fatal otherwise) |
| Two processes reach different physical memory at the same virtual address | `sched::self_test`, `[ofs-user pid N] data page is still mine after preemption` |
| The kernel is reachable in every process's space | every syscall made by a process, plus `page tables` in the final summary |
