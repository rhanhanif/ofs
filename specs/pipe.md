# Pipes

Status: normative for phase P1.

## 1. Scope

Two processes, one queue, one call that makes it and two that use it: a pipe is the
first kernel object that exists only because two programs want to talk. It is the
last syscall in the P1 acceptance line (`fork`/`exec`/`wait`/`pipe`).

Out of scope: named pipes and FIFOs (a pipe here has no name and no path), `select`
`/`poll`, non-blocking mode, `O_CLOEXEC`, socket pairs, and pipes as filesystem
entries. A pipe is not a file that happens to have no name: it has no inode, no
size in the namespace, and nothing may open it by path.

## 2. Why this exists

Every object until now belonged to one process. A file's bytes outlive the opener,
but one program at a time reads them, and the offset lives in the handle. A pipe is
the first thing whose *content* is a conversation: what one process writes is what
another process reads, in order, and neither of them can name the other.

That makes two new problems, and neither is about copying bytes. The first is
identity: the same pipe has to be reachable from two handle tables, and it has to
notice when the last holder of one end lets go — that is what turns "empty" into
"empty forever" and what a reader calls end of file. The second is waiting: a
reader with nothing to read and a writer with no room to write both have to stop,
and stopping is only safe when something else can start them again.

## 3. Model

A pipe is a ring of bytes, a count of readers and a count of writers. Nothing else.
The ring is what makes "full" and "empty" different states of the same object, and
the counts are what make the difference between "nobody has written yet" and
"nobody will ever write again" — the two states a reader must not confuse, because
one of them waits and the other returns zero.

The counts live with the pipe, not with the process, because that is where the
truth is: a pipe is open for writing while *some* handle somewhere points at its
write end, and which process holds that handle is the handle table's business. So
`fork` copies handles and increments counts; `close` and a process ending decrement
them; a pipe whose two counts are zero is a free slot again.

There is deliberately no separate release step. "Both counts are zero" and "the
slot is free" are the same fact stated twice, and `pipe` overwrites whatever a dead
pipe left in the slot, so a step that zeroed the buffer as well would be a step
nothing could observe (§5.1).

The waker is whichever process changed the state. Writing to a pipe can make a
reader runnable; reading from it can make a writer runnable; closing an end can do
either, because the last writer closing is what a reader's block ends with, and the
last reader closing is what a writer's block ends with (`-EPIPE`). As with the
console, every waiter is woken rather than one chosen: the ring decides who
proceeds, because the loser re-checks and blocks again.

Blocking, though, is not the console's kind. A character can arrive from outside
the scheduler — a key, an interrupt — so a console waiter may idle on its own stack
and wait for the hardware. A pipe's state can only change because a process ran, so
a pipe waiter never idles: if the only processes left are waiting on pipes, no
interrupt will save them and that is a deadlock worth naming rather than a hang.

## 4. Requirements

### 4.1 The object

P1. A pipe MUST be a kernel object with one ring buffer, one reader count and one
    writer count. It MUST NOT be a filesystem entry: no name, no inode, no path,
    nothing `file_open` can reach, and nothing `file_readdir` can list.

P2. A new pipe MUST start with one reader and one writer, and a capacity of 1024
    bytes.

P3. At most 8 pipes MUST exist at once. A call that would make a ninth MUST fail
    with `-ENOSPC` and create nothing.

### 4.2 The calls

P4. `pipe(pair)` (syscall `0x0204`, the IPC group) MUST write the read handle to `pair[0]` and the
    write handle to `pair[1]`, and return 0. A `pair` the caller may not write MUST
    be refused with `-EFAULT` and MUST NOT create a pipe or consume a handle. If
    there is no free pipe or fewer than two free handle slots, the call MUST fail
    with `-ENOSPC`, creating nothing and taking nothing.

P5. Pipe handles MUST live in the same table as file handles, in the same numbering,
    and MUST be closed by the same call. A process therefore has 8 handles in total,
    not 8 of each.

P6. `file_read` on a read handle MUST return up to `n` bytes in write order, and
    MUST NOT wait for the buffer to fill: one byte available is a read of one byte.
    On an empty pipe with at least one writer still open it MUST block. On an empty
    pipe with no writer left it MUST return 0, which is the only end-of-file a pipe
    has.

P7. `file_read` on a write handle MUST be `-EBADF`, and `file_write` on a read
    handle MUST be `-EBADF`: the handle names an end, and the wrong end is the wrong
    question, not an empty answer.

P8. `file_write` MUST append up to `n` bytes and return how many it accepted, which
    MAY be fewer than `n`. If the pipe is full it MUST block until at least one byte
    fits and then write what fits. If no reader is left it MUST return `-EPIPE` and
    take nothing.

P9. `file_close` on a pipe handle MUST decrement that end's count and free the
    handle. Closing the last writer MUST wake every reader (they see P6's zero);
    closing the last reader MUST wake every writer (they see P8's `-EPIPE`). When
    both counts reach zero the pipe MUST be free again, so the same slot can be used
    by a later `pipe`. Closing an end twice MUST be `-EBADF` the second time.

P10. `file_seek` and `file_stat` on a pipe MUST be `-EINVAL`. A pipe has no size and
     no position, and a number made up for either would be a number a program could
     believe.

### 4.3 Across processes

P11. `fork` MUST copy the handle table and MUST count the copy: after a fork both
     processes hold the same ends, and the pipe stays open until both have closed or
     ended. The pipe MUST outlive the process that created it for as long as any
     handle somewhere points at one of its ends.

P12. A process that ends MUST close every handle it holds before the next process is
     chosen, and MUST wake whoever that frees. A child that dies without closing its
     write end MUST NOT leave a reader waiting forever: its end closes with it.

P13. `exec` MUST keep the handle table, as it already does for files: a pipe
     survives the replacement of the image that holds it.

### 4.4 Waiting

P14. A blocked pipe call MUST use the scheduler's wait (`WaitFor::Pipe`), not a
     spin. The waker MUST be the process that changed the pipe's state, and it MUST
     wake every pipe waiter rather than one.

P15. A pipe wait MUST NOT idle on the hardware. If no process is runnable and no
     console waiter exists, the kernel MUST report a deadlock and stop rather than
     halt forever: a pipe changes only when a process runs.

### 4.5 Self test

P16. The ring-3 test `pipe` MUST, in one program: create a pipe; check that
     `file_read` on the write end and `file_write` on the read end are `-EBADF`;
     fork; have the child close the write end and read one byte at a time until it
     sees 0, counting and checking the order of the bytes; have the parent close the
     read end, write 1025 bytes in a loop that accepts short writes, close the write
     end, wait for the child, and check its status. 1025 is one more than the
     capacity, so the run cannot finish without the ring being full at least once,
     which is the write path the block exists for.

P17. The test MUST also check: `pipe` with a pointer it may not write is `-EFAULT`;
     writing after the reader is gone is `-EPIPE`; a closed handle is `-EBADF`;
     reading into a pointer it may not write is `-EFAULT`.

P18. The kernel's self test MUST create the `pipe` process, run it, require status
     0, and print the block and wake counters as evidence. The counters are printed,
     not asserted: which side blocks depends on the interleaving, and every
     interleaving that delivers the bytes correctly is a correct run.

## 5. Verification

| Marker | Proves |
|---|---|
| `pipe: a bad pointer creates nothing` | P4 |
| `pipe: read end and write end are different handles` | P4, P5 |
| `pipe: the wrong end is a bad handle` | P7 |
| `pipe: a pipe has no position` | P10 |
| `pipe: a reader waited for the first byte` | P6 |
| `pipe: 1025 bytes crossed the pipe` | P6, P8, P11, P16 |
| `pipe: the bytes arrived in order and none were lost` | P6, P8, P17 |
| `pipe: end of file after the last writer closed` | P9, P12 |
| `pipe: a closed handle is not a handle` | P9 |
| `pipe: writing to a pipe with no reader is refused` | P8, P9 |
| `pipe: the pipe was freed and the slot reused` | P9 |
| `pipe: a process that ends closes its end` | P12 |
| `pipe: a reader waiting when the writer ends is woken` | P9, P14, P15 |
| `pipe: eight slots served twelve pipes` | P3, P9 |
| `exec: the pipe survived the new image` | P13 |
| `pipe: N block(s), M wake(s)` (printed, not asserted) | P14, P18 |
| `pipe: pid N exited with status 0` (five processes, counted) | P18 |
| `pipe self test passed` | all of the above |

`pipe: 1025 bytes crossed the pipe` is counted and must appear exactly once: the
number is written by the child, so seeing it twice would mean two readers reached
the end of the file, which one pipe with one reader cannot do. The five `pipe: pid`
lines are counted for the same reason — this test forks four times and therefore has
five processes, and a run that reported four ended with somebody still waiting.

The bad-buffer check of P17 has no marker of its own: the child's `-EFAULT` read
happens on the byte stream it is checking, so a call that had consumed a byte would
break the order check two lines later. `pipe: the bytes arrived in order and none
were lost` is that marker.

**Why the two waits are separate cases.** A test that writes 1025 bytes and reads
them proves the bytes and nothing about who waited: if the reader keeps up, the
writer never has to stop, and a broken `block_until` in the write path still
delivers every byte. Both waits are therefore made unavoidable by the order the two
processes are given:

| Case | What it forces |
|---|---|
| the reader of the 1025 bytes spins several ticks before its first read | the ring fills while nobody is draining it, so the writer's last byte has nowhere to go and the write path must block |
| a second pipe where the reader reads one byte *before* the writer has written it | the pipe is empty with a writer still open, so the read path must block, and a zero would be the wrong answer |

Neither is a race, because in both cases the process that must wait is held back for
several timer ticks while the other one gets on with it.

### 5.1 How each was verified

Each assertion is checked by breaking the thing it asserts and confirming the boot
test fails. Recorded with what the run said, not what was expected.

| Broken on purpose | Observed |
|---|---|
| P6: an empty pipe with a writer left reads as end-of-file instead of blocking | `FAIL pipe: a reader waited for the first byte`, then `1025 bytes crossed the pipe (expected 1, found 0)` and the order, end-of-file and `-EPIPE` markers behind it; `pipe: pid 15 exited with status 105` (`STATUS_COUNT`), `PANIC: the pipe test reported a failed check`, `QEMU exit status 63`. The reader of the second pipe got a zero where the first byte belonged, and stopped. |
| P8: a full pipe accepts nothing instead of waiting for room | `pipe: pid 14 exited with status 102` (`STATUS_WRITE`), `FAIL pipe: 1025 bytes crossed the pipe (expected 1, found 0)`, `PANIC: the pipe test reported a failed check`, exit 63. The writer's loop counts a zero as a failure, which is what a full pipe that never waits is. |
| P9: closing an end does not wake anybody | `PANIC: deadlock: nothing can run while a process waits`, `QEMU exit status 63`, with the end-of-file markers missing: nothing else changes a pipe, so a reader parked when the last writer closed had nobody left to wake it. |
| P11: `fork` copies the handles without counting them | `pipe: pid 14 exited with status 102` (`STATUS_WRITE`), `FAIL pipe: 1025 bytes crossed the pipe (expected 1, found 0)`, exit 63: the parent's close of the read end was also the child's, so the child's own copy was already gone when it closed it. |
| P12: a process that ends leaves its handles in the table | `FAIL pipe: a process that ends closes its end`, `FAIL pipe: a reader waiting when the writer ends is woken`, `FAIL pipe: pid (expected 5, found 0)`, `PANIC: deadlock: nothing can run while a process waits`, exit 63. The writer had ended; its end had not, so the read waited for a process that no longer existed. |
| P7: the wrong end of a pipe answers instead of refusing | `FAIL pipe: the wrong end is a bad handle`, `pipe: pid 14 exited with status 99` (`STATUS_ENDS`), and with it every marker after it, because the parent's next step is built on that refusal. |
| P4: `pipe()` creates the pair before it checks the pointer | `FAIL pipe: a bad pointer creates nothing`, `pipe: pid 14 exited with status 100` (`STATUS_POINTER`): the leaked pair pushed the next pipe to handles 3 and 4, so the program died before it could even print the two-handles marker it had just earned. |
| P10: a pipe answers `seek` as if it had a position | `FAIL pipe: a pipe has no position`, `pipe: pid 14 exited with status 99` (`STATUS_ENDS`), then the same cascade. |
| P9: `close` on a write end does not decrement the writer count | `PANIC: deadlock: nothing can run while a process waits`, exit 63, with the end-of-file markers missing: a reader that never sees the last writer leave waits for a byte that will never come. |
| P13: `exec` drops the handle table along with the image | `pipe: pid 8 exited with status 121` (`STATUS_PIPE`), `FAIL exec: the pipe survived the new image`, `1 exec(s), 1 attempted` instead of 2, `PANIC: an exec test process reported a failed check`, exit 63. The image that replaced the old one read handle 1 and got `-EBADF`; the parent then died at its status check, so its own refused `exec` never ran either. |
| P9: `close` on a read end does not decrement the reader count | `FAIL pipe: writing to a pipe with no reader is refused` (the writer still saw a reader), `FAIL pipe: the pipe was freed and the slot reused`, `FAIL pipe: eight slots served twelve pipes`; `pipe: pid 14 exited with status 107` (`STATUS_EPIPE`), which is the wrong-answer path that check exists for. |

One break is recorded because it was *not* observable, and the code it applied to was
deleted instead of kept:

| Broken on purpose | Observed |
|---|---|
| freeing the pipe slot separately from the counts (`release_if_unused`) | no difference: `pipe self test passed`, `QEMU exit status 33`. A slot whose two counts are zero is already free — `create` looks for exactly that and overwrites the ring — so a step that also zeroed the buffer changed nothing a program could see. The function is gone; the invariant it expressed ("the counts are the only truth") is stated in §3. |

Four failures of the *test* were found this way and fixed, rather than recorded as
breaks that pass:

- the case for "a process that ends closes its end" first let the child end before
  the parent had read, so with the wake removed the run still passed. The child now
  spins several ticks first, which makes "the reader was blocked when the writer
  died" a fact instead of a race.
- the 1025-byte case first let the reader start at once, so the writer never had to
  block and the P8 break passed on one run and failed on another. The reader now
  spins first, and the break fails every time.
- the empty-pipe wait of P6 was not covered at all: the stream case could pass
  without any read ever blocking. It has its own pipe now, where the reader asks
  first and the writer writes later.
- the first version of the `-EFAULT` probe passed the bad pointer as the *handle*
  (`%rdi`) instead of the buffer, so it returned `-EBADF`; the test caught its own
  mistake with `pipe: pid 15 exited with status 103` (`STATUS_READ`).

## 6. Deliberate limitations

- No name, no path, no `O_NONBLOCK`, no `select`: a program that wants to read a
  pipe and a console at once cannot, and one that reads a pipe it is also writing
  can deadlock itself.
- No partial-write protocol beyond a short count: a writer that accepts less than it
  asked for must come back, and nothing tells it when.
- One page of ring at most (1024 bytes): a pipe is for conversations, not for
  streaming a file through, and the capacity is small enough that a test can fill it
  on purpose.
- A deadlocked pipe is reported and stops the machine. There is no timeout and no
  way to break one with a signal.
- `-EPIPE` and not `SIGPIPE`: there are no signals yet, so a writer that has lost its
  reader is told by the return value. When signals exist this is the call that raises
  one, and the return value will stay as it is.
