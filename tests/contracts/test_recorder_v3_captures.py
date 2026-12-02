"""The capture roots under the run home, the backup capture's project check, and the runtime
root's path-and-presence captures."""

from __future__ import annotations

import json
from collections.abc import Mapping
from pathlib import Path
from typing import Any

import pytest

from tests.contracts.recorder_v3_captures import (
    check_home_captures,
    home_captures,
    home_files_root,
)
from tests.contracts.recorder_v3_delta import files_captures, files_delta, snapshot_files
from tests.contracts.recorder_v3_support import RecorderError

PROJECT = "c33ac7e8-3a2a-56cd-90c7-8b0ee97e9448"
BACKUP = {"root": "backups", "glob": "*/tasks.jsonl"}
RUNTIME = {"root": "runtime", "glob": "**/grant.json"}
GRANT_PATH = "managed-executions/0b6e4f3a-7c21-4d89-a5e0-3f9d1c2b8a74/grant.json"
CANONICAL_GRANT_PATH = "managed-executions/@uuid:1@/grant.json"
VECTORS = Path(__file__).with_name("home_capture_vectors.json")


def _home(tmp_path: Path) -> Path:
    home = tmp_path / "home"
    (home / "files").mkdir(parents=True)
    (home / "backups").mkdir()
    return home


def test_the_files_root_is_the_default_capture_root(tmp_path: Path) -> None:
    home = _home(tmp_path)
    assert home_files_root(home, {"glob": "*"}) == (home / "files").resolve()


def test_a_backup_write_is_captured_as_its_path_and_presence(tmp_path: Path) -> None:
    home = _home(tmp_path)
    root = home_files_root(home, BACKUP)
    assert root == (home / "backups").resolve()
    before = snapshot_files(root, BACKUP["glob"])
    (root / PROJECT).mkdir()
    (root / PROJECT / "tasks.jsonl").write_text('{"id": "synthetic"}\n')
    items = files_captures(files_delta(before, snapshot_files(root, BACKUP["glob"])))
    assert items == [{"change": "created", "path": f"{PROJECT}/tasks.jsonl"}]
    assert check_home_captures(items, BACKUP, project_id=PROJECT) == 1


def test_a_backup_path_without_the_case_project_is_refused() -> None:
    items = [{"change": "created", "path": "5d1e0c6a-2b47-4f0e-9a3c-7e1f2d4b6a80/tasks.jsonl"}]
    with pytest.raises(RecorderError, match="case project id"):
        check_home_captures(items, BACKUP, project_id=PROJECT)
    with pytest.raises(RecorderError, match="case project id"):
        check_home_captures(items, BACKUP, project_id=None)


def test_a_files_capture_needs_no_project() -> None:
    items = [{"change": "created", "path": "a.txt"}]
    assert check_home_captures(items, {"glob": "*"}, project_id=None) == 0


def test_an_unknown_root_is_refused(tmp_path: Path) -> None:
    with pytest.raises(RecorderError, match="unknown root"):
        home_files_root(_home(tmp_path), {"root": "..", "glob": "*"})


def test_the_runtime_root_is_the_run_homes_runtime_directory(tmp_path: Path) -> None:
    home = _home(tmp_path)
    refusal: str | None = None
    root: Path | None = None
    try:
        root = home_files_root(home, RUNTIME)
    except RecorderError as error:
        refusal = str(error)
    assert refusal is None, f"the runtime capture root is refused: {refusal}"
    assert root == (home / "runtime").resolve()


def test_a_runtime_capture_keeps_path_and_presence_for_a_written_and_a_rewritten_file(
    tmp_path: Path,
) -> None:
    root = tmp_path / "runtime"
    grant = root / GRANT_PATH
    before = snapshot_files(root, RUNTIME["glob"])
    grant.parent.mkdir(parents=True)
    grant.write_text('{"signature": "synthetic-first"}')
    written = snapshot_files(root, RUNTIME["glob"])
    issued = home_captures(files_delta(before, written), RUNTIME)
    grant.write_text('{"signature": "synthetic-second"}')
    rotated = home_captures(files_delta(written, snapshot_files(root, RUNTIME["glob"])), RUNTIME)
    expected = [{"path": CANONICAL_GRANT_PATH, "present": True}]
    assert issued == expected, f"a written runtime file is captured as {issued}"
    assert rotated == expected, f"a rewritten runtime file is captured as {rotated}"
    backup = home_captures(files_delta({}, {f"{PROJECT}/tasks.jsonl": "0"}), BACKUP)
    assert backup == [{"change": "created", "path": f"{PROJECT}/tasks.jsonl"}]


def _vectors(expect: str) -> list[dict[str, Any]]:
    vectors: list[dict[str, Any]] = json.loads(VECTORS.read_text())["vectors"]
    return [vector for vector in vectors if vector["expect"] == expect]


def _write_tree(home: Path, before: Mapping[str, str], tree: Mapping[str, str]) -> None:
    """Make the run home hold exactly ``tree``, from a home that holds ``before``."""
    for path in set(before) - set(tree):
        (home / path).unlink()
    for path, content in tree.items():
        (home / path).parent.mkdir(parents=True, exist_ok=True)
        (home / path).write_text(content)


@pytest.mark.parametrize("vector", _vectors("captures"), ids=lambda vector: vector["id"])
def test_the_shared_capture_vectors_replay_through_the_python_captures(
    tmp_path: Path, vector: dict[str, Any]
) -> None:
    home = tmp_path / "home"
    home.mkdir()
    _write_tree(home, {}, vector["before"])
    root = home_files_root(home, vector["match"])
    before = snapshot_files(root, vector["match"]["glob"])
    _write_tree(home, vector["before"], vector["after"])
    after = snapshot_files(root, vector["match"]["glob"])
    captures = home_captures(files_delta(before, after), vector["match"])
    assert captures == vector["captures"], f"{vector['id']} captures {captures}"


@pytest.mark.parametrize("vector", _vectors("refused"), ids=lambda vector: vector["id"])
def test_the_shared_capture_vectors_refuse_an_unknown_root(
    tmp_path: Path, vector: dict[str, Any]
) -> None:
    with pytest.raises(RecorderError, match="unknown root"):
        home_files_root(tmp_path, vector["match"])


def test_a_root_that_resolves_outside_the_run_home_is_refused(tmp_path: Path) -> None:
    home = tmp_path / "home"
    home.mkdir()
    outside = tmp_path / "outside"
    outside.mkdir()
    (home / "backups").symlink_to(outside, target_is_directory=True)
    with pytest.raises(RecorderError, match="outside the run home"):
        home_files_root(home, BACKUP)


def test_a_root_that_is_a_link_inside_the_run_home_is_refused(tmp_path: Path) -> None:
    home = tmp_path / "home"
    (home / "elsewhere").mkdir(parents=True)
    (home / "files").symlink_to(home / "elsewhere", target_is_directory=True)
    with pytest.raises(RecorderError, match="not a directory of its own"):
        home_files_root(home, {"glob": "*"})


def test_a_root_that_is_not_a_directory_is_refused(tmp_path: Path) -> None:
    home = tmp_path / "home"
    home.mkdir()
    (home / "files").write_text("not a directory")
    with pytest.raises(RecorderError, match="not a directory of its own"):
        home_files_root(home, {"glob": "*"})


def test_a_missing_root_is_an_empty_snapshot(tmp_path: Path) -> None:
    home = tmp_path / "home"
    home.mkdir()
    root = home_files_root(home, {"glob": "*"})
    assert root == (home / "files").resolve()
    assert snapshot_files(root, "*") == {}
