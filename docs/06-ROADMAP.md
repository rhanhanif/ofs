# 06 — Roadmap, Risks, Open Decisions

## 1. Scheduling principles

- Every phase has **testable acceptance criteria**, not "looks like it works".
- Every phase produces **something the owner can actually use**.
- Phases may overlap but never skip: Plasma before libc is a dead end.
- Specifications precede code (`specs/` is written first, per decision D16).

## 2. Phases

### P0 — Boot foundation (3–6 weeks)

| Work | Output |
|---|---|
| Repository skeleton, `ofs-build`, thin Makefile | `make iso` |
| CI: headless QEMU (UEFI and BIOS) on every commit | status badge |
| `boot/uefi`: own EFI application, GOP, memory map | "OFS boot" screen |
| `boot/bios`: MBR stage1 plus stage2, VBE | same on legacy BIOS |
| Long mode, early GDT/IDT, serial log, panic handler | readable serial log |
| `ofs-mkfs` plus disk image | `ofs.img` |

**Acceptance:** boots in QEMU UEFI, QEMU BIOS and a real laptop; clean shutdown.
**Demo:** identity screen with memory map and framebuffer info.

**Progress**

| Item | State |
|---|---|
| Repository, CI (headless QEMU: UEFI, BIOS, hybrid ISO) | done |
| `boot/uefi`: EFI application, ESP file access, ELF loader, boot info + CRC | done |
| Memory map translation to OFS entries, after `ExitBootServices` | done |
| Own GDT/TSS with IST stacks, own IDT, exception recovery, panic with dump | done |
| Own page tables with direct map, `NX`, `CR0.WP` | done |
| Physical frame allocator (bitmap, 8 GiB cap) | done |
| Framebuffer text console (5x7 font, doubled, mirrored to serial) | done |
| `boot/bios`: MBR stage1, stage2 (A20, unreal mode, E820, VBE, ELF, long mode) | done |
| CI matrix: UEFI, SeaBIOS and the hybrid ISO, three jobs on every push | done |
| `make iso` hybrid El Torito image (BIOS + UEFI from one file) | done |

P0 is complete against its written acceptance except for one item: the boot has
been proven in QEMU on both firmwares and from both media paths, but **not yet
on the physical laptop**. That check is manual and still owed. The `ofs-mkfs`
line from the plan table moves to P2, where the filesystem format is specified;
the P0 loaders are deliberately filesystem-free (the BIOS path addresses the
kernel by LBA), which is why P0 could finish without it.

### P1 — Useful minimum kernel (2–4 months)

Memory (paging, heap, demand paging, COW fork) · APIC, timers, SMP · scheduler ·
native syscalls · ELF loader · user mode · early `ofs-libc` · shell · ramfs ·
PS/2, serial and framebuffer console.

**Progress**

| Item | State |
|---|---|
| 8259 remap and mask; APIC vectors kept clear of the exception range | done |
| ACPI RSDP → XSDT/RSDT → MADT, checksummed, MADT length validated | done |
| Local APIC enable through the MSR, MMIO window mapped on demand | done |
| 100 Hz periodic APIC timer calibrated against the PIT, tick counter | done |
| Interrupt self test: fires, repeats, honours `cli`/`sti` | done |
| Bitmap frame allocator, including 2 MiB-aligned runs | done |
| Kernel heap: boundary tags, coalescing, `GlobalAlloc` over `Box`/`Vec` | done |
| IO APIC programming, MADT interrupt source overrides | done |
| PS/2 keyboard: 8042, both scancode sets, 64-byte ring | done |
| `tty_read`/`tty_write`: blocking input, waking a reader, ring-3 shell | done |
| SMP: AP trampoline, per-CPU data, one kernel lock, the CPUs online | done |
| Demand paging: 4 KiB window pages, promised stack, copy-on-write `fork` | done |
| Regions (VMA) per process, anonymous `mmap`/`munmap`, lazy fill, table reclaim | done |
| File-backed pages, swap | not started |
| ELF64 loader, per-process user window, `iretq` into ring 3 | done |
| `syscall`/`sysretq` path, `proc_exit`/`proc_getpid`/`log_write` | done |
| Ring 3 fault termination without a kernel panic | done |
| Preemptive round-robin, one address space + kernel stack per process | done |
| Kernel in the top 2 GiB, boot stub relocation, no identity map | done |
| `fork` (shared pages, copy on write), `wait`, zombie retention, blocking in a syscall | done |
| `exec`: new address space, Linux argument block, pid and slot preserved | done |
| ramfs: flat namespace, 8 handles per process, `file_*`, `exec` through it | done |
| `pipe`: 1024-byte ring, end counts, blocking read/write, end of file, `-EPIPE` | done |
| shell commands `ls`, `cat`, `echo`, `ps`, `help`, `exit`; `proc_list` at `0x0007` | done |
| Threads: `thread_create`/`_exit`/`_yield`/`_setaffinity`, one table, group-shared handles | done |
| Resilience: boot clock (TSC), measured boot budget asserted under KVM, 1 s stress loop on every boot | done |
| Resilience: hour-long stress run (`make stress`), frame/heap/slot/zombie counters compared | done |
| Native syscall table beyond the calls above | not started |
| TSC timebase: the clock is the TSC, per CPU, and no interrupt advances it | done |
| One-shot deadline-driven timer, silent idle, wake IPI | done |
| HPET as a second timebase (invariance detection, fallback when the TSC drifts) | not started |

