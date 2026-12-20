# The keyboard

Status: normative for phase P1.

## 1. Scope

The PS/2 keyboard behind the 8042 controller: bringing the controller to a known
state, translating scancodes, and a byte buffer a reader can drain.

Out of scope: USB human interface devices, the mouse and its second port, key
repeat, modifier state and keymaps beyond the ASCII a US layout produces,
`E0`-prefixed keys (the arrows and the keypad), and any call that lets a process
read the buffer — that is the shell's slice, and this one stops at the kernel
having the bytes in order.

## 2. Why this exists

Everything the kernel has done so far it started itself. An interrupt from a
device is the first thing that arrives because *somebody else* did something, and
the first device worth having is the one a human types on: without it there is no
shell, and without a shell the system is a set of self tests that print.

It is also the first driver, and a driver is mostly a small number of rules about
timing that a kernel cannot get wrong quietly: the controller has a status port
that says whether it is ready, a data port that must be read exactly once per
byte, and an interrupt that can arrive while the previous byte is still unread.

## 3. Model

The controller is polled for readiness and interrupt-driven for data. A byte
arrives as an interrupt on IRQ 1, the handler reads port `0x60`, translates it,
and pushes the character into a 64-byte ring. Nothing else runs in that handler:
it does not print, it does not allocate, and it must finish whether or not anybody
is waiting for the byte.

## 4. Requirements

### 4.1 The controller

K1. Before interrupts are enabled for IRQ 1, the controller MUST be brought to a
    known state: the output buffer drained of anything firmware left in it, the
    first port enabled, and the first port's interrupt bit set in the configuration
    byte.

K2. Every access MUST wait for the status register's ready bit — input buffer
    empty (`0x02`) before a write to `0x64` or `0x60`, output buffer full (`0x01`)
    before a read from `0x60` — and the wait MUST be bounded. A controller that
    never becomes ready MUST be reported, not waited on forever.

K3. The scancode set in use MUST be read from the configuration byte's translation
    bit and MUST be reported. Translation on means set 1; translation off means the
    keyboard's own set reaches the kernel. Both sets MUST be decoded: firmware
    usually translates, and QEMU on the reference machine does not, so a driver that
    supports one of them works on half the machines it will ever meet and says
    nothing useful on the other half.

K4. The driver MUST NOT unmask IRQ 1 before its handler is registered
    (`interrupts.md` R25).

### 4.2 Interpreting a byte

K5. A make code MUST produce the character the US layout assigns to it in the set
    in use, or nothing when the scancode has no character (modifiers, `Caps Lock`,
    function keys). Only the main block and the numeric keypad have characters.

K6. A release MUST produce no character and MUST be counted, in whichever form the
    set spells it: bit 7 set in set 1, an `F0` prefix in set 2. Key release is
    information this slice does not keep, but it must not be mistaken for a press.

K7. `E0` MUST be consumed as the prefix of the key that follows it, and neither the
    prefix nor the bytes it introduces MUST produce a character — including the
    `E0 F0 <code>` release of an extended key in set 2, which is three bytes for one
    key. `E1` (the `Pause` key) MUST be skipped the same way. The `E0 60` and
    `E0 2A` sequences some firmwares emit on reset MUST NOT leave the decoder in a
    state where the next real key is swallowed as an extension byte.

K8. The handler MUST check the status register before it reads the data port, and
    MUST tolerate being entered with nothing to read: the controller can raise
    IRQ 1 for a byte a previous entry already took, and a blind read on that entry
    returns whatever the port last held rather than nothing.

### 4.3 The buffer

K9. The buffer MUST be a 64-byte ring holding characters in arrival order, and
    both sides MUST be safe with interrupts enabled: the handler writes and any
    reader reads without either one masking them. It MUST NOT keep a count that
    both sides update, because a counter two contexts increment loses an update
    the first time one of them is interrupted inside the increment. Empty and full
    MUST instead be distinguishable from the two indices alone, which costs one
    reserved slot — so the ring holds 63 characters at once, not 64.

K10. A full buffer MUST drop the new character and count the drop. It MUST NOT
     overwrite a character a reader has not taken: a shell that loses the byte you
     typed is annoying, one that silently reorders them is undebuggable.

K11. Reading MUST return the oldest character first, and a read from an empty
     buffer MUST say so rather than return a stale byte.

### 4.4 Self test

K12. The self test MUST inject scancodes through the controller's own "write to
     output buffer" command (`0xD2` on port `0x64`, then the byte on `0x60`), so
     the path exercised is the one a real key takes from the output buffer onward:
     the 8042 raises IRQ 1, the IO APIC delivers it on vector `0x41`, the handler
     translates, the buffer holds it.

K13. The self test MUST require that at least one interrupt served the injected
     bytes — the handler drains everything the controller holds, so one interrupt
     can serve several, and requiring one per byte would assert a coincidence of
     timing — that the press and release counts are the ones the byte sequence
     implies, and that the buffer held exactly the characters injected, in order.

K16. A byte that arrives while interrupts are masked MUST be served once they are
     unmasked, and MUST NOT reach the buffer before then. The edge is latched by
     the IO APIC; a mask that loses it would lose the first key typed after any
     critical section.

K15. The self test MUST fill the ring to its capacity and inject one more
     character, requiring that the capacity's worth came back in order, that the
     extra one was not among them, and that the drop count rose by exactly one.

K14. The self test MUST read the buffer back to empty, so that a later reader
     starts with nothing rather than with the test's leftovers.

## 5. Verification

