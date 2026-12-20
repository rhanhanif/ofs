# The shell

Status: normative for phase P1.

## 1. Scope

`sh` is the only program in this system written for a human rather than for a
check, and this document is about the commands it runs itself. Out of scope: a
`PATH`, executing a program by name, redirection, pipelines, quoting, globbing,
job control and history. Those are not missing by accident — see §6.

## 2. Why this exists

The P1 acceptance line asks for a shell that provides `ls`, `cat`, `echo` and
`ps`. The interesting word is "provides": a program that can only run its own
builtins is a program that cannot show what the kernel can do, but a program that
shells out to other images needs a `PATH`, an argument convention for the
programs, and a way for a child to inherit the console — three decisions that
belong to the slice that adds a second executable, not to the one that adds four
commands.

So this slice is the smallest thing that makes the kernel's two new objects
visible from the console: the namespace (`ls`, `cat`) and the process table
(`ps`). It also adds the one call those commands need and the kernel did not have
yet: a way to look at the process table from ring 3 without being told a pid
first.

## 3. Model

The shell reads a line one character at a time, and when the line ends it runs
it. A line is a command word, optionally followed by one space and one argument.
Nothing else is quoted, escaped, split or expanded: the bytes after the first
space are the argument, spaces included.

That is a decision about what a line means, and it is this slice's whole
grammar. `cat motd` and `cat  motd` differ, `cat "motd"` passes a name with
quotes in it, and `ls /` and `ls` are the same command because the root is the
only directory there is.

Output goes through `tty_write` — the console's raw side, no pid prefix, no line
ending added. A command that fails prints what it was, what it was asked to do,
and why, on one line, because a diagnostic that a reader cannot connect to the
command they typed is a diagnostic that trains them to ignore diagnostics.

## 4. Requirements

### 4.1 The line

S1. The shell MUST be a ring-3 program. No kernel code MUST parse a line, and no
    command MUST be runnable from the kernel.

S2. A line MUST be a command word, optionally followed by exactly one space and
    an argument; the argument MUST be taken literally, including further spaces.
    A line of only spaces MUST be an unknown command whose word is empty, and an
    empty line MUST do nothing. A command word MUST match a command exactly, so
    `lsx` MUST be an unknown command and not `ls`, and `ls` MUST be recognised only
    when the word ends where the space begins.

S3. A command word MUST be matched exactly and case-sensitively. Anything else
    MUST produce `<word>: no such command` on one line, where `<word>` is the
    bytes up to the first space and not the whole line.

### 4.2 The commands

S4. `echo <text>` MUST print the argument and end the line; a bare `echo` MUST
    print an empty line.

S5. `ls [path]` MUST list the directory named by the argument, or the root when
    there is none: one name per line, in table order, as `file_readdir` returns
    them. The directory itself MUST NOT be listed, because `file_readdir` does not
    return it (`specs/ramfs.md` F17): `/` is where the entries are, not one of
    them. It MUST refuse a path that is not a directory with `ls: <path>: not a
    directory`, and a name it cannot open with `ls: <path>: <reason>`.

S6. `cat <path>` MUST write the file's bytes to the console unchanged, in
    chunks, and MUST stop at the end of the file without adding a newline. A
    bare `cat` MUST be `cat: no file named`, and a path it cannot open MUST be
    `cat: <path>: <reason>`.

S7. `ps` MUST print a header line and then one line per process that exists,
    with the pid, the parent's pid and the state, in that order and in table
    order. The state MUST be one of `ready`, `running`, `waiting`, `zombie`.

S8. `help` MUST list the commands, and `exit` MUST end the shell with status 0.

S9. A path longer than the namespace allows MUST be refused with `cat: the name
    is longer than the namespace allows` (or `ls:`, from the same words), and not
    truncated to something that might exist. A command that opened a handle MUST
    close it before it returns.

### 4.3 The call `ps` needs

S10. `proc_list(buf, n)` (syscall `0x0007`) MUST write 16-byte records to `buf` —
     `u32 pid`, `u32 parent`, `u32 state`, `u32 reserved` — for every process
     whose slot is in use, in table order, and return the number of bytes
     written. Free slots MUST NOT produce a record.
     `state` MUST be 1 ready, 2 running, 3 waiting, 4 zombie.

S11. `proc_list` MUST return `-EFAULT` for a buffer the caller may not write,
     `-EINVAL` when `n` is not a multiple of 16, and MUST NOT write past `n`.
     When the caller's buffer is smaller than the table, it MUST fill what fits
     and say so by returning exactly `n` bytes.

## 5. Verification

The transcript is the assertion. The boot test types the session through the
keyboard controller, so every marker below is a line the shell printed back:

| Marker | Proves |
|---|---|
| `ofs> ls` (three times) | S5, S2 |
| `motd` and `hello.txt` on lines of their own | S5 |
| `ofs> cat motd` then `OFS is a kernel, not a distribution.` | S6 |
| `ofs> ps` then `PID  PPID STATE` and a `<pid> <ppid> running` row | S7 |
| `ls: motd: not a directory` | S5 |
| `cat: nosuch: no such file` | S6 |
| `ls:  motd: no such file` | S2 |
| `bogus: no such command`, exactly once | S3 |
| `cat: the name is longer than the namespace allows` | S9 |
| `echo hi` and `hi` on lines of their own | S4 |
| the six `help` lines, each on its own | S8 |
| `tty: shell pid ` once, and its status 0 | S8 |
| `[ofs-user pid 9] the process table arrives in whole records` | S10, S11 |