**Acceptance:** `fork`/`exec`/`wait`/`pipe` suite passes; shell provides `ls`,
`cat`, `echo`, `ps`; one hour of stress without a crash; boot under 2 seconds.
**Demo:** interactive shell on an old laptop.

Each of those four is now a number rather than a claim (`specs/resilience.md` §5.2.1):

| Clause | Evidence |
|---|---|
| the `fork`/`exec`/`wait`/`pipe` suite | 348 boot assertions on UEFI, 356 on BIOS, 693 from the hybrid ISO, plus fifty-three damaged disks mounted, refused or replaced by name, and eleven persistence checks over one disk booted twice, in `scripts/test-storage.sh` |
| the shell | `ls`, `cat`, `echo`, `ps`, `help`, `exit`, and a session that echoes and exits cleanly |
| one hour without a crash | `168 726 iterations, no failure` in 3 600 s, plus `69 754` in 1500 s and `70 680` on the committed pre-tickless tree; `frames 126475 -> 126475`, `heap 4/2096016 -> 4/2096016`, `slots 0/0`, `zombies 0/0` |
| boot under 2 seconds | 1 812 068–1 956 927 µs under KVM over the six runs that closed the pending set, **with the root filesystem read and its four trees walked inside that number**; 1 797 943–1 846 844 over the six that closed the rollback, 1 801 758–1 819 556 over the six that closed the file writer, 1 760 579–1 780 289 over the six that closed the allocator, 1 825 357–1 875 162 over the nine that closed the read path, 1 807 401–1 857 474 before its questions were measured separately, 1 930 208–1 949 992 before the mount moved in, and 1 590 164–1 955 589 over the P1 slice. Host load is printed with every number; TCG reports and does not assert. The range includes the idle test's deliberate sleep — 140 ms of a machine with nothing to run — and the mount's 27 ms and the walk's 48 ms, so the headroom is 2 % in the slowest run and 9 % in the fastest. The margin was not trimmed from a test: it came from one line, the masked-clock test's spin, which waited 279 ms for the thirty it was asked for, and is now a wait on the clock with the wait itself asserted (`specs/tickless.md` T21). Runs that came out over the clause did so when other work was on the machine (2 302 583–2 460 992 µs at host load 1.66–3.90, and four of those runs were the read path's ten probes before they moved out of the number; 2 426 393 µs at host load 5.17, when a stress guest had outlived its harness and was still holding three cores; and 2 215 625–2 345 624 µs at host load 1.41–1.84 while a browser's renderer held one core for the whole run, which is the same lesson on a quieter machine: that is contention and it was written down rather than averaged away, and the stress suite now kills a guest that outlives it and says so |

The one owed check from P0 is still owed here: the boot has been proven on QEMU on
both firmwares and from both media paths, not yet on the physical laptop.

### P2 — Storage, OFSFS, init (3–5 months)

OFSFS v1 (COW, checksums, snapshots) · VFS · AHCI/NVMe/virtio-blk · GPT ·
`ofs-init` plus unit graph · `ofs-log` · basic `ofs-udev` · `ofs-pkg` ·
`ofs-snap`.

**Acceptance:** install a package, reboot, still present; instant snapshot and
rollback; clean fsck after 100 simulated power losses.
**Demo:** installable OS with update and rollback.

Started. The layer below the filesystem is in and asserted: virtio-blk over modern
PCI (one queue, one request at a time, read/write/flush), the protective MBR, both
GPT headers with their CRCs, the entry array, and a partition as a block device.
`scripts/mkdisk.py` is the host-side writer of both formats, and
`scripts/test-storage.sh` boots fifty-two deliberately damaged disks under SeaBIOS, and
then one disk twice, so that every refusal is a case a run has reached — including the
discovery that **OVMF repairs a corrupt primary GPT before the kernel runs**, which is why
the refusals can only be observed on the BIOS path (`specs/block.md` §8).

Two contract decisions came from the hardware rather than the design:
q35 puts the modern virtio control area in a **64-bit BAR above 4 GiB**
(`0x00000080_00000000`), so the driver reads BAR widths properly and maps the
capability's own window before it touches a register; and a 16 KiB entry array does
not fit the driver's 4 KiB data frame, so a request larger than a frame is split
instead of refused.

Above the partition, the mount is in: both superblock copies are read and verified
in a fixed order (checksum, magic, version, block size, block count), the higher
generation that verifies wins, an unknown feature bit is refused rather than read,
and nothing is written — so a disk another kernel has touched can be mounted safely.
F1's order is asserted by two images, not by prose: a damaged byte with a stale
checksum is reported as a bad sector, and a recomputed checksum over a wrong magic as
a foreign filesystem.

Above the mount, the walk is in: all four trees are descended before the word
`mounted` is printed, and every node is checked before any of its bytes is used —
checksum, kind against level, level against the depth it was reached at, item bounds,
key order, key pad, key range, generation, and no block twice in one tree, which is
the rule that separates a walk from a hang. The image stopped being four zero roots:
it now carries a three-level root tree, so a walk that handles leaves only fails here.
Eighteen tree images hold the walk to it, seventeen of them refusals.

The read path is in above that: a path is resolved one component at a time by the
name's hash, and a file's bytes are its extents, tiled, with a hole that reads as
zeroes and a gap that is refused rather than passed off as zeroes. A lookup verifies
every node it touches with the walk's own `load`, so there is one definition of a
valid node and not two. Five inodes in the image, one of them a sparse file of 65 539 bytes,
and the boot prints a file's bytes, a directory's names in the tree's order, the
hole's zeroes, and four refusals asked for on purpose. Fourteen more read-path images,
each one per rule, and seventeen breaks to prove each rule is load-bearing — one of
which reads `48656c` where `4f4653` belongs, one of which turns an 18-byte file into
an empty one, and one of which panics. Forty-seven damaged disks in all are why those
are cases a run has reached.

The writer has started, from the block up: a leaf is built in memory, sealed with the
checksum the walk will check, and the encoder is held to the format by a vector that the
host's own writer also computes (a two-extent leaf of 128 bytes, checksum
`16875adba41edd5e`). That is one node; the commit that puts it on the end of a
copy-on-write path is next.

