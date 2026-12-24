# Store, Profiles and Generations

**Version:** 0.1 · **Status:** draft · **Applies to:** `ofs-store`, `ofs-snap`,
`ofs-pkg`

## 1. Scope

Defines the on-disk layout, profile (generation) semantics, garbage collection
and rollback behaviour that make every install reversible.

## 2. Layout

```
/system/store/<hh>/<blake3>/        object directory (immutable file content)
/system/store/<hh>/<blake3>.meta    CBOR: {refs, size, mode, origin_pkg}
/system/profiles/g<N>/manifest.cbor active package set, N monotonically increasing
/system/profiles/current -> g<N>
/system/profiles/boot-count        u32, incremented before boot, cleared after success
/apps/<id>/root -> /system/store/...           read-only application view
/apps/<id>/launcher.json                        launcher metadata
/state/<id>/                                    writable application data
```

`<hh>` is the first byte of the object hash in lowercase hex, to keep directory
sizes sane.

## 3. Profile manifest

Canonical CBOR:

```
{
  "generation": uint,
  "created":    text (RFC 3339),
  "reason":     text ("install", "update", "remove", "rollback", "system"),
  "parent":     uint | null,
  "packages":   [ { "id": text, "version": text, "runtime": text,
                    "digest": bytes(32) } ],   // sorted by id
  "kernel":     text | null,
  "ofs_api":    text
}
```

A profile is immutable once written. Creating a generation is an atomic rename
of a fully written directory.

### 3.1 The profile as this slice writes it

There is no directory rename and no symlink in this filesystem yet, so "atomic rename of a
fully written directory" becomes the atomicity the superblock already has: the profile is a
**file**, `profile-<N>` in `/system`, where `N` is the filesystem generation it was committed
in — and "which profile is current" is "the highest `N` in that directory", because a commit
either landed (and the superblock names it) or did not.

The manifest carries what the format requires of it and nothing more: `generation`, `parent`,
`reason`, `packages` (an array of one map per package: `digest`, `id`, `version`) and
`ofs_api`. The bytes are canonical CBOR — pairs emitted in the order their *encoded* keys sort
in, which is why the builder sorts them instead of writing them in the order this document
lists them.

The profile is written in the **same transaction** as the objects it names, so a generation
that has a profile has the files it lists; and a reinstall that writes no new object writes no
profile either, because a generation that names nothing new is a generation a rollback would
have to undo for no reason.

## 4. Operations

### 4.1 Install

1. Resolve dependencies against the current profile, producing a candidate set.
2. Verify every candidate package (signature, hashes, capabilities).
3. Extract new objects into the store (existing objects are reused).
4. Write `g<N+1>` with the new package set and `parent = N`.
5. Atomically move `current` to `g<N+1>`.
6. Remove programs from the runner that belonged to dropped packages.

Failure at any step leaves `current` untouched; unreferenced objects are
collected later.

### 4.1.1 What this slice's store does, and how far it is from §2

`specs/generations.md` §2 needs directories, a `current` symlink and a mounted tree of
`/system`; this filesystem has flat names and no symlinks yet. What the store can be today is
the part that makes it a *content-addressed* store rather than a copy: an object's name is
derived from its content, so an object that is already there is never written twice.

An object is named `obj-<32 hex>` — the first sixteen bytes of BLAKE3 over the file's bytes,
in lowercase hex — and install does this:

1. resolve `/system/store`, making `/system` and then `store` with one directory commit each if
   they are not there;
2. hash the payload file;
3. look `obj-<hash>` up inside `/system/store`;
4. if it is there, **reuse** it: nothing is written, and the install says so;
5. if it is not, write it in the same transaction as everything else, so the generation that
   names it names it once.

The directory is the part of §2 that this filesystem could not reach before: a store needs
somewhere to hang, and `/system` is a directory inode with a dirent of type 2 in the root,
which `commit::create_dir` writes. The profile lives beside the objects, in the same directory
and the same transaction, so a generation that has a profile has the objects it names.

What is still missing from §2 is the two-level fan-out (`<hh>/<blake3>`) and the refcount the GC
will need. The fan-out is for a filesystem with thousands of objects — with a handful, the level
that matters is the one that makes the path the documented one, and 256 directories is a
question to answer when the first profile holds that many packages.


### 4.2 Update

Same as install, with an additional rule: the previous object set MUST remain
referenced by `g<N>` so rollback requires no copying.

### 4.3 Remove

Removing a package that other packages depend on requires either `--force`
(documented as dangerous) or removing the dependents first.

### 4.4 Rollback

```
ofs-store rollback [--to <generation>]
```

- Sets `current` to the target generation.
- Does not delete anything.
- Records the action in `ofs-log` with the reason.
- After rollback, the next boot uses the rolled-back kernel if the profile pins
  one.

## 5. Garbage collection

- Reachability: an object is live if any profile directory references it.
- GC runs: on schedule (default weekly), on low disk (below 10% free), and on
  explicit request.
- Protected generations: `current`, the two most recent, the generation marked
  `pinned`, and any generation younger than 14 days.
- GC is journaled: a GC run writes an intent record before deleting and a
  completion record after. An interrupted GC is completed on next boot.
- GC never deletes an object referenced by a snapshot (`ofsfs` reference
  counting).

## 6. Boot counting and automatic rollback

| Event | Counter action |
|---|---|
| Before boot | increment `boot-count` |
| Successful session start (greeter ready) | reset to 0 |
| Boot reaches kernel but not greeter | unchanged |
| Counter reaches 3 | automatically activate `parent` generation, log the event |

The counter lives on `/system`, which is snapshotted, so a failed boot cannot
corrupt the recovery path.

## 7. Snapshots

- Every install/update/remove takes an `ofsfs` snapshot of `/system` named
  `pkg-<generation>` before writing.
- Snapshots are independent of generations: a generation can be rolled back even
  if its snapshot was pruned, because the store is content-addressed.
- `ofs-snap restore <path>` restores one file from any snapshot without touching
  the rest of the system.

## 8. Consistency rules

1. `current` MUST always point to a complete, verified generation.
2. A profile MUST NOT reference an object that does not exist.
3. Object directories are written to a temporary name and renamed into place.
4. fsync ordering: object data, then object metadata, then profile directory,
   then `current`.
5. `ofs-fsck` verifies 1–2 and repairs by rolling back to the newest valid
   generation.

## 9. Compliance tests

| ID | Test |
|---|---|
| `[gen/4.1]` | interrupted install leaves `current` unchanged and no dangling refs |
| `[gen/4.4]` | rollback restores exact file set (hash comparison) |
| `[gen/5.3]` | GC respects pinned, recent and snapshot references |
| `[gen/5.4]` | killed GC resumes correctly on next boot |
| `[gen/6.4]` | three failed boots roll back automatically |
| `[gen/8.5]` | fsck repairs a deliberately corrupted profile |
