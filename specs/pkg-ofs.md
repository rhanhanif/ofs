# `.ofs` Package Format

**Version:** 0.1 · **Status:** draft · **Applies to:** `ofs-pkg`, `ofs-store`,
`ofs-build`

## 1. Scope

Defines the on-disk container, the payload archive, the manifest, and the
signing rules for every OFS installable object: applications, runtimes, drivers,
themes, kernel updates, and wrapped Windows or Android payloads.

## 2. Container layout

```
offset  size   content
0x00    8      magic "OFSPKG\0\0"
0x08    2      format major (u16le) = 1
0x0A    2      format minor (u16le) = 0
0x0C    4      header length (u32le)
0x10    4      flags (u32le): bit0 signed, bit1 delta, bit2 encrypted(none yet)
0x14    8      total file length (u64le)
0x1C    8      payload offset (u64le)
0x24    8      payload length (u64le)
0x2C    8      manifest offset (u64le)
0x34    4      manifest length (u32le)
0x38    4      cbor length (u32le)
0x3C    4      cbor offset follows header (u32le, relative to 0x40)
0x40    ...    CBOR metadata header
        ...    manifest (UTF-8 TOML)
        ...    payload (ofsarc stream)
        ...    SBOM (canonical CBOR, sorted by path)
        ...    signature block
```

All offsets are absolute from the start of the file. Fields are fixed-width and
little-endian; readers MUST reject a file whose declared total length differs
from the actual file size.

## 3. CBOR metadata header

Canonical CBOR (RFC 8949 §4.2: shortest form, definite lengths, map keys sorted
by encoded bytes). Required keys:

| Key | Type | Meaning |
|---|---|---|
| `id` | text | reverse-DNS package identifier, `[a-z0-9._-]`, 3–128 chars |
| `version` | text | SemVer 2.0.0 |
| `arch` | text | `x86_64` (only value in v1) |
| `kind` | text | `app`, `runtime`, `driver`, `theme`, `kernel`, `meta` |
| `runtime` | text | `native`, `win32-x86_64`, `win32-x86`, `android`, `linux-elf` |
| `payload_hash` | bytes(32) | BLAKE3 of the payload region |
| `manifest_hash` | bytes(32) | BLAKE3 of the manifest region |
| `sbom_hash` | bytes(32) | BLAKE3 of the SBOM region |
| `installed_size` | uint | bytes after extraction |
| `api_min` | text | minimum `ofs_api` version required |

Optional: `epoch` (int, default 0), `conflicts` (array of ids),
`provides` (array of virtual ids), `signer` (text), `build_id` (text).

## 4. Manifest

Human-readable TOML. The CBOR header is authoritative for machine decisions; the
manifest documents intent and provides capability requests.

```toml
[app]
id = "com.vendor.notepadpp"
name = "Notepad++"
version = "8.7.1"
kind = "app"
runtime = "win32-x86_64"
entry = "notepad++.exe"
summary = "Text editor"
license = "GPL-3.0-or-later"
homepage = "https://example.invalid"

[requires]
ofs_api = ">=1.2"
runtimes = ["ofs-win32>=1.0"]

[caps]
fs = ["/state/{app}/**", "/home/{user}/Documents/**"]
net = []
input = ["keyboard", "pointer"]
display = ["window"]
devices = []
```

`{app}` and `{user}` are expanded by the installer. Capability names are defined
in [`sandbox.md`](sandbox.md).

Validation rules:

1. `caps` is mandatory, even if empty, for `kind = "app"`.
2. No capability may grant write access to `/system` unless
   `kind = "driver"` or `kind = "kernel"`.
3. `entry` MUST exist in the payload and MUST match the declared `runtime`.

## 5. Payload: `ofsarc`

A simple, verifiable archive:

```
"OFSARC\0\0" | u32 block_size (default 65536) | u32 file_count
repeated record:
   u8  type            (0 = file, 1 = dir, 2 = symlink, 3 = hardlink)
   varint path_len
   bytes path          (UTF-8, no leading '/', no "..", no control chars)
   varint mode         (POSIX mode bits, only 0o777 and setuid stripped)
   varint mtime        (seconds since epoch)
   varint size         (0 for dir/symlink)
   varint data_len     (compressed length, 0 for dir/symlink)
   bytes  data         (compressed with OFSC)
```

