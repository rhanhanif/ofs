# The User Address Space: Regions, `mmap` and `munmap`

**Version:** 0.1 · **Status:** draft · **Applies to:** `ofs-kernel`
(`mem::address_space`, `sched`, `user::elf`, `syscall`), `ofs-libc`

**Implementation state:** the container is in — regions, binary search, the region
walk through `fork`, `exec` and exit (V1–V3, V8–V14). `mmap`, `munmap` and the test
program behind V4–V7 are the next commit; until they land this document describes a
contract the kernel does not yet expose.

## 1. Scope

Defines how a process's user half is *described*: a list of regions, each with a
base, a length, a permission set and a kind; how a page fault finds the region that
owns an address; what `mmap` and `munmap` do to that list; and what `fork`, `exec`
and process exit do with it.

It replaces the three fixed window slots of [`cow.md`](cow.md) §3.1 — `0x400000`
code, `0x600000` data, `0x800000` stack. It does **not** replace the model of what
one page is (`Absent`, `Promise`, `Private`, `Shared`), which stays `cow.md`'s and
keeps its break-verified tests. The change is from "three ranges the kernel chose"
to "a list of ranges the process asked for", and the machinery that walks pages
becomes general instead of slot-shaped.

## 2. Why

Three fixed slots were enough while the only programs in the system were the test
images: the ELF loader knew exactly where a segment went, the stack was somewhere
else, and nothing ever asked for memory. Everything above P1 breaks that:

- `malloc` grows. A libc that cannot ask the kernel for pages has to carve them out
  of a fixed arena, which is a design decision taken on the libc's behalf by the
  kernel's data structures.
- A program reads a file. That is a mapping whose pages come from a file and are
  filled on fault, not zeroed.
- A process gives memory back. `munmap` has to be able to take a range away, and a
  slot-shaped address space cannot express "half of this slot is gone".
- A debugger, a loader and a fork of a large process all want to enumerate what a
  process has mapped. `slot_name(0) == "code"` is not an answer once the third
  mapping is an anonymous page.

The fixed slots also cost memory in the wrong way: `AddressSpace` carries
`[[Page; 512]; 3]` — 4 608 `Page` values, about 14 KiB — for every process,
whatever it maps.

## 3. Model

### 3.1 A region

```
Region {
    base:  u64,        // page-aligned, first address of the region
    pages: u32,        // length in 4 KiB pages; never zero
    write: bool,       // the region allows writes
    execute: bool,     // the region allows instruction fetch
    kind:  Kind,       // where the pages come from
    state: Vec<Page>,  // one per page, exactly `pages` long
}

enum Kind {
    Image,       // filled by the ELF loader from a segment
    Stack,       // promised: zeroed on first touch
    Anonymous,   // `mmap` MAP_ANONYMOUS: promised, zeroed on first touch
}
```

Read permission is not recorded because it is not a thing a page can refuse on
x86_64: an entry that is present is readable, and a process that must not read a
page must not have it mapped. `write` and `execute` are recorded per region and
copied into the page-table entry of every page in it, which is how the loader's
per-segment flags (`r-x`, `rw-`) reach the hardware.

`state` is `cow.md`'s `Page` per page, in a `Vec` sized to the region instead of a
fixed array. A space that maps 20 KiB carries 20 `Page` values, not 4 608.

### 3.2 The list is ordered and non-overlapping

The regions of one space are kept sorted by `base`, and the invariant is: no two
regions overlap, no region has zero pages, every `base` is page-aligned, and every
page in `[base, base + pages * 4 KiB)` lies inside the address space the tables
cover (§3.4). A violation is a kernel bug and panics with the address in the
message — the same rule the frame allocator follows for a double free.

`region_for(address)` is a binary search over `base`. The fault handler calls it on
every fault, so it must not walk the list.

### 3.3 A page is what `cow.md` says it is

| State | Meaning | Entry |
|---|---|---|
| `Absent` | a page of a region that has not been given a state — never observable at a fault, and an assertion if it is | none |
| `Promise` | the first touch fills it with a zeroed frame | none |
| `Private` | present, this space is the only owner | present, with the region's permissions |
| `Shared` | present in two or more spaces, read-only everywhere | present, read-only |

`Promise` is what makes a 2 MiB stack cost one page: the stack region of a new
process is promised in full and filled as it grows down (`cow.md` D1–D2).

### 3.4 Where regions may live