The `ls` case for S2 needs two spaces to mean anything: `ls motd` and `ls  motd`
differ only in the argument, and the answers — `not a directory` against `no such
file` — are what tell a shell that takes the bytes literally from one that trims.

`bogus arg` is the same trick for S3: the marker is the word `bogus` followed by
the complaint, so a shell that echoed the whole line would print `bogus arg: no
such command` and fail a line-exact check.

`proc_list` is checked in `user/fs.asm` rather than through the shell, because the
refusals of S11 are what a program does when it makes a mistake, and a shell
typed at by a human has no way to make one on purpose. Its marker sits in the
filesystem test's own run: `EINVAL` for 24 bytes, `EFAULT` for a pointer outside
the window, and then a whole table in which this process finds itself in the
running state.

### 5.1 How each was verified

Each assertion is checked by breaking the thing it asserts and confirming the boot
test fails. Recorded with what the run said, not what was expected.

| Broken on purpose | Observed |
|---|---|
| S3: the unknown-command message prints the whole line | `FAIL bogus: no such command`, `FAIL bogus: no such command (expected 1, found 0)`, exit 1: the line the test typed was `bogus arg`, and the shell repeated it as one word. |
| S2: a line of only spaces is treated as an empty line | `FAIL : no such command (not a line of its own)`, exit 1: the complaint disappeared, and with it the only line in the transcript that has no word before the colon. |
| S2: the argument is trimmed of leading spaces | `FAIL ls:  motd: no such file`, exit 1: with the spaces gone the shell answered `ls: motd: not a directory`, which is what `ls motd` says. |
| S4: `echo` is not a command | `FAIL hi (no line of its own after the command)`, exit 1: the shell said `echo: no such command` and never printed the argument. |
| S5: `ls` returns without listing | `FAIL motd (not a line of its own)`, `FAIL hello.txt (not a line of its own)`, and with them both `ls:` messages, because a directory that was never opened cannot be refused either. |
| S6: `cat` opens the file and prints none of it | `FAIL OFS is a kernel, not a distribution. (not a line of its own)`, exit 1: the handle was opened and closed correctly, so only the content check noticed. |
| S7: every state is reported as ready | `[ofs-kernel] fs: pid 9 exited with status 157`, `FAIL [ofs-kernel] fs self test passed`, `PANIC: the filesystem test process reported a failed check`, exit 63: the filesystem test asks the table about itself first, so the wrong number stopped it before the shell ever ran. |
| S8: `help` prints nothing | all six `help` lines reported `(not a line of its own)`, exit 1. |
| S10: a record carries the parent where the pid belongs | `[ofs-kernel] fs: pid 9 exited with status 157`, `PANIC: the filesystem test process reported a failed check`, exit 63: the process could not find its own pid in the table, which is the check the field order exists for. |
| S11: a length that is not a whole record is rounded up instead of refused | `[ofs-kernel] fs: pid 9 exited with status 157`, `PANIC: the filesystem test process reported a failed check`, exit 63: 24 bytes became 32 and the `-EINVAL` check failed. |
| S9: a long name is truncated to the buffer instead of refused | `FAIL cat: the name is longer than the namespace allows`, exit 1: 30 letters became 23, and the shell reported `cat: aaaa...a: no such file` for a name it had invented. |
| S9: `ls` returns without closing the directory | **no difference**: every marker passed, `QEMU exit status 33`. The shell is the only holder, so when it ends `exit_current` closes what it left (`specs/pipe.md` P12), and the check that would have seen it — the handle count — is made after the process has already exited. Eight handles are also more than the session opens: three `ls` and two `cat` cannot exhaust the table, so a leak has no consequence a transcript can show. The requirement is kept as an implementation rule, and the kernel's own `0 handles open` in the filesystem test is where close-on-exit is verified. |
| S11: the buffer is not checked before it is written | `PANIC: unhandled cpu exception`, exit 63: the kernel wrote to a user address it had never validated, which faults at CPL0 — this is the break that shows the check is a safety property and not a courtesy. |

Three branches were deleted instead of recorded, because they could not be taken:
`ls`, `cat` and `echo` each checked that the byte after the command word was a
space. The word scan stops at the first space, so a word shorter than the line is
*always* followed by one, and the check was a claim about an impossibility. The
words are matched by their length, which is what makes `lsx` an unknown command:
three letters is not `cat`, and nothing had to inspect the bytes after them.

One failure of the *test* was found this way and fixed: the first version of the
`proc_list` case passed the buffer in `%rsi` and the length in `%edx`, copying the
`file_read(handle, buf, n)` convention, so the kernel read a stale `%rdi` as the
buffer and the call was refused. It looked like a kernel bug for two runs until
the test was instrumented; the lesson recorded here is that a new call whose
argument order differs from its neighbours is the easiest thing in the slice to
get wrong.

## 6. Deliberate limitations

- No `PATH`, no running a program by name: every command is this program's own
  code, and the images in the namespace are there for `exec` tests, not for a
  user to type.
- No quoting, escaping or globbing: a name with a space in it cannot be typed.
- No redirection and no pipelines, even though the kernel now has a pipe that
  would carry one. `ls | cat` is the next slice's question, not this one's.
- No arguments beyond one: `ps` takes none, and any command followed by a word it
  does not expect is an unknown command rather than a command with an ignored
  argument.
- The line is 63 bytes. A longer line is not split and not truncated into
  something that runs: the extra bytes are dropped as they are typed, and the
  line that runs is the first 63.
- `ps` shows the kernel's view and not the shell's: no users, no CPU time, and a
  zombie is `zombie` until its parent waits for it.
