# Virtual Windows Registry

**Version:** 0.1 · **Status:** draft · **Applies to:** `ofs-win32`,
`ofs-store`

## 1. Scope

Defines how the Windows registry is represented, merged, isolated and audited
inside OFS. The registry is a single system database with per-application user
layers — not a file inside an application directory.

## 2. Storage model

```
/system/registry/            system database (ofsreg format)
   machine/                  HKLM
   users/<uid>/              HKCU
   classes/                  HKCR (merged view, computed)
/state/<id>/registry/        application-specific overlay (HKCU for that app)
/state/<id>/registry.virtual.db   writes not declared in the manifest
```

- `ofsreg` is a B-tree keyed by the full key path with case-insensitive
  comparison that preserves the original case.
- Values are typed exactly like Windows: `REG_SZ`, `REG_EXPAND_SZ`,
  `REG_BINARY`, `REG_DWORD`, `REG_QWORD`, `REG_MULTI_SZ`.
- Every key and value carries a `flags` byte: `virtual` (redirected), `shadow`
  (present but read-only), `provenance` (package id that created it).

## 3. Hive mapping

| Hive | Backing store | Write capability |
|---|---|---|
| `HKLM` | `/system/registry/machine` | `cap.system.registry` |
| `HKCU` | `/system/registry/users/<uid>` merged with `/state/<id>/registry` | own application |
| `HKCR` | computed merge of `HKLM\Software\Classes` and `HKCU\Software\Classes` | through the source hives |
| `HKU` | `/system/registry/users/*` | `cap.system.registry` |

The per-application layer wins over the system layer on reads; on writes,
application-layer changes never touch `/system`.

## 4. Lookup algorithm

```
resolve(app, hive, path):
    candidates = []
    if hive == HKCU and app_layer_has(path): candidates += app_layer
    if system_has(path): candidates += system
    if hive == HKCR: candidates = classes_merge(system, app)
    first candidate that exists wins, in the order listed
```

Rules:

1. Absence in the app layer MUST NOT hide a system value (unlike overlay
   filesystems); a tombstone entry is required to hide a system value.
2. Tombstones are explicit and are removed on uninstall.
3. `RegCreateKeyEx` on a system hive without capability returns
   `ERROR_ACCESS_DENIED`, never a silent redirect.
4. All writes are journaled before commit so a crash cannot half-apply a key.

## 5. Virtualisation

When an application writes a key that its manifest did not declare:

1. The write is redirected into `registry.virtual.db`.
2. The key is marked `virtual` and logged with the application id.
3. The store UI shows, per application, "N registry entries virtualised" and
   allows promoting a path to a real grant.
4. Uninstall removes the virtual database entirely.

This is how OFS avoids a per-application Windows universe while still letting
installers behave normally.

## 6. Seeding and packaging

- A package MAY ship `registry_seed` entries; they are applied to the
  application layer at install and removed at uninstall.
- Seeds MUST NOT target `HKLM` unless the package declares
  `cap.system.registry`.
- `HKLM` changes made by an installer are recorded in the generation diff so
  rollback removes them.

## 7. Import and export

- `reg import file.reg` and `reg export` are supported; `.reg` version 5 parsing
  follows the Windows format, with `hex(2)` and `hex(b)` handled.
- Exported files never contain capability-gated system keys unless run with
  system capability.

## 8. Requirements

1. Case-insensitive comparison MUST use Windows ordering rules, not ASCII
   lowercase folding, for Turkish-I correctness.
2. Key paths are limited to 32 KiB; longer paths return `ERROR_INVALID_PARAMETER`.
3. Value data is limited to 1 MiB for `REG_BINARY` by default (configurable per
   application capability).
4. Concurrent writers MUST be serialised per key subtree with a documented
   locking order to avoid deadlock with file locks.

## 9. Compliance tests

| ID | Test |
|---|---|
| `[registry/4.3]` | unauthorised `HKLM` write returns `ERROR_ACCESS_DENIED` |
| `[registry/5.2]` | virtualised write invisible to other applications |
| `[registry/5.4]` | uninstall removes virtual entries only |
| `[registry/6.3]` | rollback removes installer `HKLM` changes |
| `[registry/8.1]` | Turkish locale key comparison matches Windows behaviour |
| `[registry/8.4]` | concurrent writers never deadlock (stress test) |
