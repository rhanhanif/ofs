#!/usr/bin/env python3
"""mkpkg.py - writes one `.ofs` package, as `specs/pkg-ofs.md` describes it.

The host-side writer, the same shape `mkdisk.py` has for the filesystem: until the kernel
can read a package there is one implementation of the format, and a boot that disagrees
with it is the only test that matters.
"""
import argparse
import struct

BLOCK = 65536
MAGIC = b"OFSPKG\0\0"
MAJOR = 1
MINOR = 0
FLAG_SIGNED = 1
FLAG_DELTA = 2

# One BLAKE3 implementation in this repository, and it lives in `mkdisk.py`: a package's
# three hashes and a filesystem's node checksums are the same function, so a second copy
# here would be a second thing to keep right. The kernel has its own, which is the point.
def _blake3():
    import importlib.util
    import pathlib

    path = pathlib.Path(__file__).with_name("mkdisk.py")
    spec = importlib.util.spec_from_file_location("mkdisk", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module.blake3


def varint(value: int) -> bytes:
    """The `ofsarc` varint: seven bits a byte, low byte first, high bit means more."""
    out = bytearray()
    while True:
        byte = value & 0x7F
        value >>= 7
        if value:
            out.append(byte | 0x80)
        else:
            out.append(byte)
            return bytes(out)


def cbor_uint(value: int) -> bytes:
    """Canonical CBOR for an unsigned integer: the shortest form, per RFC 8949 4.2."""
    if value < 24:
        return bytes([value])
    if value < 1 << 8:
        return b"\x18" + bytes([value])
    if value < 1 << 16:
        return b"\x19" + struct.pack(">H", value)
    if value < 1 << 32:
        return b"\x1a" + struct.pack(">I", value)
    return b"\x1b" + struct.pack(">Q", value)


def cbor_text(text: str) -> bytes:
    data = text.encode()
    if len(data) < 24:
        return bytes([0x60 + len(data)]) + data
    if len(data) < 256:
        return b"\x78" + bytes([len(data)]) + data
    return b"\x79" + struct.pack(">H", len(data)) + data


def cbor_bytes(data: bytes) -> bytes:
    if len(data) < 24:
        return bytes([0x40 + len(data)]) + data
    if len(data) < 256:
        return b"\x58" + bytes([len(data)]) + data
    return b"\x59" + struct.pack(">H", len(data)) + data


def header(total: int, payload_at: int, payload_len: int, manifest_at: int,
           manifest_len: int, cbor_len: int, flags: int = 0) -> bytes:
    """The fixed 0x40 header (`specs/pkg-ofs.md` §2), little-endian throughout."""
    out = bytearray(0x40)
    out[0x00:0x08] = MAGIC
    out[0x08:0x0A] = struct.pack("<H", MAJOR)
    out[0x0A:0x0C] = struct.pack("<H", MINOR)
    out[0x0C:0x10] = struct.pack("<I", 0x40)
    out[0x10:0x14] = struct.pack("<I", flags)
    out[0x14:0x1C] = struct.pack("<Q", total)
    out[0x1C:0x24] = struct.pack("<Q", payload_at)
    out[0x24:0x2C] = struct.pack("<Q", payload_len)
    out[0x2C:0x34] = struct.pack("<Q", manifest_at)
    out[0x34:0x38] = struct.pack("<I", manifest_len)
    out[0x38:0x3C] = struct.pack("<I", cbor_len)
    out[0x3C:0x40] = struct.pack("<I", 0)
    return bytes(out)


def ofsarc(files: list[tuple[str, bytes]]) -> bytes:
    """The payload archive (`specs/pkg-ofs.md` §5): a header and one record per file.

    The codec field is 0 (`fast`) and `data_len` equals `size`: this writer stores files
    uncompressed, which is a legal `ofsarc` because the codec is per record -- and it says
    so in the record instead of pretending compression happened.
    """
    out = bytearray(b"OFSARC\0\0")
    out += struct.pack("<I", BLOCK)
    out += struct.pack("<I", len(files))
    for path, data in files:
        out += bytes([0])                 # type: file
        out += varint(len(path))
        out += path.encode()
        out += varint(0o644)              # mode
        out += varint(0)                  # mtime: reproducible builds write zero
        out += varint(len(data))          # size
        out += varint(len(data))          # data_len: stored, not compressed
        out += data
    return bytes(out)


def profile(ident: str, version: str, digest: bytes, generation: int = 0,
            parent: int = 0) -> bytes:
    """The profile a generation carries (`specs/generations.md` §3.1), as the kernel writes it.

    Written here so the two implementations of the manifest can be compared: the kernel builds
    this map for `install`, and a boot that prints a different size for the same package set is
    a boot whose CBOR and this one disagree.
    """
    packages = bytearray()
    packages.append(0x81)                 # array of one
    packages.append(0xA3)                 # map of three
    packages += cbor_text("digest") + cbor_bytes(digest[:32])
    packages += cbor_text("id") + cbor_text(ident)
    packages += cbor_text("version") + cbor_text(version)

    pairs = {
        "generation": cbor_uint(generation),
        "parent": cbor_uint(parent),
        "reason": cbor_text("install"),
        "packages": bytes(packages),
        "ofs_api": cbor_text("1.0"),
    }
    out = bytearray([0xA0 + len(pairs)])
    for key in sorted((cbor_text(name) for name in pairs), key=lambda encoded: encoded):
        out += key
        name = _text_value(key)
        out += pairs[name]
    return bytes(out)


def _text_value(encoded: bytes) -> str:
    """The text a canonical CBOR text head holds, for the profile's own keys."""
    length = encoded[0] & 0x1F
    start = 1 if length < 24 else 2
    return encoded[start:start + length].decode()


def sbom(files: list[tuple[str, bytes]]) -> bytes:
    """The SBOM (`specs/pkg-ofs.md` §6): a CBOR array of records sorted by path bytes.

    Each record is a four-key map — path, size, blake3, mode — with the keys in the order
    the format lists them and encoded in canonical (shortest) form. Sorting by path bytes
    is what makes two builders of the same payload produce the same SBOM.
    """
    digest = _blake3()
    ordered = sorted(files, key=lambda item: item[0].encode())
    out = bytearray()
    out += bytes([0x80 + len(ordered)]) if len(ordered) < 24 else (
        b"\x98" + bytes([len(ordered)]))
    for path, data in ordered:
        out += bytes([0xA4])                    # map, four pairs
        out += cbor_text("path") + cbor_text(path)
        out += cbor_text("size") + cbor_uint(len(data))
        out += cbor_text("blake3") + cbor_bytes(digest(data)[:32])
        out += cbor_text("mode") + cbor_uint(0o644)
    return bytes(out)


def manifest(ident: str, version: str, name: str, entry: str, files) -> str:
    """The TOML manifest (`specs/pkg-ofs.md` §4): intent for a human, and the entry point.

    The CBOR header is authoritative for machine decisions; this is the part a reader can
    read. `entry` must be one of the payload's paths, which is checked here so a package
    whose launcher points at nothing is never written.
    """
    if entry not in [path for path, _ in files]:
        raise SystemExit(f"mkpkg: entry {entry!r} is not in the payload")
    return (
        "[app]\n"
        f'id = "{ident}"\n'
        f'name = "{name}"\n'
        f'version = "{version}"\n'
        'kind = "app"\n'
        'runtime = "native"\n'
        f'entry = "{entry}"\n'
        'license = "GPL-3.0-or-later"\n'
        "\n[caps]\n"
        "fs = []\n"
        "net = []\n"
        "input = []\n"
        "display = []\n"
        "devices = []\n"
    )


def metadata(ident: str, version: str, entry: str, payload: bytes, manifest_bytes: bytes,
             sbom_bytes: bytes) -> bytes:
    """The CBOR metadata header (`specs/pkg-ofs.md` §3), canonical, keys sorted by encoding.

    The three hashes cover exactly the bytes this file writes for those regions — that is
    what makes the header a claim about the package rather than about itself.
    """
    digest = _blake3()
    pairs = [
        (cbor_text("api_min"), cbor_text("1.0")),
        (cbor_text("arch"), cbor_text("x86_64")),
        (cbor_text("id"), cbor_text(ident)),
        (cbor_text("installed_size"), cbor_uint(len(payload))),
        (cbor_text("kind"), cbor_text("app")),
        (cbor_text("manifest_hash"), cbor_bytes(digest(manifest_bytes))),
        (cbor_text("payload_hash"), cbor_bytes(digest(payload))),
        (cbor_text("runtime"), cbor_text("native")),
        (cbor_text("sbom_hash"), cbor_bytes(digest(sbom_bytes))),
        (cbor_text("version"), cbor_text(version)),
        (cbor_text("entry"), cbor_text(entry)),
    ]
    pairs.sort(key=lambda pair: pair[0])
    out = bytearray([0xA0 + len(pairs)])
    for key, value in pairs:
        out += key + value
    return bytes(out)


def build(ident: str, version: str, name: str, entry: str,
          files: list[tuple[str, bytes]], flags: int = 0) -> bytes:
    """Lays out the container and returns the whole file (`specs/pkg-ofs.md` §2).

    The order is the format's: header, CBOR metadata, manifest, payload, SBOM. Every offset
    is absolute and `total` is the length of what came out, which matters because a reader
    refuses a file whose declared length differs from the bytes it has.
    """
    payload = ofsarc(files)
    manifest_bytes = manifest(ident, version, name, entry, files).encode()
    sbom_bytes = sbom(files)
    meta = metadata(ident, version, entry, payload, manifest_bytes, sbom_bytes)

    cbor_at = 0x40
    manifest_at = cbor_at + len(meta)
    payload_at = manifest_at + len(manifest_bytes)
    sbom_at = payload_at + len(payload)
    total = sbom_at + len(sbom_bytes)

    out = bytearray()
    out += header(total, payload_at, len(payload), manifest_at, len(manifest_bytes),
                  len(meta), flags)
    out += meta
    out += manifest_bytes
    out += payload
    out += sbom_bytes
    assert len(out) == total, (len(out), total)
    return bytes(out)


def fields(image: bytes) -> dict:
    """Reads the fixed header back, refusing what `specs/pkg-ofs.md` §2 says to refuse."""
    if len(image) < 0x40:
        raise SystemExit("mkpkg: shorter than a header")
    if image[0:8] != MAGIC:
        raise SystemExit("mkpkg: the magic is not OFSPKG")
    major, minor = struct.unpack("<HH", image[8:12])
    header_len, flags = struct.unpack("<II", image[12:20])
    total, payload_at, payload_len = struct.unpack("<QQQ", image[0x14:0x2C])
    manifest_at, manifest_len = struct.unpack("<QI", image[0x2C:0x38])
    cbor_len, cbor_off = struct.unpack("<II", image[0x38:0x40])
    if total != len(image):
        raise SystemExit(f"mkpkg: it claims {total} bytes and has {len(image)}")
    if header_len != 0x40:
        raise SystemExit(f"mkpkg: a header of {header_len} bytes, and this reads 64")
    return {
        "version": f"{major}.{minor}",
        "flags": flags,
        "total": total,
        "cbor_at": 0x40 + cbor_off,
        "cbor_len": cbor_len,
        "manifest_at": manifest_at,
        "manifest_len": manifest_len,
        "payload_at": payload_at,
        "payload_len": payload_len,
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--path", required=True, help="the .ofs file to write")
    parser.add_argument("--id", dest="ident", default="com.example.hello")
    parser.add_argument("--version", default="1.0.0")
    parser.add_argument("--name", default="Hello")
    parser.add_argument("--entry", default="hello.txt")
    parser.add_argument("--file", action="append", default=[],
                        metavar="PATH=BYTES", help="one payload file, data in hex-free text")
    parser.add_argument("--verify", action="store_true", help="read the file back")
    args = parser.parse_args()

    if args.verify:
        with open(args.path, "rb") as handle:
            image = handle.read()
        found = fields(image)
        print(f"mkpkg: {args.path}: {found['total']} bytes, version {found['version']}, "
              f"metadata {found['cbor_len']}, manifest {found['manifest_len']}, "
              f"payload {found['payload_len']}")
        return 0

    files = []
    for spec in args.file:
        name, _, text = spec.partition("=")
        files.append((name, text.encode()))
    if not files:
        files = [(args.entry, b"Hello from a package.\n")]

    image = build(args.ident, args.version, args.name, args.entry, files)
    with open(args.path, "wb") as handle:
        handle.write(image)
    print(f"mkpkg: {args.path}: {len(image)} bytes, {len(files)} file(s), "
          f"entry {args.entry}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
