"""The ``files_home_files`` startup key: files written under the run home's files root."""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

import pytest

from tests.contracts import corpus_v3, recorder_v3_startup
from tests.contracts.http_corpus import CorpusError
from tests.contracts.recorder_v3_files_home import (
    FILES_HOME_FILES_KEY,
    FilesHomeStartupError,
    write_files_home_files,
)

pytestmark = pytest.mark.unit

FAMILY = "synthetic_files"


def _home_files(home: Path) -> dict[str, str]:
    root = home / "files"
    return {
        path.relative_to(root).as_posix(): path.read_text(encoding="utf-8")
        for path in sorted(root.rglob("*"))
        if path.is_file()
    }


def _manifest_dir(tmp_path: Path, entry: dict[str, Any]) -> Path:
    corpus = tmp_path / "corpus"
    corpus.mkdir()
    manifest = {
        "schema_version": 3,
        "cases": [],
        "families": {FAMILY: {"parity": "proxy", "origin": "python"}},
        "startup": {FAMILY: entry},
    }
    (corpus / "manifest.json").write_text(json.dumps(manifest), encoding="utf-8")
    return corpus


def test_each_file_is_written_under_the_files_root_with_its_text(tmp_path: Path) -> None:
    home = tmp_path / "home"
    block = {"a/b/note.txt": "first", "top.txt": "second"}
    written = write_files_home_files(block, home=home)
    assert _home_files(home) == block
    assert [path.relative_to(home / "files").as_posix() for path in written] == [
        "a/b/note.txt",
        "top.txt",
    ]


@pytest.mark.parametrize(
    "block",
    [
        {"/abs.txt": "x"},
        {"../out.txt": "x"},
        {"a/../b.txt": "x"},
        {"a//b.txt": "x"},
        {"a\\b.txt": "x"},
        {"": "x"},
        {"ok.txt": 3},
        {},
        ["ok.txt"],
    ],
    ids=[
        "absolute",
        "climbs",
        "inner-climb",
        "empty-segment",
        "backslash",
        "blank",
        "not-text",
        "empty",
        "not-an-object",
    ],
)
def test_a_malformed_block_is_refused_before_any_file_is_written(
    block: Any, tmp_path: Path
) -> None:
    home = tmp_path / "home"
    good = {"keep.txt": "never written"}
    mixed = {**good, **block} if isinstance(block, dict) and block else block
    with pytest.raises(FilesHomeStartupError, match="files_home_files|files home path"):
        write_files_home_files(mixed, home=home)
    assert not (home / "files").exists(), "a refused block wrote a file"


def test_the_startup_applier_and_the_loader_name_the_key() -> None:
    assert FILES_HOME_FILES_KEY in recorder_v3_startup.PILOT_STARTUP_KEYS
    assert FILES_HOME_FILES_KEY in corpus_v3.STARTUP_KEYS


def test_the_loader_admits_a_files_block(tmp_path: Path) -> None:
    corpus = _manifest_dir(tmp_path, {FILES_HOME_FILES_KEY: {"a/note.txt": "text"}})
    manifest = corpus_v3.load_manifest(corpus)
    assert manifest["startup"][FAMILY][FILES_HOME_FILES_KEY] == {"a/note.txt": "text"}


@pytest.mark.parametrize(
    "value",
    [{"../out.txt": "x"}, {"note.txt": 1}, {}, ["note.txt"]],
    ids=["climbs", "not-text", "empty", "not-an-object"],
)
def test_the_loader_refuses_a_malformed_files_block(value: Any, tmp_path: Path) -> None:
    corpus = _manifest_dir(tmp_path, {FILES_HOME_FILES_KEY: value})
    with pytest.raises(CorpusError, match="files_home_files maps relative paths"):
        corpus_v3.load_manifest(corpus)
