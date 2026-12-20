# Payload patches

Every modification to third-party **payload** source (Plasma, Qt, KDE
Frameworks, AOSP/ART, Xorg-derived code) is recorded here.

A patch record contains:

| Field | Content |
|---|---|
| `id` | `NNNN-short-name` |
| `payload` | upstream project and version |
| `reason` | why the patch exists |
| `scope` | files touched |
| `upstream` | link to an upstream report or merge request, if filed |
| `removal` | condition under which the patch is dropped |

Patches are applied by `tools/ofs-build` from `patches/<id>.patch`, never by
hand. No patch may change ABI visible to applications; if it must, the change
belongs in our shim instead.

## Why this file exists

Decision D2 allows unmodified payload code to be compiled against OFS. When a
patch is unavoidable, it must be visible and reversible, so that a future OFS
version can drop it once our ABI is fixed.

Current patches: none.