Above that, the allocator is in: the free-space and pending-free trees are read as runs,
each run is checked for its bounds and for overlapping the one before it, and the pending
tree is checked for overlapping the free space — a block in both would be handed out twice.
The boot then asks it four questions whose answers have to agree with each other (a
one-block allocation, five more, a request one block too large refused, and the rest), which
is what makes first-fit with splitting observable rather than described. Five images hold
the refusals to it, and removing the boundary check hands out `blocks 126..136` on a
128-block filesystem, which is the kind of evidence a printed sentence cannot give.

The commit path is in, with a snapshot as its first transaction: the new subvolume leaf
and the new free-space leaf are built in memory, both blocks are taken from the allocator,
written, and only then does the superblock name them — primary, flush, secondary, flush
(F15). A second mount in the same boot reads generation 2, and `scripts/test-storage.sh`
now boots one disk twice and asserts that the second boot finds what the first committed:
`110 blocks in 1 run, the first at 18` instead of 112 at 16, and the snapshot's name already
in the tree. That test found the commit's first bug — the free-space leaf recorded its own
block as free, because the runs were read before that block was taken.

A file is written now, not only a subvolume record: one data block, the file's extent
leaf, an inode, a dirent, and the free-space leaf — four blocks in one commit, and the boot
reads the file back through the read path after a second mount. The root tree is rebuilt
whole instead of path-copied, which is correct, copy-on-write, and the reason the tree the
image built three levels deep comes back as one node. Two bugs came out of running it: the
second commit built on the superblock the first one was given and silently undid it, and
the kernel outgrew the BIOS image's 2 MiB with debug sections the loader never reads.

Rollback is in, and it is the snapshot's other half: the root subvolume's record is pointed
at the snapshot's root and generation, one insert into the subvolume tree, no block copied
and none deleted. The boot asks the three in the order that makes the last one mean
something — snapshot at generation 2, file at 3, rollback at 4 — and the second mount reads
the image's own counts again, with the read path saying
`/written.txt: no entry named "written.txt" in inode 1`. The second boot starts from that
rolled-back filesystem and does the three again, which is what makes the persistence test a
statement about the disk.

