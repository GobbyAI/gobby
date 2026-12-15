"""A special file cannot stall a checkout ownership check."""

from __future__ import annotations

import os
from pathlib import Path

import pytest

from gobby.workflows.checkout_fingerprint import file_fingerprint, path_fingerprints


def test_hash_files_or_link_bytes_and_skip_special_files(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    file = tmp_path / "file"
    target = b"missing-\xff"
    file.write_bytes(target)
    (tmp_path / "directory").mkdir()
    os.symlink(target, os.fsencode(tmp_path / "link"))
    pipe = tmp_path / "pipe"
    os.mkfifo(pipe)
    read_bytes = Path.read_bytes

    def refuse_blocking_pipe_read(path: Path) -> bytes:
        if path == pipe:
            pytest.fail("a blocking pipe read would stall the hook")
        return read_bytes(path)

    monkeypatch.setattr(Path, "read_bytes", refuse_blocking_pipe_read)
    expected = file_fingerprint(file)
    assert expected is not None
    assert path_fingerprints(tmp_path, ["pipe", "file", "link", "directory", "missing"]) == {
        "file": expected,
        "link": expected,
        "missing": None,
    }
