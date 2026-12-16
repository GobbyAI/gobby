"""Regenerate synthetic Skills archives using CPython 3.14 zipfile."""

import io
import struct
import zipfile
from pathlib import Path
from unittest.mock import patch

FIXTURES = Path(__file__).resolve().parent
DOCUMENT = b"---\nname: sample\ndescription: A synthetic ZIP skill.\n---\nRead the sample.\n"
COMPANION = b"Synthetic companion.\n"
LOCAL = b"PK\x03\x04"
CENTRAL = b"PK\x01\x02"


def make_zip(method: int, *entries: tuple[str, bytes]) -> bytearray:
    sink = io.BytesIO()
    with zipfile.ZipFile(sink, "w") as archive:
        for name, data in entries:
            info = zipfile.ZipInfo(name)
            info.create_system = 3
            info.external_attr = 0o100644 << 16
            info.compress_type = method
            archive.writestr(info, data)
    return bytearray(sink.getvalue())


def headers(data: bytearray) -> list[tuple[int, int]]:
    """Locate generated central records and their local headers."""
    offset = data.index(CENTRAL)
    records: list[tuple[int, int]] = []
    while data[offset : offset + 4] == CENTRAL:
        local = struct.unpack_from("<I", data, offset + 42)[0]
        assert data[local : local + 4] == LOCAL
        records.append((local, offset))
        lengths = struct.unpack_from("<HHH", data, offset + 28)
        offset += 46 + sum(lengths)
    return records


def main() -> None:
    entries = (("SKILL.md", DOCUMENT), ("references/note.txt", COMPANION))
    cases = {
        "stored": zipfile.ZIP_STORED,
        "deflate": zipfile.ZIP_DEFLATED,
        "bzip2": zipfile.ZIP_BZIP2,
        "lzma": zipfile.ZIP_LZMA,
        "zstd": zipfile.ZIP_ZSTANDARD,
    }
    for name, method in cases.items():
        data = make_zip(method, *entries)
        (FIXTURES / f"{name}.zip").write_bytes(data)

    legacy = make_zip(zipfile.ZIP_ZSTANDARD, *entries)
    with zipfile.ZipFile(io.BytesIO(legacy)) as archive:
        assert archive.read("SKILL.md") == DOCUMENT
    # CPython writes method 93. Method 20 uses the same frame bytes under a legacy ID.
    for local, central in headers(legacy):
        struct.pack_into("<H", legacy, local + 8, 20)
        struct.pack_into("<H", legacy, central + 10, 20)
    with zipfile.ZipFile(io.BytesIO(legacy)) as archive:
        assert archive.getinfo("SKILL.md").compress_type == 20
    (FIXTURES / "zstd-legacy.zip").write_bytes(legacy)

    other_method = make_zip(zipfile.ZIP_STORED, *entries)
    for local, central in headers(other_method):
        struct.pack_into("<H", other_method, local + 8, 98)
        struct.pack_into("<H", other_method, central + 10, 98)
    (FIXTURES / "unsupported.zip").write_bytes(other_method)

    with patch.object(zipfile, "ZIP64_LIMIT", 0):
        zip64 = b"fixture prelude\n" + make_zip(zipfile.ZIP_DEFLATED, *entries)
    with zipfile.ZipFile(io.BytesIO(zip64)) as archive:
        assert archive.read("SKILL.md") == DOCUMENT
    (FIXTURES / "zip64.zip").write_bytes(zip64)

    size_lie = make_zip(zipfile.ZIP_DEFLATED, ("SKILL.md", DOCUMENT + b"a" * 1048576))
    ((local, central),) = headers(size_lie)
    struct.pack_into("<I", size_lie, local + 22, len(DOCUMENT))
    struct.pack_into("<I", size_lie, central + 24, len(DOCUMENT))
    (FIXTURES / "size-lie.zip").write_bytes(size_lie)

    bad_crc = make_zip(zipfile.ZIP_STORED, *entries)
    local, central = headers(bad_crc)[0]
    struct.pack_into("<I", bad_crc, local + 14, 0)
    struct.pack_into("<I", bad_crc, central + 16, 0)
    (FIXTURES / "bad-crc.zip").write_bytes(bad_crc)

    truncated = make_zip(zipfile.ZIP_BZIP2, ("SKILL.md", DOCUMENT))
    ((local, central),) = headers(truncated)
    length = struct.unpack_from("<I", truncated, central + 20)[0] - 6
    struct.pack_into("<I", truncated, local + 18, length)
    struct.pack_into("<I", truncated, central + 20, length)
    (FIXTURES / "truncated.zip").write_bytes(truncated)

    confined = make_zip(zipfile.ZIP_STORED, *entries, ("../outside.txt", b"inert marker"))
    (FIXTURES / "outside.zip").write_bytes(confined)

    ignored = make_zip(
        zipfile.ZIP_DEFLATED,
        ("sample/SKILL.md", DOCUMENT),
        ("sample/references/note.txt", COMPANION),
        ("other/large.txt", b"a" * 1048577),
    )
    local, central = headers(ignored)[2]
    struct.pack_into("<I", ignored, local + 14, 0)
    struct.pack_into("<I", ignored, central + 16, 0)
    (FIXTURES / "ignored.zip").write_bytes(ignored)


if __name__ == "__main__":
    main()
