# The higher half

Status: normative for phase P1.

## 1. Scope

Moving the kernel from the physical address it is loaded at to a virtual address in
the top two gigabytes of the address space, and deleting the identity map that has
carried it since the bootloader handed over.

Out of scope: kernel address space randomisation, per-CPU mappings, guard pages
between stacks, and the move of the user window. Those are P2 or later.

## 2. Why this exists

Every slice so far has run the kernel at its physical address. That worked because
the bootloader leaves a long-mode identity map of the first 4 GiB and because a
physical address and the virtual address the kernel used were the same number. The
convenience was not free:

- `ExitBootServices` does not promise that the firmware's page tables stay valid.
  A kernel that executes from them is trusting a contract nobody signed.
- Three separate bugs in the scheduler slice came from one mistake — treating a
  physical address as a pointer — and each of them *worked* for a while because of
  the identity map. A physical address that happens to be a valid virtual address
  is a bug that hides.
- The low half of the address space is where user programs live. A kernel image in
  the first megabyte sits in the middle of the region the loader wants to hand out,
  and the per-process window had to be carved around it.
- `paging::init` had to map the boot info block, the memory map and the loader's
  stack at their physical addresses, purely so that code which ran before the
  direct map could read them. Each of those is a permanent mapping of something
  that only matters for a millisecond.

After this slice the kernel has exactly two kinds of mapping: its own image in the
top half, and the direct map of all RAM above it. Nothing low is mapped at all, so
"physical address used as a pointer" stops being a bug that sometimes works and
becomes a page fault with a name on it.

## 3. Layout

```text
0x0000_0000_0040_0000 ..              per-process user window     user  (unchanged)
0xFFFF_8000_0000_0000 .. +physical    direct map of all RAM       kernel, RW, NX
0xFFFF_A000_0000_0000 ..              kernel heap                 kernel, RW, NX
0xFFFF_FFFF_8000_0000 .. _kernel_end  the kernel image            kernel, RWX today
```

`0xFFFF_FFFF_8000_0000` is the top 2 GiB of the canonical address space, 1 GiB
aligned, so one page-directory-pointer entry and one 1 GiB page directory cover the
whole kernel image with room to grow.

The kernel is linked at `KERNEL_BASE` and loaded at `KERNEL_LMA`:

| Name | Value | Why |
|---|---|---|
| `KERNEL_BASE` | `0xFFFF_FFFF_8000_0000` | top 2 GiB, 1 GiB aligned |
| `KERNEL_LMA` | `0x0000_0000_0020_0000` | 2 MiB, page aligned at both ends |
| `KERNEL_OFFSET` | `0xFFFF_FFFF_7FE0_0000` | `phys = virt - KERNEL_OFFSET` |

## 4. Requirements

### 4.1 Linking and loading

H1. Every byte of the kernel MUST be linked at `KERNEL_BASE + k` and loaded at
`KERNEL_LMA + k`, with the same `k`. The distance between the two MUST be a whole
number of 2 MiB pages, so a single 2 MiB mapping is congruent at both ends.

H2. `KERNEL_LMA` MUST be 2 MiB aligned. It was 1 MiB, and that is the reason this
requirement exists: a 2 MiB page-table entry keeps its physical base in bits 51:21, so
bits 20:12 of that address are *flags*, and a base of `0x100000` puts bit 20 — a
reserved bit in a huge-page entry — where the CPU expects the PAT bit and padding. The
mapping is then either a reserved-bit fault or the wrong page, and the kernel is
running on it, so the failure is a triple fault with no message.

H3. The ELF entry point MUST be `KERNEL_LMA`, not the linked address. The loaders
copy to `p_paddr` and jump to `e_entry`; neither can jump to a virtual address that
is not mapped yet.

H4. The first bytes at `KERNEL_LMA` MUST be the boot stub. It runs at its physical
address while being linked at its virtual one, so it MUST use only rip-relative
references and immediates. A single absolute reference to a static is a triple fault
with no message.

### 4.2 The boot stub

H5. The stub MUST build a page table of its own before it leaves low memory, and that
table MUST map, with 2 MiB pages: the kernel image at `KERNEL_BASE`, and the first
4 GiB of physical memory at `HHDM_BASE`. Nothing else.

H6. The stub MUST place its stacks and its tables in `.bss` and reach them through
the direct map once it has switched, never through their identity. Before the switch
the same bytes are reached rip-relative, which yields their physical addresses.

H7. The bytes that execute *and* the stack they use between building the tables and
arriving in the high half MUST be mapped at the address they are reached at.

