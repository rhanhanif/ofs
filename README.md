# OFS — Operating System From Scratch

An operating system written from zero, for the old hardware in the corner: its own boot
chain, its own kernel, its own filesystem, and one desktop that runs Linux, Windows and
Android programs on 2 GB of RAM.

[![ci](https://github.com/rhanhanif/ofs/actions/workflows/ci.yml/badge.svg)](https://github.com/rhanhanif/ofs/actions/workflows/ci.yml)
[![license: GPL-3.0-or-later](https://img.shields.io/badge/license-GPL--3.0--or--later-blue.svg)](LICENSE)

OFS is a bootloader, a kernel, a C library, an init, a package manager, and the
application layers that run Linux, Windows and Android programs — one desktop, three
kinds of software, on 2 GB of RAM and a GPU from 2012. Nothing is imported as a runtime
dependency: no GRUB, no systemd, no glibc binaries, no Wine, no Android emulator, no Mesa.

**Status: early bring-up (pre-alpha).** Two slices are behind us. The **P1 kernel slice**
boots on both UEFI and legacy BIOS, from a disk or from one hybrid ISO: own GDT/TSS, own
IDT with exception recovery, own page tables with a direct map, a physical frame
allocator, a framebuffer console, the local APIC and IO APIC found through ACPI, a 100 Hz
timer, a kernel heap, ring-3 processes that fork, exec, wait, share pages copy-on-write,
run several threads each and pass bytes through pipes — with a shell that is itself a
ring-3 program. The **P2 storage slice** adds a virtio-blk driver, a GPT reader with both
header copies, a block layer that treats a partition as an offset, and OFSFS: a
copy-on-write filesystem that mounts, verifies every node of its four trees, answers
questions about a mounted disk — resolve a path, list a directory, read a file — reads its
free space as runs, refusing a free-space tree that would hand one block to two owners, and
can commit: it writes a file — data block, extent leaf, inode, dirent, free space — takes a
snapshot, and rolls back to it, bottom-up with the two superblock copies on either side of
a flush, and the next boot finds the result.

![P1 boot slice console](docs/images/p1-console.png)

What the storage slice prints when it boots — the serial log, not a mock-up:

```text
[ofs-kernel] ofsfs: primary superblock verifies, generation 1
[ofs-kernel] ofsfs: tree root: 6 nodes, 9 items (5 inode, 4 dirent)
[ofs-kernel] ofsfs: 4 trees, 8 nodes, 11 items, every node's checksum verified
[ofs-kernel] ofsfs: mounted read-only, 64 KiB blocks, 128 blocks
[ofs-kernel] ofsfs: /hello.txt reads "Hello from OFSFS.\n"
[ofs-kernel] ofsfs: /: inode 1, a directory of 4 names, in key order: "readme.txt", "hello.txt", "docs", "sparse.bin"
[ofs-kernel] ofsfs: /sparse.bin: bytes 0..3 are 4f4653, bytes 65536..65539 are 000000, and those 3 are the hole
[ofs-kernel] ofsfs: /hello.txt/x: inode 2 is a regular file, and a path needs a directory here
```

## Contents

- [What works today](#what-works-today)
- [What this is, exactly](#what-this-is-exactly)
- [Design decisions](#design-decisions)
- [Documentation](#documentation)
- [Building and running](#building-and-running)
- [What the boot proves](#what-the-boot-proves)
- [Not there yet](#not-there-yet)
- [Working rules](#working-rules)
- [Contributing](#contributing)
- [License](#license)

## What works today

Every row is asserted by a boot test, not by a claim in a document: the proof column says
what the boot has to see, and where a count appears it is the number of separate
assertions the test makes against the serial log and the QEMU exit code.

| Area | State | Proof |
|---|---|---|
| Firmware | One kernel, reached by an own PE32+ EFI loader, an own two-stage BIOS loader, and one hybrid ISO that both firmwares boot | 312 assertions on UEFI, 320 on BIOS, 621 from the ISO |
| Memory | Higher-half kernel with no identity map, own 4-level tables, 2 MiB direct map, frame allocator, demand paging, copy-on-write | a read of the address the kernel used to live at must fault |
| Interrupts | Own IDT and TSS with IST stacks, 8259 remap, local APIC through the MADT, IO APIC entry by entry with global-system-interrupt translation, 100 Hz timer calibrated against the PIT, keyboard over IRQ 1 | the tick stops under `cli` and resumes after |
| Processes | ELF64 into per-process windows, ring 3 through `iretq`, syscalls with pointer checks, `fork`/`exec`/`wait`, threads sharing one address space, pipes, a console and a shell | three processes at the same virtual addresses read back their own pids |
| Storage | virtio-blk (modern PCI), GPT with protective MBR and both header copies, partition-as-offset block layer, OFSFS mount with two superblock copies, a walk of all four trees, a read path that resolves paths and reads extents, and an allocator that verifies the free space before handing anything out | 53 deliberately damaged disks, each one refused by name, plus one disk booted twice |
| Budget | From the first instruction to the last boot marker, under KVM | 1.81–1.96 s, against a 2 s clause |

## What this is, exactly

**"Zero dependencies" and "run real KDE Plasma 6" cannot both be literal.** Plasma 6 is
third-party code (Qt 6, KDE Frameworks 6, KWin). If none of it may be used, what we build
is a Plasma look-alike, not Plasma. OFS therefore splits into:

- **OFS Core** — 100% our code: bootloader, kernel, C library, init, drivers, graphics
  stack, package manager, store, Win32 runtime, Android runtime.
- **Payload** — the programs the OS exists to run: Plasma itself, `.exe` applications,
  `.apk` applications. Payload is compiled against our ABI. Sources are unmodified unless
  unavoidable, and every patch is documented.

Every library the payload needs is **written by us** as part of OFS Core (a glibc-ABI
libc, libstdc++, zlib, a font rasteriser, libwayland, libxkbcommon and so on). Those are
OS components, not external dependencies. See the
[compatibility ladder](docs/03-COMPATIBILITY.md).

**The schedule is long, and that is fine.** Every phase produces something usable. There
is no five-year wait for a first demo.

## Design decisions

| # | Topic | Decision |
|---|-------|----------|
| D1 | Kernel foundation | Own kernel plus a Linux syscall ABI implementation, so unmodified Linux software (Qt, Plasma) can run |
| D2 | "From scratch" boundary | Zero third-party runtime dependencies. Internet used for reference only |
| D3 | Windows support | Own PE loader and Win32 API, **integrated** into the system (no per-app prefix directories) |
| D4 | Android support | Ported ART and Android framework (no CPU emulation) |
| D5 | Hardware | x86_64, UEFI **and** Legacy BIOS, 2 GB RAM+, old GPUs (HD 3000/4000, OLAND) |
| D6 | Init | Own init, **no systemd** |
| D7 | Desktop | KDE Plasma 6 (Wayland) as the primary target, plus X11 |
| D8 | Packages | Native `.ofs` format with sandbox (`.deb`/`.rpm`/`.AppImage` are compatibility inputs only) |
| D9 | Store | One unified store: Linux, Windows, Android |
| D10 | Customisation | Fully mutable, with snapshot/rollback |
| D11 | Languages | ASM for entry code, Rust for kernel and userspace, C only where an ABI layout must be byte-exact |
| D12 | Bootstrap | Host compilers (rustc/clang/nasm) may build OFS; they are never shipped |

## Documentation

| Document | Contents |
|---|---|
| [`docs/01-ARCHITECTURE.md`](docs/01-ARCHITECTURE.md) | Principles, layers, the personality model, language split, repository layout |
| [`docs/02-KERNEL.md`](docs/02-KERNEL.md) | Bootloader, kernel, memory, scheduler, IPC, OFSFS, init and services |
| [`docs/03-COMPATIBILITY.md`](docs/03-COMPATIBILITY.md) | Linux ABI ladder, integrated Win32, ART/Android, `.bat`/`.ps1` |
| [`docs/04-GRAPHICS.md`](docs/04-GRAPHICS.md) | DRM/KMS, EGL/GLES, compositor, Plasma prerequisites, X11, old GPUs |
| [`docs/05-PACKAGES.md`](docs/05-PACKAGES.md) | `.ofs` format, sandbox, snapshots, unified store, threat model |
| [`docs/06-ROADMAP.md`](docs/06-ROADMAP.md) | Phases P0–P9 with acceptance criteria, estimates, risks |
| [`docs/07-DECISIONS.md`](docs/07-DECISIONS.md) | Decision log (ADR-style), including open questions |
| [`specs/`](specs/) | Normative specifications: boot protocol, syscalls, block layer, filesystem, package format, sandbox, Win32, bionic, Wayland shims |

## Building and running

Requirements on a Linux host: Rust with the `x86_64-unknown-uefi` and
`x86_64-unknown-none` targets, NASM, QEMU, OVMF firmware, `xorriso`, `mtools`, and
Python 3 for the disk-image generator the storage suite builds its damaged disks with.
Nothing else — no cross-compiler, no bootloader project, no C library.

```sh
rustup target add x86_64-unknown-uefi x86_64-unknown-none
make test        # build everything, boot all three paths headless, assert the logs
```

That is the whole quick start: one command builds the loader, the kernel and the images,
boots each path in QEMU, and fails if any expected line is missing or any QEMU exit code
is wrong. The rest of the targets are there when a single path is what you are working on:

```sh
make test-uefi   # UEFI from a disk
make test-bios   # legacy BIOS from a disk
make test-iso    # one ISO, booted under both firmwares
make test-storage # 52 damaged disks, each refusal named
make bios        # build/bios/ofs-bios.img, write it to a USB stick with dd
make iso         # build/ofs.iso, bootable under UEFI and on a legacy BIOS
make budget      # boot under KVM and assert the 2 s boot budget
make test-stress # the stress loop, for OFS_STRESS_SECONDS (60 s in CI)
make stress      # the same loop for an hour
make run         # UEFI path, keeping build/p0 (serial.log, ESP) for inspection
```

If your OVMF images live elsewhere, point the test at them:

```sh
OVMF_CODE=/usr/share/OVMF/OVMF_CODE_4M.fd \
OVMF_VARS=/usr/share/OVMF/OVMF_VARS_4M.fd make test
```

## What the boot proves

There are three boot paths and one kernel. `make test-uefi` builds `boot/uefi` and
`kernel`, stages an EFI system partition, boots OVMF headless, and checks the serial log
line by line. `make test-bios` builds `boot/bios` and `kernel`, writes
`build/bios/ofs-bios.img`, boots it under SeaBIOS, and checks the same kernel lines plus
the BIOS loader's own. `make test-iso` builds `build/ofs.iso` and boots that single file
twice: once under SeaBIOS through the El Torito BIOS entry, once under OVMF through the El
Torito EFI entry. All three use the same kernel assertions, from
`scripts/lib/boot-markers.sh`, so no path can pass with a weaker check than another.

### UEFI loader

- our own PE32+ EFI application runs, reaches firmware services, and finds the kernel on
  the ESP through `LoadedImage` → `SimpleFileSystem`;
- the ELF64 kernel is loaded segment by segment, with `.bss` zeroed;
- the memory map is translated to OFS entries *after* `ExitBootServices`, the boot info
  block is checksummed, and control passes with a fresh 16 KiB stack.

### BIOS loader

- an MBR written in assembly reads stage 2 by LBA, verifies its header, and hands over
  the boot drive;
- stage 2 opens and verifies A20, enters unreal mode, reads the E820 map, selects a VBE
  linear-framebuffer mode, finds the ACPI RSDP, and loads the same ELF64 kernel through a
  bounce buffer with `int 13h`;
- stage 2 translates the map, splits it at 1 MiB and at the end of the kernel image,
  marks the framebuffer, builds the identical boot info block (same CRC-32C), builds
  4-level page tables with a 4 GiB identity map, and enters long mode;
- the kernel cannot tell which firmware booted it except for the details it reports.

### Hybrid ISO

- the same `build/ofs.iso` boots from an optical drive on both firmwares, with no other
  media and no MBR;
- the BIOS entry is a 512-byte stage 1 that cannot rely on a fixed LBA layout: it reads
  the ISO 9660 boot record at sector 17, follows it to the El Torito boot catalog, and
  learns where its own boot image starts, then loads stage 2 from the sectors that follow
  it;
- that stage 1 is a *different build* of stage 2 away: `stage2.asm` is assembled twice,
  with `-DCDBOOT` switching the sector size from 512 to 2048 bytes
  (`%define SECTOR_SHIFT/SECTOR_BYTES/BOUNCE_SECTORS`), so the ELF loader has one
  implementation and not a CD fork of it;
- the UEFI entry is a FAT12/16 image inside the ISO holding `\EFI\BOOT\BOOTX64.EFI` and
  `\EFI\OFS\KERNEL.ELF`, which is exactly what the firmware already looks for on an ESP;
- both entries reach the same kernel and produce the same kernel log.

The ISO is an **optical** image. Written to a USB stick it boots under UEFI, because the
firmware reads the El Torito EFI entry through the ISO 9660 filesystem, but not under
BIOS: a legacy BIOS boots a stick through its MBR, and this image has no boot code there —
its stage 1 is the El Torito entry, which the firmware loads itself. For a BIOS USB stick,
write `build/bios/ofs-bios.img` (`make bios`) instead; that path is an ordinary MBR with a
fixed LBA layout.

### Kernel

One kernel, and every line below is asserted against its serial log by all three paths.
The list is long because the kernel is the part of the project that exists; open it if you
want to see what "it boots" is being held to.

<details>
<summary>Every kernel assertion, in order</summary>

- the boot info block validates (magic, version, size, CRC-32C);
- the kernel installs its own GDT, TSS and three IST stacks;
- the kernel installs its own IDT and recovers from a page fault and a breakpoint, proving
  the `iretq` path restores the interrupted context;
- the kernel builds its own page tables, enables `NX` and `CR0.WP`, switches `CR3`, and
  keeps running — the firmware's identity map is no longer used;
- the kernel then moves into the top 2 GiB, at `0xFFFF_FFFF_8000_0000`: a boot stub builds
  a first table, identity-maps the image for the single instruction after the switch, and
  jumps high, and `paging::init` finishes the job and drops the identity map. A read of
  `0x0020_0000` — the address the kernel used to live at — must fault, and the self test
  asserts that it does;
- a direct map at `0xFFFF_8000_0000_0000` reaches physical memory, verified by reading it
  back;
- the physical frame allocator hands out three frames, the writes survive through the
  direct map, the frames are returned, and double frees panic;
- an unhandled exception or a panic prints the vector, the full register dump and a stack
  trace, then powers the machine off with a distinct exit code;
- the 8259 pair is remapped and masked, so no legacy IRQ can arrive on an exception
  vector;
- the local APIC is found through the ACPI MADT, whose tables are all checksummed, enabled
  through its MSR, and its MMIO window is mapped because it lies above the direct map's
  guaranteed floor;
- a 100 Hz periodic timer, calibrated against the PIT rather than assumed, drives a tick
  counter through a real interrupt gate;
- an IO APIC found through the MADT and programmed entry by entry, with each ISA IRQ
  mapped to the **global system interrupt** the firmware says it reaches — IRQ 0 is GSI 2
  on this board, IRQ 1 is GSI 1 — rather than to its own number, and every entry written
  masked and unmasked only once a handler exists;
- and a keyboard: the first device that ever interrupted the kernel about something the
  kernel did not start. A byte arrives on IRQ 1, the 8042 controller's own configuration
  byte decides whether the scancodes are translated, both scancode sets are decoded, a
  release is counted and produces nothing, an `E0` prefix and the `E0 2A` some firmware
  emits on reset are eaten without swallowing the key that follows, and the characters
  land in a 64-byte ring that holds 63 of them before it starts dropping and counting. The
  test types `ofs1` through the real path — `0xD2` puts bytes in the controller's own
  output buffer, so the interrupt, the IO APIC, the handler and the ring are all
  exercised — fills the ring to prove the 64th character is dropped rather than written
  over the first, and holds a byte under `cli` to prove it arrives when interrupts come
  back;
- and the tick handler is not a fiction: the self test proves the interrupt fires, keeps
  firing, stops when interrupts are masked, and resumes;
- a kernel heap in an address window of its own, grown 2 MiB at a time from aligned runs
  of frames, with a boundary-tag layout whose self test proves that allocation,
  coalescing, alignment, `realloc` and `Box`/`Vec` all work, and that the arena does not
  grow for a working set that fits;
- and real ELF64 images are loaded into per-process user windows and entered at privilege
  level 3 through `iretq`, where they make syscalls (`log_write`, `proc_getpid`,
  `proc_exit`, `proc_fork`, `proc_wait`, `proc_exec`, and the `file_*` calls), get
  `-ENOSYS` for a number the kernel does not have and `-EFAULT` for a pointer that is not
  mapped, keep their registers across the call, and return to the kernel;
- and three of those processes run **at the same virtual addresses at the same time**,
  each preempted by the timer without asking for it, each reading back its own pid from
  its own data page after the others have written theirs. That is the assertion no
  bookkeeping can fake: with a shared window the read returns another process's pid. A
  fourth process executes `cli` — privileged — and the CPU stops it with a general
  protection fault that ends that process and leaves the other three running to
  completion;
- and one of those processes **forks itself**: the child finds the marker its parent wrote
  before the call, overwrites it, and the parent cannot see the overwrite, because the
  child's window is a copy and not a shared map. The parent then waits, which costs it the
  CPU — the first block in the kernel — and is resumed with its child's pid and status
  once the child has ended. A second wait gets `-ECHILD` rather than a hang;
- and that child **becomes a different program**: it reads its own pid into an argument
  list and calls `exec`, and the image that replaces it checks that the arguments arrived,
  that the pid is the same one, that the marker the previous image wrote now reads zero,
  and that the register it left behind is zero. The parent asks for an image that does not
  exist, gets `-ENOENT`, and checks it is still itself — a refused `exec` that changed
  anything would be worse than one that failed;
- and there is **a filesystem**, flat and in memory, so a path means something to somebody
  other than the linker: a program opens `motd` and reads the bytes the kernel seeded,
  rewrites `hello.txt` and reads its own bytes back, is refused when it tries to write the
  read-only entry (and finds the bytes unchanged afterwards), lists the namespace record
  by record in creation order, gets `-EBADF` from a closed handle, `-EISDIR` from reading a
  directory, `-ENOTDIR` from listing a file, `-EFAULT` from a pointer that is not a
  buffer, and `-ENOSPC` from both the sixteenth inode and the ninth handle. A forked child
  shares the body of an open file and not the position in it: the parent, after the wait,
  reads at its own offset and finds the bytes its child wrote there.
- and there is **a console a program can talk to**: `tty_read` blocks when the ring is
  empty instead of returning `-EAGAIN`, and the wait is real — two processes ask for a
  character, one key arrives, exactly one of them receives it, and the other finds the
  ring empty and blocks again. A process that asks for a character at a pointer it may not
  write is refused with `-EFAULT` *before* a character is spent on it; a process that asks
  for two bytes and finds one gets one. The kernel echoes nothing: what appears on screen
  is what the program prints, which is why the same slice adds `tty_write`, a raw byte
  channel with no pid prefix. And the shell is a real ring-3 program: it prompts, echoes
  as it reads, handles backspace, and says `bogus: no such command` to what it does not
  know — the boot test asserts the transcript, not the code that produced it.
- and two processes can **talk to each other** without naming each other: `pipe` makes one
  queue and two handles, the program forks, and 1025 bytes — one more than the queue holds
  — go from the writer to the reader without a single byte lost or out of order, because
  the writer blocks when the queue is full and is woken when the reader has taken
  something. The end of the file is the last writer closing and not an empty queue: the
  reader sees zero and stops, a write with no reader left is `-EPIPE`, the wrong end of
  the pipe is `-EBADF`, `seek` on it is `-EINVAL`, and a process that ends closes its ends
  — the test forks a child that dies without writing, and the read that was waiting for it
  returns zero instead of waiting for a process that no longer exists.
- and the shell **shows what the kernel has**: `ls` lists the namespace one name per line,
  `cat` prints a file and nothing else, `ps` prints the process table with the pid, the
  parent and the state, and `echo`, `help` and `exit` are still there. The line is a word,
  one space, and an argument taken literally — `ls  motd` asks for a name with a leading
  space and is told `no such file`, which is how the boot test knows the shell trims
  nothing. `ps` needs one call the kernel did not have, and it is the smallest one that
  answers the question: `proc_list` fills a buffer with 16-byte records and says how many
  bytes it wrote, refusing a length that is not a whole record and a buffer the caller may
  not write before it writes anything. That refusal is checked from the other side of the
  boundary too: the filesystem test asks for 24 bytes, gets `-EINVAL`, and then finds its
  own pid in a whole table.
- and a process can have **more than one strand of execution** without a second address
  space: `thread_create` gives the caller a tid and starts it at an entry with one
  argument in `%rdi` and its own stack, and the new context finds the main thread's memory,
  reads the file it opened, and — because the handle table belongs to the process and its
  position is shared — reads the *next* byte of that file rather than the same one.
  `proc_getpid` in a thread answers with the process's pid, `ps` shows the process once
  however many threads it has, and a thread that blocks on `wait` leaves the others
  running: the test's main thread waits for a child while a thread of the same process
  asks the kernel what it thinks the process is doing and is told `running`. A thread that
  ends does not end the process, the leader's exit ends every thread it left behind, and a
  fault in any thread ends the whole process with the faulting vector as its outcome — a
  fact the boot test proves by requiring a line *never* to appear. `fork` and `exec` are
  refused in a thread, `thread_yield` switches when there is something to switch to and
  the kernel counts both, and a create that cannot be honoured — bad flags, an entry
  outside the code window, a misaligned or out-of-window stack, an unreadable request — is
  refused before a slot is taken.
- and memory is **handed out a page at a time, and shared until somebody writes**. The
  window's three slots are page tables of 512 four-KiB pages now, and a process's stack
  starts as a promise: nothing is mapped and nothing is allocated until the first access,
  which faults, gets a frame, and resumes the instruction that asked. The parent's 3 KiB
  program costs pages instead of six megabytes, and `fork` stopped copying: the child is
  handed the parent's frames read-only and the first write either side makes copies one
  page, in that process's space only. The boot test is two processes disagreeing about one
  address: the child reads what the parent wrote before the fork, its own write never
  reaches the parent, the parent's write after it never reaches the child, and a stack
  page the parent filled before the fork came back with the value in it. A page the kernel
  is handed by a syscall is filled the same way — the test reads and writes a stack page
  no instruction had ever touched, and a kernel that trusted the tables would have answered
  `-EFAULT`. The other half is what a page-fault handler must *refuse*: a read past the
  last segment and a read outside the window altogether each end the process at the address
  it died on, and two programs exist to prove that the kernel invents a page for neither.
</details>

### Storage

- and the disk under the filesystem is **asked, not assumed**. A virtio-blk device is found
  by walking the modern PCI capability list, with a 64-bit BAR above the direct map mapped
  by the capability's own window — the first register write through an unmapped BAR is a
  page fault in a driver that has not printed anything yet. Requests are one queue, one
  request in flight, a three-descriptor chain, and the interrupt and the used ring are
  checked against each other. A partition is an offset and a length, not a device: a read
  that runs past the partition's end is refused by the layer that owns the boundary.
- and **GPT is parsed the way two copies of it deserve**. The protective MBR is checked
  before anything else, the header's own CRC and the entry array's CRC are both verified,
  and a primary copy that fails either one is replaced by the backup at the last sector, so
  a disk with a corrupt primary still mounts. The partition table names one OFSFS partition
  by type GUID, and the block layer prints where it ended without being asked.
- and **a filesystem mounts, and then answers**. OFSFS is 64 KiB blocks, a 16-byte BLAKE3
  truncated per node, copy-on-write, and two superblock copies with their own checksums and
  a generation number. The mount verifies both copies, takes the newer usable one, and then
  walks all four trees — the root tree, the subvolume tree, the free-space tree and the
  pending-free tree — checking every node before any of its bytes is used: the checksum,
  the kind against the level, the level against the depth it was reached at, every item
  inside the block, keys strictly increasing with zero pads and inside the range the parent
  routed, a generation no newer than the superblock's, and no block reached twice. Then a
  read path asks what a mount only promised: a path resolves one component at a time by the
  name's hash, a listing comes out in the tree's order, a file's bytes come from extents
  that tile it, a hole reads as zeroes, and a gap is refused instead of read as zeroes.
- `scripts/test-storage.sh` boots **53 deliberately damaged disks** under SeaBIOS — a bad
  header CRC, a bad entry-array CRC, a missing signature, no primary header, an ordinary
  MBR, an entry past the end, a damaged superblock copy, both copies damaged, a wrong magic
  with a valid checksum, a tree that is a cycle, a shared block, an item past the end of its
  block, an inode in the wrong tree, a file whose extents stop covering it, an extent that
  runs past the file, an inode claiming a terabyte, a key that lies about its name, and more
  — and each one must be refused by the line that names the problem, after which the boot
  must still finish. Every one of those rules was also removed one at a time and the disk
  that exists to break it booted against the hole; the results are recorded in
  [`specs/ofsfs.md`](specs/ofsfs.md) §7.3 and §7.5, including the four whose absence is a
  panic rather than a wrong sentence.

## Not there yet

`mmap`, priorities, and the UEFI secure-boot/Ed25519 path. Those are the next slices.

The shell runs its commands itself: there is no `PATH`, no running a program by name, no
redirection and no pipeline, even though the kernel has a pipe that would carry one. The
keyboard driver keeps no modifier state, so `Shift`+`a` is `a`; the layout is compiled in;
`E0` keys produce nothing, and key repeat is not synthesized. The P1 filesystem has one
directory and no `unlink`.

Storage is mid-slice. The read path hands back a whole file in one buffer, so a file larger
than the kernel's arena is refused by name unless the caller asks for a window. There is a commit
path, a snapshot and a rollback, and the blocks a commit replaces go into a pending set
rather than back on the free list — but the tree is rebuilt whole on every commit instead of
being path-copied, so a commit costs the tree's height in blocks, and until a snapshot is
given up those blocks wait instead of coming back. The legacy BIOS path is booted by its own suite under TCG
only; the one attempt to boot it under KVM stops inside the firmware, which is written down
rather than fixed ([`docs/02-KERNEL.md`](docs/02-KERNEL.md) §1.2).

The kernel now runs entirely in the top 2 GiB, which
[`specs/higher-half.md`](specs/higher-half.md) documents, a process can wait for another
one, which [`specs/process-lifecycle.md`](specs/process-lifecycle.md) documents, a process
can replace itself, which [`specs/exec.md`](specs/exec.md) documents, there are files to
open, read and write, which [`specs/ramfs.md`](specs/ramfs.md) documents, a key pressed on
the keyboard reaches a buffer the kernel can read, which
[`specs/keyboard.md`](specs/keyboard.md) documents, and a process can wait for that key and
be woken by it, which [`specs/tty.md`](specs/tty.md) documents, and two processes can pass
bytes through a queue that belongs to neither of them, which
[`specs/pipe.md`](specs/pipe.md) documents, a person can list what the kernel has from the
console, which [`specs/shell.md`](specs/shell.md) documents, a process can have several
contexts sharing one address space, which [`specs/threads.md`](specs/threads.md) documents,
a disk is read and a filesystem on it is mounted, which
[`specs/block.md`](specs/block.md) and [`specs/ofsfs.md`](specs/ofsfs.md) document.

## Working rules

1. **Nothing lands that cannot boot.** Every milestone runs in QEMU or on real hardware
   and is verified.
2. **No "later".** Each compatibility surface is written as a contract (header plus tests)
   before implementation.
3. **Tests before features.** Every subsystem ships with tests that run headless in CI.
4. **The docs are true.** If implementation diverges, the document is updated in the same
   commit.
5. **Every patch to payload code is documented** in `docs/patches/`.
6. **Every assertion is proved by breaking it.** A check that nothing has ever failed is a
   check whose behaviour is unknown, so each one is removed once and the run that should
   have failed is recorded — including the ones that do not fail, which are written down
   as such.

## Contributing

Read [`CONTRIBUTING.md`](CONTRIBUTING.md) first: the language is English, the contract
comes before the code, and settled decisions are not reopened without new evidence. Issues
and pull requests are welcome; a patch that adds a subsystem without a specification will
be asked for one.

## License

OFS is licensed under the **GNU General Public License, version 3 or later**
(SPDX: `GPL-3.0-or-later`). See [`LICENSE`](LICENSE).