Deferred frees are in, which is what keeps the filesystem usable: a rebuild leaves the old
tree unreachable, and those blocks now go into the pending-free tree keyed by the generation
that freed them instead of nowhere. The drain releases a run when its generation is below the
floor — the higher of the live subvolume records and the superblock's `oldest_live` — and an
image that names `oldest_live: 5` prints `6 pending blocks came back at generation 4, and 0
still wait for a snapshot`. Without the floor nothing is ever released and the free space
only shrinks, which is the bug its case exists to catch.

A window exists above that: `read_window` reads `length` bytes from an offset, so the
buffer is the request and not the file, and the boot asks it for five bytes inside
`hello.txt`, three inside a hole, and a window past the end that is empty rather than an
error. Every extent is still validated — only the copying narrowed.

A file handle exists above that: `open` resolves once and returns the inode, the size and
offset 0, and `read` moves the offset, so a program reads twice and the second answer starts
where the first stopped. Three reads of eight bytes from an 18-byte file come back 8, 8 and
2 — the short one is the case a reader that filled its buffer would have refused — and a
fourth returns 0 instead of an error. The handle deliberately keeps no extent root: it
carries the inode number and the reader resolves it per call, because a root kept across a
commit is a read of somebody else's blocks.

The two snapshot calls are in: `snap_create(name)` makes one insert and returns the id the
record carries — read back from the medium, because the first version returned the generation
the commit would write and nothing could find the snapshot again — and `snap_activate(id)`
points the root subvolume at it and commits before returning. A duplicate name is `-EEXIST`
and an id no snapshot has is `-ENOENT`, both asked at boot. The third bug of the same shape
turned up here too: a self test that committed three generations and left the mount naming
the first, so the next test rebuilt from it and replaced all three.

The `.ofs` container has a writer and a reader. `scripts/mkpkg.py` lays out the header, the
canonical CBOR metadata, the TOML manifest, the `ofsarc` payload and the SBOM, hashing each
region over exactly the bytes it writes; the kernel reads the same file and prints the four
numbers the format publishes — 652 bytes, metadata at 64, manifest at 320, payload at 527 —
so the two implementations of one layout are compared on a file neither can fake. The
package's payload is stored and not compressed, and the container is unsigned rather than
signed over nothing; both are said in the spec instead of implied.

An install exists, as far as one file goes: the carried package's payload is written into
the filesystem through the commit path and read back, and the two-boot case shows the second
boot's listing with the file in it — the acceptance line's "install, reboot, still present" at
this slice's size. A package with more than one payload file installs as a set in one
generation, and an object whose content is already on the medium is never written twice: its
name is `obj-<hash>`, so the second install of the same package commits nothing at all
(`nothing to write, 2 object(s) were already there`). The store proper (a directory tree, the
profile `g<N>` with `current`, refcounts, `/apps/<id>/root`, the sandbox definition) is the
next slice, named in `specs/generations.md` §4.1.1.

Still to come in P2: the VFS syscalls on top of the handle, the content-addressed store, the
sandbox, and a generation per package transaction,
`ofs-init`.

### P3 — System services and core Linux ABI (4–6 months)

First 120+ Linux syscalls · procfs/sysfs subset · futex · epoll/signalfd/timerfd
· full signals · sockets through `ofs-netd` · vDSO · `ofs-dbus` · `ofs-logind` ·
`ofs-audiod` (PulseAudio protocol) · `ofs-libc` glibc ABI v0.5.

**Acceptance:** real glibc binaries (coreutils, bash, curl) run unpatched.
**Demo:** Linux command-line applications from another distribution running.

### P4 — Graphics stack and L1 libc (5–8 months)

DRM uAPI T1 · evdev input · `ofs-comp` · `ofs-text` · `ofs-ui` ·
`ofs-egl`/`ofs-gles2` v0.5 · `ofs-greeter`.

**Acceptance:** a graphical session with test clients; UI 1080p ≥ 60 fps on
HD 4000; idle under 512 MB; compositor survives 24 hours.
**Demo:** OFS greeter plus Wayland test applications on old hardware.

### P5 — Compatibility ladder L2–L4 plus store and sandbox (6–10 months)

libstdc++/libgcc/libm/pthread/zlib · `libwayland-ABI` · `libxkbcommon-ABI` ·
`libinput-ABI` · `libdrm-ABI` · `libudev-ABI` · `ofs-polkit` · portal ·
`ofs-store` daemon and GUI · capability sandbox · Developer Mode · TUF metadata.

**Acceptance:** `.ofs` packages install inside a sandbox; a deliberately
malicious test application is contained; delta updates work.
**Demo:** unified store searching three catalogues at once.