The low half of every space is one page-directory-pointer table; entry 0 names a
page directory whose 512 entries cover the first **1 GiB** of virtual addresses.
Regions must lie inside that gigabyte, and `mmap` that would place one outside it
fails with `-ENOMEM` rather than panicking. Extending the covered range (a second
page directory, up to 512 GiB) is a change to `mem::address_space::new` alone and
belongs to the slice that needs more than a gigabyte of user address space.

The image is loaded at `0x00400000`; the stack starts at `0x00800000` and grows
down; `mmap` allocates **downwards from `0x40000000`** (the top of the covered
gigabyte), which keeps anonymous mappings away from the image and the stack without
a free-list walk.

### 3.5 `mmap`

```
mmap(addr, len, prot, flags, fd, off) -> address, or -errno
```

- `len` is rounded up to whole pages; a `len` of zero is `-EINVAL`.
- `prot`: `PROT_READ` is implied by being mapped; `PROT_WRITE` and `PROT_EXEC` set
  the region's bits. A region with neither is `PROT_NONE`, which is legal and
  means "every access faults".
- `flags`: `MAP_ANONYMOUS` (required — a file-backed mapping is `-ENOSYS` until the
  slice that specifies it), and `MAP_FIXED` (see below).
- `addr == 0`: the kernel chooses, at the lowest address below the previous
  mapping. `addr != 0` **without** `MAP_FIXED` is `-EINVAL`: a hint that may be
  ignored is a promise the kernel cannot keep silently.
- `addr != 0` with `MAP_FIXED`: the range must be free, page-aligned and inside the
  covered gigabyte; anything else is `-ENOMEM`. A `MAP_FIXED` that would clobber
  an existing mapping does not unmap it; the caller asked for a specific address
  and the honest answer is "no".
- `fd` and `off` must be zero for `MAP_ANONYMOUS`.

Every page of a new anonymous region is `Promise`, so a 1 MiB mapping costs a
`Vec` of 256 `Page` values and nothing else until it is touched.

### 3.6 `munmap`

```
munmap(addr, len) -> 0, or -errno
```

- `addr` is page-aligned and `len` is rounded up; a range that starts or ends
  outside the caller's mappings is `-EINVAL` (not a partial success: half a
  `munmap` is a memory leak the caller cannot see).
- A range that covers a region entirely removes it; a range at either end shortens
  it; a range in the middle splits it in two. Partial ranges are why the list is a
  list of ranges and not a table of slots.
- Every present page in the removed range releases its frame, and the page-table
  entries are cleared. A page table whose 512 entries are all zero once the range
  is gone is freed and its page-directory entry cleared, so that a `mmap` /
  `munmap` pair leaves the frame count where it started (R12, `resilience.md`).

### 3.7 What a fault does with a region

| The fault | The region says | What happens |
|---|---|---|
| not present | `Promise` | allocate a zeroed frame, install it, resume |
| not present | no region | the process is killed: a wild pointer |
| write to a read-only entry | `Shared`, region writable | copy the page, make it `Private`, resume |
| write to a read-only entry | `Shared`, region not writable | kill: a write to shared code |
| write to a read-only entry | `Private` | kill: the region is read-only |
| instruction fetch | `Private`/`Shared` with `execute == false` | kill: the region is `NX` |
| anything else | — | kill |

The table is the whole contract between `mem::address_space` and the fault
handler, and it is `cow.md`'s table with "slot" replaced by "region".

### 3.8 `fork`