- OFSC is a block codec with two modes: `fast` (LZ4-compatible dictionary-free,
  ~500 MB/s decompression) and `dense` (zstd-level ratio, slower). The codec
  identifier is stored per record.
- Paths MUST be normalised and MUST NOT escape the install root.
- Symbolic links MUST NOT be absolute and MUST NOT contain `..`.
- Hardlinks are restricted to paths inside the same package.
- Setuid/setgid bits are stripped; capabilities are granted only via `caps`.

## 6. SBOM

Canonical CBOR array of `{path, size, blake3, mode}` sorted by `path` bytes,
plus a `provenance` map: `builder`, `build_time`, `source_ref` (commit hash),
`reproducible` (bool). The installer MUST verify every extracted file against
the SBOM and abort on mismatch.

## 7. Signature block

```
u16 algos (bitmask) | u16 signer_count | u16 signature_len
Ed25519 signature (64 bytes) over: header || CBOR || manifest || payload || SBOM
key id (bytes(8)) = BLAKE3(public_key)[..8]
public key (bytes(32))
```

Verification rules:

1. At least one signature MUST verify against a key in the active trust set
   (`/system/keys/{repo,author}`).
2. In Developer Mode, unsigned packages MAY be installed; the action is logged
   and the package is flagged `untrusted` permanently.
3. A package whose `payload_hash` does not match the header MUST be rejected
   before extraction.

## 8. Installation sequence

1. Read the fixed header; validate magic, version, lengths, total size.
2. Verify `payload_hash`, `manifest_hash`, `sbom_hash`.
3. Verify signature against the trust set.
4. Parse the CBOR header and manifest; validate ids, capabilities, `entry`.
5. Check dependency resolution against the target profile (see
   [`generations.md`](generations.md)).
6. Extract into the content-addressed store, verifying each file against the
   SBOM.
7. Create the app view (`/apps/<id>/root`), sandbox definition and launcher
   entry.
8. Commit a new generation atomically.

Any failure at steps 1–8 MUST leave the previous generation active and collect
partially written store objects.


### 8.2 What removing each check did

The checks `Header::read` makes are the format's, in the format's order (`§2`, `§8` step 1).
Each was removed once and the boot re-run against the same vector, damaged one field at a
time — because a vector that is correct exercises no refusal at all:

| Break | What the boot said |
|---|---|
| the magic not checked | `pkg: a magic that is wrong was accepted`, and the numbers printed after it are whatever those eight bytes happen to mean |
| the version not checked | `pkg: a version that is wrong was accepted`: a 2.0 container read as 1.0 |
| the header length trusted | `pkg: a header length that is wrong was accepted`: metadata read from wherever the field points instead of at 64 |
| the total length trusted | `pkg: a total that is wrong was accepted`: a truncated package read as if its last region were there |
| a region's bounds not checked | `pkg: a manifest offset that is wrong was accepted`: a region named past the end of the file |
| a signed container read anyway | not yet broken: the check refuses a `flags.signed` container by name (`flags 1, and this kernel does not verify signatures yet`), and its absence has not been run |

The signed row is written as owed rather than as measured, because the break has not been
run: a table that mixes the two would be worse than one with a gap in it.

The bounds row is the interesting one. Its first run showed **no difference at all**, because
the four mutations above are all caught by the checks that come before it — the bounds check
never saw a file with every earlier field true and a region past the end. A check that no
input reaches is not a check, so a fifth mutation was added that moves the manifest offset
and nothing else, and the break then showed what the check is for. That mutation then had to
move *further* when the vector grew from 652 to 770 bytes: an offset of 511 for 207 bytes is
inside a 770-byte file, so the damaged copy was legitimate and the check correctly accepted
it. The test was wrong and the reader was right — the second time in this slice that a
failure was the test's fault, which is why the mutation names the number it expects.