### P6 — Qt 6, KF6, KWin, Plasma 6 (6–12 months)

Build the Qt 6 stack (Core, Gui, Widgets, Qml, Quick) against our ABI · KF6 ·
KWin · Plasma · `ofs-x11` for legacy applications.

**Acceptance:** real Plasma 6 session logs in, panels work, Qt applications
open, session stable for 8 hours.
**Demo:** Plasma 6 on OFS, on Intel HD 4000.

### P7 — Integrated Win32 (12–24 months, after P6)

W1 PE loader and `ntdll` → W2 `kernel32`/`msvcrt` → W3 `user32`/`gdi32` →
W4 `comctl32`/`shell32`/`ole32` → W5 `msi`/`msix` → W6 WoW64 → W7 D3D subset →
W8 `.bat` and `.ps1`.

**Acceptance per stage:** W1–W2 real command-line tools; W3–W4 everyday GUI
applications; W5 installers.
**Demo:** a Windows application appears in the OFS launcher, opens a file from
the user's home directory, with no prefix directory anywhere.

### P8 — Android (12–24 months, can overlap P7)

`libbionic` · ART port · minimal framework · graphics, audio and permission
bridges · `ofs-dex` AOT · APK to `.ofs` wrapping · compatibility badges.

**Acceptance:** Java-only APKs run; then APKs with native `.so` libraries.
**Demo:** Android applications in OFS windows, one store.

### P9 — Hardening and release (continuous)

Reproducible builds · Secure Boot · self-hosted toolchain (`ofs-cc`, `ofs-as`) ·
graphical installer · user documentation · beta programme.

## 3. Honest timeline summary

| Target | Estimate (one developer plus AI, part time) |
|---|---|
| Boots to shell | 3–6 weeks |
| Installed OS with packages and snapshots | 6–10 months |
| Graphical session running | 12–18 months |
| Real Linux binaries running | 18–24 months |
| Plasma 6 session | 30–48 months |
| Windows GUI applications | 36–60 months |
| Native APKs | 36–60 months |

Context, not discouragement: Redox took roughly a decade of community work to
reach a comparable stage, and SerenityOS similarly. With contributors the
timeline compresses two to four times.

## 4. Risks and mitigations

| Risk | Impact | Mitigation |
|---|---|---|
| Scope too large (kernel + three runtimes + desktop + store) | Project stalls | Sequential phases, each usable; Win32 only after the desktop is stable |
| GPU T3 driver work (i915/amdgpu uAPI) | No 3D | T0/T1 already display a full session; software 3D; T3 optional |
| Plasma's systemd-adjacent dependencies | Plasma fails to log in | Own `ofs-greeter`, complete `ofs-logind`, early Qt build experiments |
| Bionic plus ART complexity | Android delayed | Native-only first; ART as a staged port with a test suite |
| "Zero dependencies" slows everything | Burnout | Documented bootstrap exemption; libraries written once serve three worlds |
| Limited test hardware | Bugs survive | QEMU matrix plus two real machines (Ivy Bridge and one AMD) |
| Legal (Windows API patents, .NET, Play Services) | Legal risk | Clean-room implementation from public documentation; no trademarks in names; `.ps1` low priority |
| Solo burnout | Project stops | A demo per phase; this document as anchor; weekly small milestones |

## 5. Open decisions

| # | Question | Status |
|---|---|---|
| O1 | What does `OFS` stand for? | open |
| O2 | License: GPL-3.0-or-later (proposed), MPL-2.0, or MIT/Apache-2.0? | proposed GPL-3.0-or-later |
| O3 | Kernel module ABI: stable within a major version, or rebuild per release? | proposed rebuild per release |
| O4 | Priority order of P7 versus P8 (Windows first or Android first)? | proposed Windows first |
| O5 | Is ext4 write support required (dual-boot read-write) or is read-only enough? | proposed read-only first |
| O6 | Is `.ps1` a serious target or a late nice-to-have? | proposed late |
| O7 | Which real machine is the primary hardware test target? | open |

## 6. First concrete steps

Immediate work, in order:

1. Finish `specs/` (boot protocol, syscalls, package format, sandbox, ABI lists).
2. `boot/uefi`: EFI application that prints the banner and memory map.
3. `boot/bios`: MBR stage1 plus stage2 reaching VBE graphics.
4. `kernel/arch/x86_64`: entry, serial "hello", panic handler, shutdown.
5. `scripts/test-boot.sh`: QEMU UEFI and BIOS smoke test wired into CI.

Result: an ISO that actually boots on QEMU and a laptop, with readable logs —
the foundation for every later phase.
