import base64
from datetime import datetime
from pathlib import Path

import pytest

from tests.contracts.recorder_v3_seeds import MAX_FILE_SEED_BYTES, SeedError, apply_file_seed

pytestmark = pytest.mark.unit

MTIME = "2026-01-02T03:04:05+00:00"
PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"


@pytest.mark.parametrize("content", [{}, {"text": "", "content_base64": ""}])
def test_file_seed_requires_exactly_one_content_key(
    tmp_path: Path, content: dict[str, str]
) -> None:
    with pytest.raises(SeedError, match="text.*content_base64"):
        apply_file_seed("file", {"path": "image.png", "mtime": MTIME, **content}, checkout=tmp_path)
    assert not (tmp_path / "image.png").exists()


@pytest.mark.parametrize("encoded", ["aGk=\n", "aG!k=", "aGk", "é", None])
def test_binary_file_seed_rejects_invalid_base64_with_the_seed_path(
    tmp_path: Path, encoded: str | None
) -> None:
    with pytest.raises(SeedError, match=r"nested/image\.png"):
        apply_file_seed(
            "file",
            {"path": "nested/image.png", "mtime": MTIME, "content_base64": encoded},
            checkout=tmp_path,
        )
    assert not (tmp_path / "nested").exists()


def test_binary_file_seed_writes_exact_bytes_and_mtime(tmp_path: Path) -> None:
    written = apply_file_seed(
        "file",
        {"path": "image.png", "mtime": MTIME, "content_base64": "iVBORw0KGgo="},
        checkout=tmp_path,
    )
    assert written.read_bytes() == PNG_SIGNATURE
    assert written.stat().st_mtime == datetime.fromisoformat(MTIME).timestamp()


def test_binary_file_seed_pins_the_decoded_size_limit() -> None:
    assert MAX_FILE_SEED_BYTES == 65_536


def test_binary_file_seed_accepts_exactly_65536_decoded_bytes(tmp_path: Path) -> None:
    data = bytes(range(256)) * 256
    written = apply_file_seed(
        "file",
        {"path": "limit.bin", "mtime": MTIME, "content_base64": base64.b64encode(data).decode()},
        checkout=tmp_path,
    )
    assert written.read_bytes() == data


def test_binary_file_seed_refuses_65537_decoded_bytes(tmp_path: Path) -> None:
    encoded = base64.b64encode(b"x" * (MAX_FILE_SEED_BYTES + 1)).decode()
    with pytest.raises(SeedError, match="65536"):
        apply_file_seed(
            "file",
            {"path": "over.bin", "mtime": MTIME, "content_base64": encoded},
            checkout=tmp_path,
        )
    assert not (tmp_path / "over.bin").exists()


def test_binary_file_seed_refuses_an_escaping_path(tmp_path: Path) -> None:
    checkout = tmp_path / "checkout"
    checkout.mkdir()
    with pytest.raises(SeedError, match="outside the checkout"):
        apply_file_seed(
            "file",
            {"path": "../image.png", "mtime": MTIME, "content_base64": "iVBORw0KGgo="},
            checkout=checkout,
        )
    assert not (tmp_path / "image.png").exists()


@pytest.mark.parametrize("content", [{"text": "hello"}, {"content_base64": "iVBORw0KGgo="}])
def test_file_seed_refuses_an_escaping_parent_symlink(
    tmp_path: Path, content: dict[str, str]
) -> None:
    checkout = tmp_path / "checkout"
    outside = tmp_path / "outside"
    checkout.mkdir()
    outside.mkdir()
    (checkout / "link").symlink_to(outside, target_is_directory=True)
    with pytest.raises(SeedError, match="outside the checkout"):
        apply_file_seed(
            "file", {"path": "link/nested/image.png", "mtime": MTIME, **content}, checkout=checkout
        )
    assert list(outside.iterdir()) == []


@pytest.mark.parametrize(
    ("content", "expected"),
    [({"text": "hello"}, b"hello"), ({"content_base64": "iVBORw0KGgo="}, PNG_SIGNATURE)],
)
def test_file_seed_accepts_an_internal_parent_symlink(
    tmp_path: Path, content: dict[str, str], expected: bytes
) -> None:
    (tmp_path / "actual").mkdir()
    (tmp_path / "link").symlink_to("actual", target_is_directory=True)
    written = apply_file_seed(
        "file", {"path": "link/nested/image.png", "mtime": MTIME, **content}, checkout=tmp_path
    )
    assert written.samefile(tmp_path / "actual/nested/image.png")
    assert written.read_bytes() == expected