The lesson generalises and is recorded here rather than in a commit message: a break table
proves the *pair* — the check and the input that reaches it — and a negative result means one
of the two is missing, not that the check is decoration.

### 8.1 The vector the writer and the reader share

A package's layout is only checked by two implementations agreeing on one file, the same
discipline the filesystem's checksum got. `scripts/mkpkg.py` writes one, and the numbers
below are what it writes for a package of one file (`hello.txt` = `Hello from a package.`,
id `com.example.hello`, version `1.0.0`):

| Field | Value |
|---|---|
| total | 770 bytes |
| metadata (CBOR) | at 64, 256 bytes |
| manifest (TOML) | at 320, 207 bytes |
| payload (`ofsarc`) | at 527, 98 bytes |
| flags | 0 (unsigned) |

The vector holds **two** payload files (`hello.txt` = `Hello from a package.` and
`readme.txt` = `Second file, one generation.`) because an install is a set: one generation
for the whole package or none of it, and a one-file vector cannot tell those apart.

A kernel reader that prints different numbers for the same file is a reader that disagrees
with the format, and no test of either side alone can see it. The signature block is absent
in this vector on purpose: `flags.signed` is 0, and a signature over nothing is worse than
none — §7's trust set is the slice that has something to verify against.

### 8.3 What this slice installs, and what it does not

Step 6 of §8 is "extract into the content-addressed store, verifying each file against the
SBOM", and step 8 is "commit a new generation atomically". This slice does the second half of
that: it reads a package, verifies the three region hashes, walks the `ofsarc` payload, and
writes **one** file into the mounted filesystem through the same commit path a test uses —
one generation per package, and the file is on the medium before the generation is named.

It does not do the first half. There is no content-addressed store yet (no dedup, no app view
under `/apps/<id>/root`), the sandbox definition and launcher entry of step 7 are not written,
and the signature block of §7 is not verified because `flags.signed` is zero and there is no
trust set to verify against. What that means for a caller is simple and stated rather than
implied: an install of a package with more than one payload file is **refused by name**, not
half-done, because a package that installed its first file and stopped would leave a
filesystem nobody can reason about.

The SBOM is checked for the file that is written — the bytes stored must hash to the bytes the
SBOM claims — because that is the one check that is cheap here and expensive to add later. The
remaining files are the store's business, and the store is the next slice.

### 8.4 The app view, and the symlink that is not there yet

`docs/05-PACKAGES.md` §2 draws the app view as `/apps/<id>/root -> /system/store/<hash>`, a
read-only symlink. This filesystem has no symlink, so what install writes is a **directory**
`/apps/<id>` holding two files:

- `caps` — the capability list, which for a package with an empty `caps` block is the default
  set of `specs/sandbox.md` §3: read and write under its own `/state`, read under its own
  `/apps`, `cap.ipc.session`, and `cap.display.window`;
- `root` — the name of the store directory the application's objects live in.

The boot reads `caps` back through the read path, because a capability list nobody can find is
a list that will not be enforced. When symlinks exist, `root` becomes the link it was always
meant to be and `caps` does not move.


## 9. Delta packages

`flags.delta = 1` marks a package whose manifest contains an `[delta]` table:

```toml
[delta]
from = ["1.2.3", "1.2.4"]
method = "bsdiff-ofs"     # block-level diff over SBOM entries
```

Applying a delta MUST produce byte-identical content to the full package; the
installer verifies the resulting file hashes against the target SBOM.

## 10. Compliance tests

| ID | Test |
|---|---|
| `[pkg/2.1]` | truncated or length-mismatched container rejected |
| `[pkg/3.2]` | non-canonical CBOR rejected |
| `[pkg/4.3]` | manifest/entry mismatch rejected |
| `[pkg/5.3]` | path traversal (`../`) rejected |
| `[pkg/5.5]` | setuid bit stripped on extraction |
| `[pkg/6.1]` | SBOM mismatch aborts and leaves no partial generation |
| `[pkg/7.3]` | payload hash mismatch rejected before extraction |
| `[pkg/9.1]` | delta result byte-identical to full package |
