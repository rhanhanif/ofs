# OFS — an operating system built from scratch

[![ci](https://github.com/rhanhanif/ofs/actions/workflows/ci.yml/badge.svg)](https://github.com/rhanhanif/ofs/actions/workflows/ci.yml)

> Status: **early bring-up (pre-alpha)**. A P1 kernel slice boots on **both**
> UEFI and legacy BIOS, from a disk or from a single hybrid ISO: own GDT/TSS,
> own IDT with exception recovery, own page tables with a direct map, a physical
> frame allocator, a framebuffer console, interrupts — the local APIC found
> through ACPI, with a 100 Hz timer the kernel returns from — a kernel heap, so
> `Box` and `Vec` work, programs that run at privilege level 3 in address spaces
> of their own, preempted by the timer, several of those contexts inside one
> address space sharing one handle table, and a kernel that runs in the top 2 GiB
> with no identity map below it. See
> [`docs/06-ROADMAP.md`](docs/06-ROADMAP.md) for the build order.
>
> `OFS` stands for **Operating System From Scratch**.
>
> License: **GPL-3.0-or-later** (see [`LICENSE`](LICENSE)).

## 1. What this is

OFS is an operating system written from zero: bootloader, kernel, C library,
init system, package manager, app store, a Windows application layer, and an
Android application layer. One desktop runs Linux, Windows and Android
applications side by side, on old hardware (2 GB RAM, Intel HD 3000/4000,
AMD OLAND), with full user control down to the root of the system.

Nothing is imported as a runtime dependency: no Wine, no Android emulator, no
Mesa, no systemd, no glibc binaries, no GRUB.

## 2. Design decisions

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

## 3. Two truths to accept up front

**(a) "Zero dependencies" and "run real KDE Plasma 6" cannot both be literal.**
Plasma 6 is third-party code (Qt 6, KDE Frameworks 6, KWin). If none of it may
be used, what we build is a Plasma look-alike, not Plasma. OFS therefore splits
into:

- **OFS Core** — 100% our code: bootloader, kernel, C library, init, drivers,
  graphics stack, package manager, store, Win32 runtime, Android runtime.
- **Payload** — the programs the OS exists to run: Plasma itself, `.exe`
  applications, `.apk` applications. Payload is compiled against our ABI.
  Sources are unmodified unless unavoidable, and every patch is documented.

Every library the payload needs is **written by us** as part of OFS Core
(a glibc-ABI libc, libstdc++, zlib, a font rasteriser, libwayland, libxkbcommon
and so on). Those are OS components, not external dependencies. See the
[compatibility ladder](docs/03-COMPATIBILITY.md).

**(b) The schedule is long, and that is fine.**
Every phase produces something usable. There is no five-year wait for a first
demo.

## 4. Honest difficulty per requirement

Scale 1–10 (10 = years of research). Estimates assume one developer plus AI
assistance, part time.

| Requirement | Difficulty | Time to usable |
|---|---|---|
| UEFI + BIOS boot, kernel, shell | 5 | 2–4 months |
| Full kernel (MM, scheduler, VFS, COW FS, snapshots) | 7 | 8–14 months |
| Own init and system services (D-Bus, logind, udev, audio) | 6 | 6–10 months |
| Graphics: KMS, compositor, toolkit, software GLES | 8 | 12–20 months |
| Linux ABI good enough for glibc binaries | 8 | 18–30 months |
| Real KDE Plasma 6 session | 9 | 30–48 months |
| Integrated Win32 (GUI applications) | 10 | 36–60 months |
| Win32 installers (`.msi`/`.msix`) and `.bat` | 9 | +12 months after `.exe` |
| `.ps1` (needs .NET) | 10 | +24 months, low priority |
| Android: ART + framework + native APK | 10 | 36–60 months |
| Store, sandbox, rollback | 4 | 4–6 months (parallel) |

A *useful* milestone — a real graphical system, light enough for old hardware,
installing native applications — is realistic in **12–18 months**. Plasma and
Win32 are multi-year programs built on that foundation.

## 5. Documentation

| Document | Contents |
|---|---|
| [`docs/01-ARCHITECTURE.md`](docs/01-ARCHITECTURE.md) | Principles, layers, the personality model, language split, repository layout |
| [`docs/02-KERNEL.md`](docs/02-KERNEL.md) | Bootloader, kernel, memory, scheduler, IPC, OFSFS, init and services |
| [`docs/03-COMPATIBILITY.md`](docs/03-COMPATIBILITY.md) | Linux ABI ladder, integrated Win32, ART/Android, `.bat`/`.ps1` |
| [`docs/04-GRAPHICS.md`](docs/04-GRAPHICS.md) | DRM/KMS, EGL/GLES, compositor, Plasma prerequisites, X11, old GPUs |
| [`docs/05-PACKAGES.md`](docs/05-PACKAGES.md) | `.ofs` format, sandbox, snapshots, unified store, threat model |
| [`docs/06-ROADMAP.md`](docs/06-ROADMAP.md) | Phases P0–P9 with acceptance criteria, estimates, risks |
| [`docs/07-DECISIONS.md`](docs/07-DECISIONS.md) | Decision log (ADR-style), including open questions |
| [`specs/`](specs/) | Normative specifications: boot protocol, syscalls, package format, sandbox, Win32, bionic, Wayland shims |

## 6. Working rules

1. **Nothing lands that cannot boot.** Every milestone runs in QEMU or on real
   hardware and is verified.
2. **No "later".** Each compatibility surface is written as a contract
   (header plus tests) before implementation.
3. **Tests before features.** Every subsystem ships with tests that run
   headless in CI.
4. **The docs are true.** If implementation diverges, the document is updated
   in the same commit.
5. **Every patch to payload code is documented** in `docs/patches/`.

## 7. Building and running the boot slice

Requirements on a Linux host: Rust with the `x86_64-unknown-uefi` and
`x86_64-unknown-none` targets, NASM, QEMU, OVMF firmware, `xorriso` and
`mtools`. Nothing else — no cross-compiler, no bootloader project, no C library.

```sh
rustup target add x86_64-unknown-uefi x86_64-unknown-none
make test        # build everything, boot all three paths headless, assert the logs
make test-uefi   # UEFI from a disk
make test-bios   # legacy BIOS from a disk
make test-iso    # one ISO, booted under both firmwares
make bios        # build/bios/ofs-bios.img, write it to a USB stick with dd
make iso         # build/ofs.iso, bootable under UEFI and on a legacy BIOS
make budget      # boot under KVM and assert the 2 s boot budget
make test-stress # the stress loop, for OFS_STRESS_SECONDS (60 s in CI)
make stress      # the same loop for an hour
make run         # UEFI path, keeping build/p0 (serial.log, ESP) for inspection
```

There are three boot paths and one kernel. `make test-uefi` builds `boot/uefi`
and `kernel`, stages an EFI system partition, boots OVMF headless, and checks
the serial log line by line. `make test-bios` builds `boot/bios` and `kernel`,
writes `build/bios/ofs-bios.img`, boots it under SeaBIOS, and checks the same
kernel lines plus the BIOS loader's own. `make test-iso` builds
`build/ofs.iso` and boots that single file twice: once under SeaBIOS through the
El Torito BIOS entry, once under OVMF through the El Torito EFI entry. All three
use the same kernel assertions, from `scripts/lib/boot-markers.sh`, so no path
can pass with a weaker check than another. What they prove:

**UEFI loader**

- our own PE32+ EFI application runs, reaches firmware services, and finds the
  kernel on the ESP through `LoadedImage` → `SimpleFileSystem`;
- the ELF64 kernel is loaded segment by segment, with `.bss` zeroed;
- the memory map is translated to OFS entries *after* `ExitBootServices`, the
  boot info block is checksummed, and control passes with a fresh 16 KiB stack.

**BIOS loader**

- an MBR written in assembly reads stage 2 by LBA, verifies its header, and
  hands over the boot drive;
- stage 2 opens and verifies A20, enters unreal mode, reads the E820 map,
  selects a VBE linear-framebuffer mode, finds the ACPI RSDP, and loads the same
  ELF64 kernel through a bounce buffer with `int 13h`;
- stage 2 translates the map, splits it at 1 MiB and at the end of the kernel
  image, marks the framebuffer, builds the identical boot info block (same
  CRC-32C), builds 4-level page tables with a 4 GiB identity map, and enters
  long mode;
- the kernel cannot tell which firmware booted it except for the details it
  reports.

**Hybrid ISO**

- the same `build/ofs.iso` boots from an optical drive on both firmwares, with
  no other media and no MBR;
- the BIOS entry is a 512-byte stage 1 that cannot rely on a fixed LBA layout:
  it reads the ISO 9660 boot record at sector 17, follows it to the El Torito
  boot catalog, and learns where its own boot image starts, then loads stage 2
  from the sectors that follow it;
- that stage 1 is a *different build* of stage 2 away: `stage2.asm` is assembled
  twice, with `-DCDBOOT` switching the sector size from 512 to 2048 bytes
  (`%define SECTOR_SHIFT/SECTOR_BYTES/BOUNCE_SECTORS`), so the ELF loader has one
  implementation and not a CD fork of it;
- the UEFI entry is a FAT12/16 image inside the ISO holding
  `\EFI\BOOT\BOOTX64.EFI` and `\EFI\OFS\KERNEL.ELF`, which is exactly what
  the firmware already looks for on an ESP;
- both entries reach the same kernel and produce the same kernel log.

The ISO is an **optical** image. Written to a USB stick it boots under UEFI,
because the firmware reads the El Torito EFI entry through the ISO 9660
filesystem, but not under BIOS: a legacy BIOS boots a stick through its MBR, and
this image has no boot code there — its stage 1 is the El Torito entry, which
the firmware loads itself. For a BIOS USB stick, write `build/bios/ofs-bios.img`
(`make bios`) instead; that path is an ordinary MBR with a fixed LBA layout.

**Kernel**

- the boot info block validates (magic, version, size, CRC-32C);
- the kernel installs its own GDT, TSS and three IST stacks;
- the kernel installs its own IDT and recovers from a page fault and a
  breakpoint, proving the `iretq` path restores the interrupted context;
- the kernel builds its own page tables, enables `NX` and `CR0.WP`, switches
  `CR3`, and keeps running — the firmware's identity map is no longer used;
- the kernel then moves into the top 2 GiB, at `0xFFFF_FFFF_8000_0000`: a boot
  stub builds a first table, identity-maps the image for the single instruction
  after the switch, and jumps high, and `paging::init` finishes the job and drops
  the identity map. A read of `0x0020_0000` — the address the kernel used to live
  at — must fault, and the self test asserts that it does;
- a direct map at `0xFFFF_8000_0000_0000` reaches physical memory, verified by
  reading it back;
- the physical frame allocator hands out three frames, the writes survive
  through the direct map, the frames are returned, and double frees panic;
- an unhandled exception or a panic prints the vector, the full register dump
  and a stack trace, then powers the machine off with a distinct exit code;
- the 8259 pair is remapped and masked, so no legacy IRQ can arrive on an
  exception vector;
- the local APIC is found through the ACPI MADT, whose tables are all
  checksummed, enabled through its MSR, and its MMIO window is mapped because it
  lies above the direct map's guaranteed floor;
- a 100 Hz periodic timer, calibrated against the PIT rather than assumed, drives
  a tick counter through a real interrupt gate;
- an IO APIC found through the MADT and programmed entry by entry, with each ISA
  IRQ mapped to the **global system interrupt** the firmware says it reaches — IRQ
  0 is GSI 2 on this board, IRQ 1 is GSI 1 — rather than to its own number, and
  every entry written masked and unmasked only once a handler exists;
- and a keyboard: the first device that ever interrupted the kernel about
  something the kernel did not start. A byte arrives on IRQ 1, the 8042
  controller's own configuration byte decides whether the scancodes are
  translated, both scancode sets are decoded, a release is counted and produces
  nothing, an `E0` prefix and the `E0 2A` some firmware emits on reset are eaten
  without swallowing the key that follows, and the characters land in a 64-byte
  ring that holds 63 of them before it starts dropping and counting. The test
  types `ofs1` through the real path — `0xD2` puts bytes in the controller's own
  output buffer, so the interrupt, the IO APIC, the handler and the ring are all
  exercised — fills the ring to prove the 64th character is dropped rather than
  written over the first, and holds a byte under `cli` to prove it arrives when
  interrupts come back;
- and the tick handler is not a fiction: the self test proves the interrupt
  fires, keeps firing, stops when interrupts are masked, and resumes;
- a kernel heap in an address window of its own, grown 2 MiB at a time from
  aligned runs of frames, with a boundary-tag layout whose self test proves that
  allocation, coalescing, alignment, `realloc` and `Box`/`Vec` all work, and that
  the arena does not grow for a working set that fits;
- and real ELF64 images are loaded into per-process user windows and entered at
  privilege level 3 through `iretq`, where they make syscalls (`log_write`,
  `proc_getpid`, `proc_exit`, `proc_fork`, `proc_wait`, `proc_exec`, and the
  `file_*` calls), get `-ENOSYS` for a number
  the kernel does not have and `-EFAULT` for a pointer that is not mapped, keep
  their registers across the call, and return to the kernel;
- and three of those processes run **at the same virtual addresses at the same
  time**, each preempted by the timer without asking for it, each reading back its
  own pid from its own data page after the others have written theirs. That is the
  assertion no bookkeeping can fake: with a shared window the read returns another
  process's pid. A fourth process executes `cli` — privileged — and the CPU stops
  it with a general protection fault that ends that process and leaves the other
  three running to completion;
- and one of those processes **forks itself**: the child finds the marker its
  parent wrote before the call, overwrites it, and the parent cannot see the
  overwrite, because the child's window is a copy and not a shared map. The parent
  then waits, which costs it the CPU — the first block in the kernel — and is
  resumed with its child's pid and status once the child has ended. A second wait
  gets `-ECHILD` rather than a hang;
- and that child **becomes a different program**: it reads its own pid into an
  argument list and calls `exec`, and the image that replaces it checks that the
  arguments arrived, that the pid is the same one, that the marker the previous
  image wrote now reads zero, and that the register it left behind is zero. The
  parent asks for an image that does not exist, gets `-ENOENT`, and checks it is
  still itself — a refused `exec` that changed anything would be worse than one
  that failed;
- and there is **a filesystem**, flat and in memory, so a path means something to
  somebody other than the linker: a program opens `motd` and reads the bytes the
  kernel seeded, rewrites `hello.txt` and reads its own bytes back, is refused when
  it tries to write the read-only entry (and finds the bytes unchanged afterwards),
  lists the namespace record by record in creation order, gets `-EBADF` from a
  closed handle, `-EISDIR` from reading a directory, `-ENOTDIR` from listing a file,
  `-EFAULT` from a pointer that is not a buffer, and `-ENOSPC` from both the
  sixteenth inode and the ninth handle. A forked child shares the body of an open
  file and not the position in it: the parent, after the wait, reads at its own
  offset and finds the bytes its child wrote there.
- and there is **a console a program can talk to**: `tty_read` blocks when the ring
  is empty instead of returning `-EAGAIN`, and the wait is real — two processes ask
  for a character, one key arrives, exactly one of them receives it, and the other
  finds the ring empty and blocks again. A process that asks for a character at a
  pointer it may not write is refused with `-EFAULT` *before* a character is spent
  on it; a process that asks for two bytes and finds one gets one. The kernel
  echoes nothing: what appears on screen is what the program prints, which is why
  the same slice adds `tty_write`, a raw byte channel with no pid prefix. And the
  shell is a real ring-3 program: it prompts, echoes as it reads, handles
  backspace, and says `bogus: no such command` to what it does not know — the boot
  test asserts the transcript, not the code that produced it.
- and two processes can **talk to each other** without naming each other: `pipe`
  makes one queue and two handles, the program forks, and 1025 bytes — one more
  than the queue holds — go from the writer to the reader without a single byte
  lost or out of order, because the writer blocks when the queue is full and is
  woken when the reader has taken something. The end of the file is the last
  writer closing and not an empty queue: the reader sees zero and stops, a write
  with no reader left is `-EPIPE`, the wrong end of the pipe is `-EBADF`, `seek` on
  it is `-EINVAL`, and a process that ends closes its ends — the test forks a child
  that dies without writing, and the read that was waiting for it returns zero
  instead of waiting for a process that no longer exists.
- and the shell **shows what the kernel has**: `ls` lists the namespace one name per
  line, `cat` prints a file and nothing else, `ps` prints the process table with the
  pid, the parent and the state, and `echo`, `help` and `exit` are still there. The
  line is a word, one space, and an argument taken literally — `ls  motd` asks for a
  name with a leading space and is told `no such file`, which is how the boot test
  knows the shell trims nothing. `ps` needs one call the kernel did not have, and it
  is the smallest one that answers the question: `proc_list` fills a buffer with
  16-byte records and says how many bytes it wrote, refusing a length that is not a
  whole record and a buffer the caller may not write before it writes anything. That
  refusal is checked from the other side of the boundary too: the filesystem test
  asks for 24 bytes, gets `-EINVAL`, and then finds its own pid in a whole table.

- and a process can have **more than one strand of execution** without a second
  address space: `thread_create` gives the caller a tid and starts it at an entry
  with one argument in `%rdi` and its own stack, and the new context finds the
  main thread's memory, reads the file it opened, and — because the handle table
  belongs to the process and its position is shared — reads the *next* byte of that
  file rather than the same one. `proc_getpid` in a thread answers with the process's
  pid, `ps` shows the process once however many threads it has, and a thread that
  blocks on `wait` leaves the others running: the test's main thread waits for a
  child while a thread of the same process asks the kernel what it thinks the
  process is doing and is told `running`. A thread that ends does not end the
  process, the leader's exit ends every thread it left behind, and a fault in any
  thread ends the whole process with the faulting vector as its outcome — a fact the
  boot test proves by requiring a line *never* to appear. `fork` and `exec` are
  refused in a thread, `thread_yield` switches when there is something to switch to
  and the kernel counts both, and a create that cannot be honoured — bad flags, an
  entry outside the code window, a misaligned or out-of-window stack, an unreadable
  request — is refused before a slot is taken.

- and memory is **handed out a page at a time, and shared until somebody writes**.
  The window's three slots are page tables of 512 four-KiB pages now, and a
  process's stack starts as a promise: nothing is mapped and nothing is allocated
  until the first access, which faults, gets a frame, and resumes the instruction
  that asked. The parent's 3 KiB program costs pages instead of six megabytes, and
  `fork` stopped copying: the child is handed the parent's frames read-only and the
  first write either side makes copies one page, in that process's space only. The
  boot test is two processes disagreeing about one address: the child reads what the
  parent wrote before the fork, its own write never reaches the parent, the parent's
  write after it never reaches the child, and a stack page the parent filled before
  the fork came back with the value in it. A page the kernel is handed by a syscall
  is filled the same way — the test reads and writes a stack page no instruction had
  ever touched, and a kernel that trusted the tables would have answered `-EFAULT`.
  The other half is what a page-fault handler must *refuse*: a read past the last
  segment and a read outside the window altogether each end the process at the
  address it died on, and two programs exist to prove that the kernel invents a
  page for neither.

![P1 boot slice console](docs/images/p1-console.png)

If your OVMF images live elsewhere, point the test at them:

```sh
OVMF_CODE=/usr/share/OVMF/OVMF_CODE_4M.fd \
OVMF_VARS=/usr/share/OVMF/OVMF_VARS_4M.fd make test
```

### Not there yet

`mmap`, priorities, and the UEFI secure-boot/Ed25519 path.
Those are the next slices; threads, demand paging and SMP are here, and the
scheduler now runs the machine's CPUs instead of one of them: application
processors come up through a real-mode trampoline, every CPU has its own block,
TSS, IST stacks and timer, and one ticket lock serialises the kernel while ring 3
runs on all of them. The shell runs its commands itself, and that is now the
end of the P1 acceptance line rather than a gap: there is no `PATH`, no running a
program by name, no redirection and no pipeline, even though the kernel has a pipe
that would carry one.
The keyboard driver keeps no modifier state, so `Shift`+`a` is `a`; the layout is compiled in; `E0`
keys produce nothing, and key repeat is not synthesized. The filesystem has one
directory and no `unlink`, so a body a program writes is never returned: the 64
KiB ceiling and the sixteen-inode table are what bound it. `fork` copies rather
than sharing, so it costs 6 MiB per call; copy-on-write is a slice of its own. The
scheduler is round-robin over a fixed table on one CPU.
The kernel now runs entirely in the top 2 GiB, which
[`specs/higher-half.md`](specs/higher-half.md) documents, a process can wait for
another one, which [`specs/process-lifecycle.md`](specs/process-lifecycle.md)
documents, a process can replace itself, which
[`specs/exec.md`](specs/exec.md) documents, there are files to open, read and
write, which [`specs/ramfs.md`](specs/ramfs.md) documents, a key pressed on the
keyboard reaches a buffer the kernel can read, which
[`specs/keyboard.md`](specs/keyboard.md) documents, and a process can wait for that
key and be woken by it, which [`specs/tty.md`](specs/tty.md) documents, and two
processes can pass bytes through a queue that belongs to neither of them, which
[`specs/pipe.md`](specs/pipe.md) documents, a person can list what the kernel
has from the console, which [`specs/shell.md`](specs/shell.md) documents, and a
process can have several contexts sharing one address space, which
[`specs/threads.md`](specs/threads.md) documents.