H7a. The stub MUST switch to its own stack before loading `%cr3`. The loader's 16 KiB
stack is at a physical address the new tables do not map, so the first push after the
switch would fault in ring 0 with no way back.

H7b. The instruction immediately after `mov cr3` is fetched at its *physical* address,
because `%rip` still points there. The stub's own tables MUST therefore also
identity-map the low window it is running in — the image, including its stack — so
that control can reach the `jmp` that goes high. Only the high-half jump itself leaves
low memory; `paging::init` removes the identity window on the next `%cr3` load.

H8. The kernel's main stack MUST be part of the kernel image, so that it is mapped by
every address space for the rest of the machine's life.

### 4.3 Transition and steady state

H9. The boot info pointer arrives in `%rdi` as a physical address. It MUST be
converted to a direct-map address exactly once, in the stub, so that the whole kernel
sees an ordinary pointer.

H10. After the switch the kernel MUST NOT have any mapping below `HHDM_BASE` that is
not a user window. In particular the boot info block, the memory map and the loader's
stack MUST NOT be identity mapped.

H11. `paging::init` MUST build the final tables from the kernel's own pools: the image
at `KERNEL_BASE`, the direct map up to the top of physical memory, and the framebuffer
window if it lies outside the direct map's cap. It MUST NOT build an identity map.

H12. A page-table entry MUST hold the *physical* address of the table it names, and
the kernel MUST reach that table through the direct map. Writing a virtual address and
reading it back as a pointer is exactly the class of bug §2 describes.

H13. `%cr3` and every page-table address below it MUST be physical. Any helper that
returns a value meant for `%cr3` MUST say so.

H14. The kernel's own address range, for the panic dump's "is this a kernel address"
test, MUST be the virtual range `KERNEL_BASE .. kernel_end()`.

### 4.4 Verification

H15. A read of a low address that the kernel no longer maps MUST fault, and the fault
MUST be handled: this is the assertion that the identity map is gone, and it is the
one assertion that a passing boot cannot fake.

H16. Every other self test MUST still pass, including the two processes that reach the
same virtual address and the rogue that the CPU kills.

## 5. Verification

| Marker | Proves |
|---|---|
| `higher half: kernel linked at 0x…` | H1, H3 |
| `higher half: running at 0x…` | H1, H5 |
| `paging: own tables at 0x…` | H11, H13 |
| `paging: low memory unmapped` | H10, H15 |
| `free frames still free` / `frames returned` | H9, H11 — the direct map still works after the move |

The low-memory probe is a read of `0x0020_0000` — the address the kernel itself was
loaded at in the previous slice — armed with the same fault-recovery mechanism the
exception self test uses. If the identity map survived, the read succeeds and the
probe reports that instead of a fault.

### 5.1 How each was verified

Each assertion was checked by breaking the thing it asserts, then restored:

| Broken on purpose | Observed |
|---|---|
| leave the identity map in `paging::init` | `PANIC: the identity map survived: low memory is still readable` — the probe read instead of faulting |
| set `KERNEL_LMA` back to 1 MiB | exit status 0, no kernel output: bit 20 of the huge-page base is a reserved bit, so the first mapping is invalid and the jump triple faults |
| write the pool's virtual address into a table entry | `PANIC: unhandled cpu exception` in ring 0 on the first table walk that needed a new table |
| skip the stack switch before `%cr3` | exit status 0, no kernel output at all: the loader's stack is above the identity window and the first push faults into a triple fault |
| drop the stub's identity window (H7b) | exit status 0, no kernel output: the instruction fetch right after `%cr3` faults |
| copy the kernel's `PML4[0]` into a process space (the pre-move design) | the first process faults reading a nonsense physical address as a page table (`faulting address 0x7f53f000f000`) |

The two triple-fault cases produce no serial output on purpose — that is what "the
kernel triple faults with no message" looks like from outside, and it is why the
boot test asserts on QEMU's exit status rather than on the log alone.

With everything restored, all three boot paths (UEFI, BIOS, ISO) pass, the four
processes of the scheduler self test are preempted and reaped exactly as before,
and the low-memory probe faults as it must.

## 6. Deliberate limitations

- The kernel image is mapped as one flat range with a single permission set: the
  image is writable, and `W^X` for kernel text waits for P3, when the linker emits
  separate segments and `CR0.WP` has something to protect.
- The boot stub maps 4 GiB of direct map rather than what the firmware reports,
  because reading the memory map requires the direct map it is about to build.
  `paging::init` corrects this within the same boot.
- One kernel stack, in `.bss`. Per-CPU stacks arrive with SMP.
