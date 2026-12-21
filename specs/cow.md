# Pages Shared Until Written

Status: normative for phase P1.

## 1. Scope

Three changes to the user window that only make sense together:

- **Four-kilobyte pages.** A window slot stops being one 2 MiB huge page and
  becomes a page table of 512 pages.
- **Demand fill.** A page can be a promise instead of a frame: nothing is mapped,
  and the first access allocates and zeroes it.
- **Copy-on-write `fork`.** A fork stops copying and starts sharing the parent's
  pages read-only, copying one only when one of the two writes to it.

All three need the same thing, which is why they are one slice: a page-fault
handler that can tell "this page is a promise or a shared copy, and here is what
it should become" from "this pointer is wrong, and the process should die".

Out of scope: a VMA tree, `mmap`/`munmap`, file-backed pages, a page cache, and
swapping. Those are P2. §6 says what is deliberately not here and why.

## 2. Why this exists

`fork` copied the parent's whole window: 6 MiB per call, three huge pages
deep-copied one after another, and a `.bss`-free program still paid for two of
them. Every process cost 6 MiB of frames whether it used them or not — six
thousand times what the program's bytes weigh. On the 2 GB machine this kernel is
meant to run on, that is the difference between eight processes and a desktop:
Plasma starts threads and processes before it draws anything.

The copy was also a lie about what a fork is. A fork creates a second name for the
same memory; the memory becomes two only when one side writes. Paying for the
second copy at fork time is paying for a write that usually never comes — the
common case, `exec` in the child, discards it immediately.

Granularity is what makes the promise worth anything. With 2 MiB huge pages, a
"promise" would be filled by the first stack push and save nothing, because a
program always touches its stack. At 4 KiB, the pages a program touches are pages
it wrote, and the rest of the 2 MiB is not allocated at all: a 3 KiB program costs
three pages, not six mebibytes.

## 3. Model

### 3.1 A slot is a page table

The window is three 2 MiB slots (`specs/address-space.md` §2), each now a page
table of 512 four-KiB entries. A slot with no pages has no page table, so a slot
that is only promised costs nothing until its first fill allocates the table it
goes into.

The three slots are what this document was written against and what its tests
were proved on. [`vma.md`](vma.md) replaces them with a list of regions — the same
page states, a general container — because `mmap` needs ranges the kernel did not
choose. Where this document says "slot", read "region": the states, the copy rules
and the counters are unchanged. The word survives here because the break rows in
§5.1 were recorded against the slot-shaped code, and rewriting history to match
the newer structure would make them unreadable.

### 3.2 A page has a state, not just a frame

| State | Page-table entry | Owns a frame? |
|---|---|---|
| `Absent` | no entry | no |
| `Promise` | no entry; permissions recorded in the state | no, until filled |
| `Private` | present, with these permissions | yes, alone |
| `Shared` | present, read-only | one reference among several |

`Shared` records the permissions a *private* copy would have: writable or not,
executable or not. The entry is always read-only, because the frame is visible to
another space; the recorded `writable` is what decides whether a write copies the
page or is a permission violation (§4.1 C4). A shared **code** page keeps
`writable: false`, so a write to it is the second case and kills the process
instead of copying it — the shared bit is about ownership, and the recorded bit is
about what the segment allowed.

### 3.3 Frames are counted, not owned

Every 4 KiB frame the allocator hands out starts with a reference count of one.
A count above one means several spaces map it and every mapping is read-only.
The count belongs to the frame, not to an address space, because the frame
outlives any one space and has to be freed exactly once, by whichever space drops
the last reference. `free` refuses a frame whose count is not one, so a shared
frame cannot be returned through the wrong door.

The count is one byte per 4 KiB frame, sized by the top of physical memory: two
mebibytes of static storage for 8 GiB, the same bet the allocator's bitmap makes
(`specs/address-space.md` §6).

### 3.4 The fault is the third state

A ring-3 `#PF` carries three facts: the faulting address in `%cr2`, whether the
page was present, and whether the access was a write. Those decide everything:

| Present | Write | Page state | What happens |
|---|---|---|---|
| no | any | `Promise` | allocate, zero, map with the recorded permissions, resume |
| yes | yes | `Shared`, writable | allocate, copy, map private and writable, drop the old reference, resume |
| yes | yes | `Shared`, not writable | the program wrote to code: report and end the process |
| yes | any | `Private` | a write to read-only private memory, or a fault the state does not explain: report and end the process |
| no | any | `Absent` | the page belongs to no segment of this process: report and end the process |
| any | any | outside every slot | not this process's memory at all: report and end the process |