| Marker | Proves |
|---|---|
| `ioapic: id ` | R20, R21, R27 |
| `ioapic: ` ` redirection entries, gsi base ` | R22 |
| `kbd: controller ready, scancode set ` | K1, K2, K3 |
| `kbd: irq 1 -> gsi 1 on vector ` | R23, R24 |
| `kbd: irq 1 unmasked` | R25, R26 |
| `kbd: 9 bytes injected, 4 characters, 1 release` | K5, K6, K7, K12, K13 |
| `kbd: the buffer holds "ofs1"` | K9, K11, K13 |
| `kbd: the buffer is empty again` | K14 |
| `kbd: a byte held while masked arrived when they came back` | K8, K16 |
| `kbd: 63 characters fit, the 1 after them was dropped` | K9, K10, K15 |
| `kbd: 1 byte(s) dropped since boot` | K10 |
| no `irq: unhandled vector` | R25, R26: nothing is enabled that nobody serves |
| `kbd self test passed` | all of the above |

The byte count in that line depends on the set — nine bytes for set 1, ten for set
2 — so the character count, which does not, is the half that matters. CI runs set
1 (translated), which is what firmware normally leaves the controller doing.

### 5.1 How each was verified

Each assertion is checked by breaking the thing it asserts and confirming the boot
test fails. Recorded with what the run said, not what was expected.

| Broken on purpose | Observed |
|---|---|
| the handler reads the data port without checking the status bit | `9 bytes injected, 96 characters, 16 release` — sixteen reads of a port with nothing in it, each counted as a key |
| a break code is treated as a make code | `9 bytes injected, 5 characters, 0 release` |
| the `E0` prefix is ignored, so the byte after it is decoded | `9 bytes injected, 6 characters, 1 release` |
| a full ring overwrites instead of dropping | `PANIC: a full keyboard buffer did not drop exactly the last byte` |
| the line is unmasked before the handler is registered | **no difference** — see below |
| the line is never unmasked | `9 bytes injected, 0 characters, 0 release` then `PANIC: the keyboard did not see the keys it was given` |
| the scancode set is read from the inverted bit of the configuration byte | `scancode set 2 (untranslated)`, `10 bytes injected, 4 characters` — the set-1 bytes happen to decode, and the wrong table shows up later as `PANIC: a byte held while interrupts were masked was lost` |
| the redirection entry names GSI 0 instead of the GSI the MADT gives | `irq 1 -> gsi 0 on vector 0x0000000000000041`, `0 characters` |
| the entry's destination is an APIC id that does not exist | **no difference** — see below |
| the wait loop reads plain, non-atomic buffer state with no `hlt` | `5 bytes injected, 0 characters, 0 release` then `PANIC: the keyboard did not see the keys it was given` |

Three of those are worth a paragraph, because a row that says "no difference"
is a row that says something about the machine:

- **The unmask-before-handler window cannot be observed here.** Nothing types
  during boot, so between `unmask` and `irq::register` no byte exists to be
  delivered. The ordering is held by the shape of the code rather than by the
  test: `route` writes the entry with the mask bit set and `unmask` is a separate
  call, made after the handler is registered, and the dispatcher reports an
  interrupt on a vector with no handler (`irq: unhandled vector`) rather than
  swallowing it — the boot test asserts that line is absent.
- **The destination field is not honoured by this firmware.** Addressing the
  entry to APIC id `0xFF`, which no processor has, changed nothing: QEMU delivered
  the interrupt anyway. So the boot test cannot prove that the entry names the
  boot processor; it proves only that an entry was written to a line, and the id
  in it comes from the APIC's own id register rather than a constant.
- **The `hlt` became an optimisation, not a requirement.** The original failure
  was a wait loop over plain `static mut` state with an empty body: the compiler
  read the state once and the test compared counters before the machine had
  delivered a byte. Replacing the buffer's state with atomics made the same empty
  loop correct — the compiler cannot fold an atomic load — so what remains is that
  `hlt` stops the loop from burning a core for the 200 ms it may wait. Both changes
  went in, and either alone would have passed this test; the atomics are the
  correctness argument, `hlt` is the politeness.

## 6. Deliberate limitations

- No modifiers: `Shift`+`a` arrives as `a`, because the shift state is not kept.
  A keymap is a later slice with a reason to exist.
- The US layout is compiled in. There is no keymap file, and there is no argument
  about which layout a machine should default to.
- `E0`-prefixed keys produce nothing, so the arrow keys do not exist yet, and
  `Pause` is skipped rather than decoded.
- No key repeat: the controller does not repeat on its own, and this driver does
  not synthesize it.
- The self test injects bytes at the output buffer. Everything from there on is the
  real path; the keyboard's own serial link and a human pressing a key are the two
  parts the test does not cover, and the boot test cannot cover them — it has no
  way to press a key.
- One port, one keyboard. The second PS/2 port is untouched.
- No interrupt source override is exercised: the only one this machine's MADT
  carries is IRQ 0 to GSI 2, and the timer is the local APIC's timer, not ISA IRQ
  0. The lookup is written and its break is recorded above (assuming the identity
  gives GSI 0 and no interrupts); a machine whose keyboard is not on GSI 1 is
  still untested.
- The handler takes up to sixteen bytes per entry, but no more than one can ever be
  pending: the controller's output buffer holds a single byte, and the injection
  command that the test uses for its input drops a byte written while that buffer
  is full. So the loop's upper bound is unreachable here and the boot test cannot
  prove the draining half of it — only the status check that makes an empty entry
  harmless. The loop stays because a real controller can raise IRQ 1 for a byte a
  previous entry already took, and sixteen is a bound rather than a promise.