The child's region list is a copy of the parent's, page for page: `Promise` stays
`Promise`; `Private` becomes `Shared` in *both* spaces (the frame is retained, the
parent's entry loses its writable bit); `Shared` stays `Shared`. Nothing is copied
until one side writes (`cow.md` C1–C3). A child that could not be completed is
destroyed, which releases every reference it took.

### 3.9 `exec` and exit

`exec` builds a new space for the image and destroys the old one, so a region the
process mapped with `mmap` does not survive `exec`. There is no `MAP_INHERIT`
because nothing yet needs one, and a flag with no user is a flag with no test.

Process exit destroys the space: every mapped frame is released, every page table
freed.

### 3.10 What happens to `slot_name`

It goes. It existed because three fixed slots needed three names in a log line.
A region's log line carries its base and length instead, which is what a reader
needs when the third mapping is anonymous.

## 4. Requirements

| # | Requirement |
|---|---|
| V1 | A process's user memory MUST be described by an ordered, non-overlapping list of regions; every page of the low half MUST belong to at most one region. |
| V2 | `region_for(address)` MUST be logarithmic in the number of regions, because it runs on every page fault. |
| V3 | A region MUST carry its write and execute permissions, and every page installed from it MUST carry them in its page-table entry. |
| V4 | `mmap` MUST allocate a whole number of pages, MUST return the address it mapped, and MUST refuse a range outside the covered gigabyte with `-ENOMEM` rather than panicking. |
| V5 | An anonymous page MUST cost nothing until it is touched: `mmap` of N pages allocates no frames, and the first touch of each page allocates exactly one. |
| V6 | `munmap` MUST remove exactly the range asked for, splitting a region when the range is in its middle, and MUST release every frame in the range. |
| V7 | `munmap` MUST free a page table that becomes empty, so that `mmap` followed by `munmap` leaves the frame count unchanged. |
| V8 | A write to a `Shared` page of a writable region MUST copy it and leave both spaces intact; a write to a `Shared` page of a read-only region MUST kill the process. |
| V9 | A fault on an address outside every region MUST kill the process and MUST NOT be filled. |
| V10 | `fork` MUST copy the region list and share every present frame copy-on-write, with no frame copied at fork time. |
| V11 | `exec` MUST give the new image a region list built from its segments and MUST NOT carry over any mapping the old program made. |
| V12 | Process exit MUST release every frame and every page table the space owns. |
| V13 | Every region operation MUST preserve the invariant of V1; a violation MUST panic with the address in the message, not corrupt the table. |
| V14 | The address-space structure MUST cost memory proportional to what the process maps, not a fixed per-process array. |

## 5. Verification

`user/vm.asm`, one program, one boot, and the kernel's own counters:

| Marker | What it proves |
|---|---|
| `vm: mmap returned a page-aligned address in the mmap area` | V4, §3.4 |
| `vm: an untouched page costs no frame` | V5 (frame count before and after `mmap`, compared by the kernel) |
| `vm: writing N pages allocated exactly N frames` | V5 |
| `vm: a hole in the middle was really unmapped` | V6 (the read faults and the process is not killed — the range was checked by the fault handler) |
| `vm: munmap returned every frame it took` | V6, V7 |
| `vm: the child wrote its own copy` | V8, V10 (the parent reads its own value back) |
| `vm: a fault outside every mapping killed the process` | V9 (a second process does it, and its exit status is the fault) |
| `vm: the image still maps its own regions after the child ran` | V11, and that `fork`/`exec` did not disturb the image |

The kernel side of each is a counter: frames in use, page tables in use, regions in
the table of the process — printed before and after, and compared, exactly as the
stress run does (`resilience.md` R12).

## 6. Verification by breaking

To be filled as the slice proceeds; each row is a break that was applied, built,
booted and reverted, with what the run printed. The rows that a boot test cannot
reach will say so, as `resilience.md` §5.1 does.

| Requirement | Break | Result |
|---|---|---|

## 7. Deliberate limitations

- One page directory: 1 GiB of user address space. Enough for every program in
  P1 and P2; a second page directory per 1 GiB up to 512 GiB is a change to
  `AddressSpace::new` and nothing else, and it lands when a program needs it.
- No file-backed mappings and no swap. `MAP_ANONYMOUS` only, `-ENOSYS` otherwise.
  Both are a region kind and a fill rule, not a new structure; they are their own
  slice because each has a backing store to specify.
- No `mprotect`, no `MAP_SHARED`, no `MAP_GROWSDOWN`. A region's permissions are
  fixed when it is created; the stack's growth is the promised region, not a
  dynamic VMA.
- `munmap` never merges two adjacent regions back into one, so a program that maps
  and unmaps the same range repeatedly grows the list by at most one region per
  call. The list is bounded by the address space, not by the calls; a test that
  maps a million times is a test of `munmap`'s merging, which this slice does not
  claim.
- The region list is a `Vec` kept sorted, not a balanced tree. A binary search is
  what the fault path needs (V2); insertion is linear in the number of regions,
  which is the number of *mappings*, not of pages, and the only cost a tree would
  remove is a memmove of a few dozen bytes. The tree is specified by the roadmap
  line, and it lands when a program has hundreds of mappings and a measurement
  says so — not before, because a faster structure nobody can measure is code with
  no test.