A fault the handler serves resumes the instruction that faulted, which is what
makes a fill and a copy invisible to the program. A fault it does not serve is
reported with the vector, the address and the error code, and ends the process,
exactly as every other ring-3 fault does.

## 4. Requirements

### 4.1 Four-kilobyte pages

P1. A window slot MUST be a page table of 512 four-KiB pages, not one 2 MiB
    mapping.

P2. The loader MUST map only the pages a segment's `p_memsz` covers. A page past
    the end of every segment MUST NOT be mapped, so reading it faults instead of
    returning a page of zeroes that hides the bug.

P3. An address the window does not cover MUST end the process: inside a slot, a
    page no segment claims is `Absent`; outside every slot it is not the
    process's memory at all. Neither is a promise, and neither is filled.

P4. The kernel MUST treat a promised page as memory the process owns when it
    validates a user pointer, and MUST fill it before reading it *and* before
    writing it: a fault at CPL 0 is a kernel panic, on memory the program is
    entitled to. A write MUST also make the page private first when it is shared,
    because the program asked for the write and the kernel is not allowed to
    write a frame another space can see.

### 4.2 Copy-on-write `fork`

C1. `fork` MUST map the parent's `Private` pages in the child as `Shared`: the
    same frame, no copy, and one more reference. The parent's entry MUST become
    read-only in the same pass. A `Promise` MUST be copied as a promise.

C2. `fork` MUST allocate no page frame. The only frames it may take are the
    three tables of the new space and one page table per slot that has pages.

C3. A `Shared` page MUST be read-only in every space that maps it.

C4. A write to a `Shared` page that records `writable` MUST be served by a
    private copy: allocate, copy the 4 KiB, map private and writable in the
    faulting space only, drop the old reference. The same MUST happen when the
    kernel itself writes into a shared page on the program's behalf: the program
    asked for the write, and the kernel is not allowed to write a page another
    space can see.

C5. A frame MUST return to the allocator exactly when its count reaches zero,
    and only then. Destroying an address space MUST drop one reference per page
    it maps.

C6. `destroy` of the last space MUST leave the allocator exactly as it was
    before the first space was created, so a test can compare free frame counts.

C7. The kernel MUST keep its own rule about who may write: `CR0.WP` is set
    (`specs/address-space.md` AS/4.2), so the kernel cannot write a read-only
    user page through the process's tables even at CPL 0. Every kernel write to
    a user page therefore goes through the direct map, to a frame the kernel has
    just made the process's own.

### 4.3 Demand fill

D1. The stack slot of a new process MUST be created as a promise, by `create`
    and by `exec`: no frame is taken and none is zeroed. `exec` MAY fill the
    pages it writes the argument block into, because the kernel cannot write
    into a page that is not there; those fills are reported like any other
    (D5).

D2. The first access to a promised page, read or write, MUST be served by the
    fault path: a frame is allocated, zeroed, mapped with the recorded
    permissions, and the faulting instruction is resumed. A read must be enough
    to fill it, because a program may read a stack page before it writes one.

D3. `fork` MUST copy a promise as a promise: neither side allocates the frame
    until it touches the page, and a child that exits without touching its stack
    costs its parent nothing.

D4. A promise MUST be filled at most once per space: the second access finds a
    present page and no fault at all.

D5. The kernel MUST count the pages shared, copied and filled, and every fill
    and every copy MUST have a line in the log with the address, the process and
    the frame. There are three paths that give a process a page — the fault, a
    syscall's buffer, and `exec`'s argument block — and all three MUST report
    through the same counter and the same line, so a run can be compared with what
    a program says about its memory and a page that arrived is a page a reader can
    account for.

## 5. Verification

