# Kernel heap

Status: normative for phase P1.

## 1. Scope

The kernel's own allocator: the memory behind `Box`, `Vec` and every other type
that Rust's `alloc` crate wants to grow. It is not the userspace heap, and it is
not a page cache.

Out of scope: `mmap` for user processes, slab caches per object type, per-CPU
magazines, and reclaim. Those arrive with the VMA tree and are built on top of
this.

## 2. Why this exists

Everything after this point needs to grow something at runtime: the VMA tree,
the process table, the driver registry, the scheduler run queue. A kernel with no
heap pushes all of that into fixed-size static arrays and then discovers, on the
machine with the most devices, that the arrays were too small. The point of this
slice is to make that failure mode a clean allocation failure instead of a
compile-time guess.

## 3. Requirements

### 3.1 Address space

H1. The heap MUST occupy its own virtual window, not the direct map. Mapping
allocated frames into the direct map would make every heap block an alias of a
physical address that anything else can also reach.

H2. The window MUST be virtually contiguous as it grows, so that a block may span
two growth steps without the allocator having to know.

H3. The heap MUST grow in whole 2 MiB pages, because that is the only granularity
the kernel's page tables have. Growing by anything smaller would require 4 KiB
tables that do not exist yet.

H4. Frames backing the heap MUST be zeroed before use. A fresh block that returns
old memory is a data leak, and a kernel is the worst place for one.

H5. The heap MUST fail by returning null when it cannot grow. It MUST NOT panic
inside the allocator: an allocation failure during error reporting would turn a
recoverable condition into a triple fault.

H5a. The window MUST have an upper bound, so that a request the window can never
satisfy fails instead of growing until the machine runs out of frames.

H5b. The physical memory behind a chunk MUST be 2 MiB aligned and contiguous, and
the frame allocator MUST be the one to find such a run. Taking 512 arbitrary
4 KiB frames and mapping them as one 2 MiB page does not work: a huge-page entry
uses physical address bits 21 and up, so bits 12..20 must be zero. An unaligned
base either describes the wrong page or sets a reserved bit, and the CPU then
reports a page fault on an entry that reads as present. The page-table layer
MUST reject a misaligned huge page rather than mask the address quietly.

### 3.2 Block format

H6. Blocks MUST be 16-byte aligned and their sizes MUST be a multiple of 16, so
that any allocation returned to Rust satisfies `Layout::align` up to 16 without
special handling.

H7. Every block MUST carry a trailer that repeats its size, so the block before
a given one can be found in constant time. Coalescing that has to scan backwards
turns `free` into a quadratic operation on a fragmented heap.

H8. A free block adjacent to another free block MUST NOT exist outside the
allocator's critical section. Two adjacent free blocks are a bug, not a state.

H9. The sum of all block sizes MUST equal the size of the mapped window at all
times. Neither allocation nor freeing may lose or invent a byte.

### 3.3 Requests

H10. Alignment must be honoured for any power-of-two alignment a `Layout` can
express, not only up to 16. A request with a stricter alignment is served by
splitting a free block, not by rounding the request up and returning a
misaligned pointer.

H10a. A free block large enough for a request MUST NOT be rejected because the gap
in front of the aligned payload is too small to be a block of its own. The
allocator MUST move the payload forward until the gap is either empty or a block.
Rejecting the block instead still satisfies every other requirement in this
section — the request is served from a later block, or from a new chunk — so the
only visible symptom is a window that grows to its cap while being almost entirely
free. `specs/heap.md` §5 lists the assertion that catches it.

H11. A zero-sized allocation MUST return a non-null pointer that `dealloc`
accepts.

H12. Freeing a pointer the allocator did not hand out MUST be detected and
reported, not silently accepted.

H13. `GlobalAlloc::realloc` must preserve the contents it claims to preserve.

## 4. Design

```
0xFFFF_A000_0000_0000  heap window (grows upward, 2 MiB at a time, 256 MiB cap)
```

The window is a separate PML4 slot from the direct map at `0xFFFF_8000_...`, so a
heap pointer can never be mistaken for a physical address or vice versa.

Block layout:

```
 block        payload                      trailer
 |            |                            |
 +------------+----------------------------+--------+
 | size flags | user bytes ...             |  size  |
 +------------+----------------------------+--------+
 16 bytes                                 8 bytes
```

`size` counts the whole block including the header and the trailer, is a multiple
of 16, and is at least 32 — a header, eight usable bytes, and a trailer. The low
bit of `flags` is the free flag. Because the header is 16 bytes and blocks are
16-aligned, payloads are 16-aligned for free. A stricter alignment is served by
moving the payload forward to the next multiple, which turns the gap in front of it
into a free block of its own.

Allocation walks the blocks in address order (an implicit list) and takes the
first free block big enough. Freeing merges with the next block and with the previous
block, found through the trailer. This is the classic boundary-tag design: it
keeps `free` O(1) and pays O(n) on `alloc`, which is the right trade for a kernel
whose allocation rate is low and whose correctness matters more than throughput.

## 5. Verification

| Marker | Proves |
|---|---|
| `heap: window at` | H1, H2, H3 |
| `heap self test: N allocations, M frees, peak P live` | H6, H7 |
| `heap self test: N chunk(s) at start, M at end` | H10a |
| `heap self test: coalesced` | H8, H9 |
| `heap self test: alignment ok` | H10 |
| `heap self test: zero-sized ok` | H11 |
| `heap self test: realloc ok` | H13 |
| `frame allocator: huge page at` | H5b |
| `heap self test passed` | all of the above together |

H12 is not on this list, and cannot be: proving that a bad `free` is detected means
taking the panic path, and a panic halts the machine, so the same boot cannot then
report success. The check exists in the code and is reached by any build with the
bug; a recovery harness that can survive a deliberate panic is a P2 item.

The self test runs a deterministic pseudo-random sequence of allocations and
frees, writes a pattern into every block and verifies it before freeing, and
afterwards asserts that the whole arena is a single free block — which is only
true if every block was merged back correctly. Along the way it checks that the
peak number of live blocks is what the sequence implies, and that the window did
not grow: a heap that grows for a working set that fits is broken in a way that
every functional test still passes.
