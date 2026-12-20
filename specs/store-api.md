# Store Service API

**Version:** 0.1 · **Status:** draft · **Applies to:** `ofs-store` daemon and
GUI, `ofs-portal`, third-party store clients

## 1. Scope

Defines the interface between user-facing store clients and the `ofs-store`
daemon, and the metadata model for the three catalogues (native, Windows,
Android).

Transport: D-Bus on the **session** bus for user operations and on the
**system** bus for privileged operations (installing drivers, kernel updates).
All methods are asynchronous with progress signals.

## 2. Bus names

| Name | Bus | Purpose |
|---|---|---|
| `org.ofs.Store` | session | search, install, remove for the user |
| `org.ofs.Store.System` | system | drivers, kernel, system-wide packages |
| `org.ofs.Store.Repo` | system | catalogue refresh and signature verification |

## 3. Object model

```xml
<node>
  <interface name="org.ofs.Store">
    <method name="Search">
      <arg type="s" name="query" direction="in"/>
      <arg type="a{sv}" name="filters" direction="in"/>
      <arg type="aa{sv}" name="results" direction="out"/>
    </method>
    <method name="GetApp">
      <arg type="s" name="id" direction="in"/>
      <arg type="a{sv}" name="metadata" direction="out"/>
    </method>
    <method name="Install">
      <arg type="s" name="id" direction="in"/>
      <arg type="s" name="version" direction="in"/>
      <arg type="a{sv}" name="options" direction="in"/>
      <arg type="o" name="job" direction="out"/>
    </method>
    <method name="Remove">
      <arg type="s" name="id" direction="in"/>
      <arg type="o" name="job" direction="out"/>
    </method>
    <method name="ListInstalled">
      <arg type="aa{sv}" name="apps" direction="out"/>
    </method>
    <method name="Rollback">
      <arg type="u" name="generation" direction="in"/>
      <arg type="o" name="job" direction="out"/>
    </method>
    <signal name="CatalogChanged">
      <arg type="s" name="catalog"/>
    </signal>
  </interface>

  <interface name="org.ofs.Store.Job">
    <method name="Cancel"/>
    <signal name="Progress">
      <arg type="u" name="percent"/>
      <arg type="t" name="bytes_done"/>
      <arg type="t" name="bytes_total"/>
      <arg type="s" name="phase"/>
    </signal>
    <signal name="Finished">
      <arg type="b" name="success"/>
      <arg type="s" name="detail"/>
    </signal>
  </interface>
</node>
```

`filters` keys: `catalog` (`ofs`/`win32`/`android`/`any`), `category`,
`runs_here` (bool), `badge` (`native`/`java-only`/`needs-gplay`/`broken`),
`sort` (`relevance`/`name`/`size`/`rating`).

## 4. Application metadata (per result)

| Key | Type | Meaning |
|---|---|---|
| `id` | string | package id |
| `name` | string | display name |
| `version` | string | SemVer |
| `catalog` | string | origin catalogue |
| `runtime` | string | `native`, `win32-x86_64`, `android`, `linux-elf` |
| `summary` | string | one line, localised (`summary.<lang>`) |
| `installed_size` | uint64 | bytes |
| `download_size` | uint64 | bytes |
| `caps` | array | capability summary for the permission preview |
| `badge` | string | compatibility badge for Android payloads |
| `compat_level` | string | `W1`..`W8` for Windows payloads |
| `runs_here` | bool | result of hardware/availability evaluation |
| `screenshots` | array | URLs or content-addressed ids |
| `signer` | string | signer key id |

## 5. Catalogue repository

A repository is a directory of signed metadata:

```
<base>/meta/root.json        trust root, rotated rarely
<base>/meta/targets.json     package list with hashes, expires in 7 days
<base>/meta/snapshot.json    pins the targets version, expires in 30 days
<base>/meta/timestamp.json   pins snapshot, expires in 1 day
<base>/pkg/<id>/<version>.ofs
<base>/assets/<blake3>       icons, screenshots
```

Verification order follows the compact TUF model: timestamp → snapshot →
targets → package. Expired metadata is refused with `E_STALE` and the client
prompts the user (never silently ignores).

## 6. Guarantees

1. `Install` MUST be atomic from the caller's perspective: either a new
   generation exists or nothing changed.
2. `Progress` MUST be emitted at least every 250 ms during active work.
3. `Cancel` MUST leave the system consistent within 2 seconds.
4. Metadata operations MUST NOT require the caller to be privileged; only
   system-bus operations on drivers/kernel do.
5. Every successful mutation MUST record the generation id in the reply payload
   so the UI can offer immediate rollback.

## 7. Offline and degraded operation

- If `org.ofs.Store.Repo` is unreachable, installed content is still listable
  and removable.
- Cached catalogue entries older than the metadata expiry are shown greyed out
  with an explicit "stale" marker.
- Install from a local `.ofs` file is supported without any repository.

## 8. Compliance tests

| ID | Test |
|---|---|
| `[store/3.1]` | search returns results from all three catalogues for a shared term |
| `[store/5.2]` | expired metadata refused with `E_STALE` |
| `[store/6.1]` | killed install leaves no partial generation |
| `[store/6.2]` | progress cadence verified by an automated client |
| `[store/7.3]` | local file install works with the network unplugged |