| Marker | Proves |
|---|---|
| `cow: the child read the page its parent wrote` | C1, C3, D4 |
| `cow: the child's write did not reach the parent` | C4 |
| `cow: the parent's write after the child's did not reach the child` | C4 |
| `cow: the child's stack came back with the value it left there` | C1, D1, D2, D3 |
| `[ofs-kernel] sched: pid N shares M frame(s) with pid P` | C1 |
| `[ofs-kernel] sched: cow: page 0x… copied for pid N` | C4, D5 |
| `[ofs-kernel] sched: cow: page 0x… filled for pid N` | D2, D5 |
| `[ofs-kernel] sched: cow: page 0x9fd000 filled for pid 28` | P4 (a syscall's buffer, on a page nothing had touched) |
| `ok exec filled the argument block page and said so` (the page arrives twice for pid 8) | D5 (`exec`'s argument block) |
| `[ofs-kernel] sched: N frame(s) shared, M copied, K filled` | C4, D5 |
| `[ofs-kernel] sched: fork took N frame(s), all of them tables` | C2 |
| `pagefault: reading a page no segment covers` and `address 0x7f0000` | P2, P3 |
| `pagefault: reading an address outside the window` and `address 0xc00000` | P3 |
| no `pagefault: a page no segment covers was mapped` | P2, P3 |
| no `pagefault: an address outside the window was served` | P3 |
| `[ofs-kernel] cow self test passed` | all of the above |
| `[ofs-user pid N] unmapped pointer returned EFAULT` | P3, P4 (`user-mode.md` U-series, unchanged) |

The claims that cannot be read out of a program are asserted in `cow_self_test`:
that a fork took no page frame, that both sides copied the one page they wrote and
no other, that exactly three pages were filled and each was a page the program can
name, and that every frame came back when the last space was destroyed. The two
programs that fault on purpose print a line and then stop, so what became of them
is read from the kernel's side: one fault each, vector 14, no page filled for the
fault itself, and the two lines they would print if they survived must be absent.

### 5.1 How each was verified

Each assertion is checked by breaking the thing it asserts and confirming the boot
test fails, recorded with what the run said. `P3b` is the second half of P3 — the
address outside every slot, as opposed to a page inside one — and is listed
separately because it is a different branch of the handler and a different
program.

| Requirement | Break | The run said |
|---|---|---|
| P1 | `AddressSpace::locate` answers every address with slot 0, page 0 | `FAIL [ofs-user pid 1] data page is still mine after preemption` (×3), `PANIC: the three well-behaved processes did not all exit` |
| P2 | map the whole slot of every segment, not just `memsz` | `FAIL [ofs-kernel] sched: pid 6 shares 3 frame(s) with pid 5`, `FAIL 1024 shared, 2 copied, 3 filled`, `FAIL [ofs-user pid 29] pagefault: reading a page no segment covers`, `FAIL address 0x00000000007f0000` |
| C1 | copy the parent's private pages into the child instead of sharing them | `FAIL [ofs-kernel] sched: pid 5 forked: pid 6 in slot 1, code `, `FAIL [ofs-kernel] sched: pid 6 shares 3 frame(s) with pid 5`, `PANIC: fork took a frame that is not a page table` |
| C2 | let `fork` allocate a frame and keep it | `FAIL [ofs-kernel] sched: fork and wait self test passed`, `FAIL [ofs-user pid 28] cow: the child read the page its parent wrote`, `PANIC: the fork test leaked frames` |
| C3 | leave the parent's entry writable after sharing it | `FAIL [ofs-user pid 6] child says the copy is a copy`, `PANIC: fork left the parent's page writable` |
| C4 | resume the faulting write without copying the page | `FAIL [ofs-user pid 5] wait returned the child's pid and status`, `FAIL [ofs-kernel] sched: pid 6 exited with status 66` |
| C4 (kernel) | `proc_wait` writes the status without making the page private first | `FAIL [ofs-user pid 5] wait returned the child's pid and status`, `PANIC: a fork test process reported a failed check` |
| C5 | `destroy` releases a shared frame once per reference instead of once | `FAIL [ofs-user pid 28] cow: the child read the page its parent wrote`, `PANIC: releasing a frame that is not allocated` — the first space to drop a shared frame returns it, and the second space's destroy finds a frame the allocator no longer owns |
| C6 | `destroy` leaks one frame per space | `FAIL [ofs-kernel] sched: frames returned, `, `PANIC: the scheduler leaked frames` |
| D1 | allocate the stack frames in `create` instead of promising them | `FAIL 514 shared, 4 copied, 0 filled`, `PANIC: the cow test did not copy one page for each side` |
| D2 | refuse the fault on a promised page | `FAIL [ofs-user pid 1] data page is still mine after preemption` (×3), `PANIC: the three well-behaved processes did not all exit` |
| D3 | fill the promise in `clone_space`, so both sides get a frame | `FAIL [ofs-user pid 6] child says the copy is a copy`, `PANIC: fork took a frame that is not a page table` |
| D4 | count a fill for a page that was already present | `FAIL 3 shared, 2 copied, 8 filled`, `FAIL [ofs-kernel] cow self test passed`, `PANIC: the cow test did not fill exactly the pages it touched` |
| D5 (`exec`) | drop the report from `exec`'s argument block write | `FAIL the argument block page was filled 1 time(s), not 2` |
| D5 | report a page without saying whether it was filled or copied | `FAIL [ofs-kernel] sched: cow: page 0x0000000000601000 copied for pid 28`, `FAIL [ofs-kernel] sched: cow: page 0x00000000009fe000 filled for pid 27`, `FAIL [ofs-kernel] sched: cow: page 0x00000000009fd000 filled for pid 28` |
| P3 | answer an absent page with a fresh zeroed page | `FAIL pagefault: a page no segment covers was mapped (present, and it must not be)`, `PANIC: a page the window does not cover did not end the process` |
| P3b | serve a fault whose address is outside every slot | `FAIL address 0x0000000000c00000`, `FAIL QEMU exit status 124 (expected 33 from isa-debug-exit 0x10)` — the instruction that faulted was resumed and faulted again, forever, so the run timed out instead of ending |
| P4 (read) | drop the fill from `user_bytes` | `FAIL [ofs-kernel] sched: cow: page 0x00000000009fd000 filled for pid 28`, `PANIC: deadlock: nothing can run while a context waits` |
| P4 (write) | drop the fill from `user_bytes_mut` | `FAIL [ofs-user pid 28] cow: the child read the page its parent wrote`, `PANIC: the pipe test reported a failed check` |

One of these was caught by a test other than the one the requirement belongs to:
the write half of P4 by the `pipe` test, because a pipe's buffer is a user pointer
like any other. That is the point of running the whole suite after every break —
the promise is not held by one program.

A panic ends the run, so every marker asserted *after* the one that broke is
missing from the log and shows up as a `FAIL` too. The table lists the first test
that noticed and the panic, not the markers that never got a chance to print.

Four of the first attempts changed nothing at all, and each was fixed rather than
recorded as a pass:

- *A fault outside every slot* had no program that took one, so filling it or not
  could not be seen. `pageoutside.asm` exists because of that, and P3b is a row of
  its own; the old break also aimed at slot 0 page 0, which is the code page, so
  even with a program the process would still have died — the break now serves the
  fault, which is the only version of the mistake a run can distinguish.
- *An absent page* was broken by filling it and then still returning `false`.
  Nothing differed, because the answer was the same. The break now answers the
  fault, and `pagegap.asm` is what notices.
- *A fill counted for a page that was already there* was invisible because the test
  only required `filled >= 2`. The count is now exact, three pages the program can
  name, and the break moves it.
- *A copy reported without saying what it was* removed one print, while the other
  path printed the same words, so the marker still matched. Both paths now go
  through one reporter, and the break empties it.

## 6. Deliberate limitations

- No VMA tree, no `mmap`, no `munmap`. The window is three fixed slots, and a
  page state is a property of a slot rather than of a range.
- No file-backed pages and no page cache: a code or data page is still copied out
  of the image at load time, because the image's bytes are needed at the entry
  point anyway and a promise would have to keep the file alive.
- No swap, no reclaim, no memory pressure policy. A shared frame stays where it
  is until the last space drops it.
- No permission upgrades: a page that is read-only in a private space stays
  read-only, and a write to it is a fault the process does not survive. Code that
  wants to write itself would need `mprotect`, which is P2 with `mmap`.
- Four KiB is the only page size below the kernel's own 2 MiB mappings. The
  kernel image, the direct map and the heap are still mapped huge; only the user
  window is fine-grained, because that is where a program's footprint is decided.
- The reference count is one byte, which caps a frame at 255 spaces. Eight slots
  of table make that unreachable, and a wider count is what a second CPU would
  want, not this slice.
- A promise is only ever a stack. Making a code page a promise would mean holding
  the image, which the second item above refuses on purpose.
- `exec` fills the stack pages its argument block lands in. An argument list big
  enough to cross a page boundary fills more than one, which is correct and is
  the only case where a program's first stack page is not the first it uses
  beforehand — and the only fill a program does not ask for.
