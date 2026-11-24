"""The per-case git seed: its dirty files and its linked worktrees, on a synthetic history."""

from __future__ import annotations

import subprocess
from pathlib import Path

import pytest

from tests.contracts.recorder_v3_git import GitHistoryError, apply_git_seed, build_history

HISTORY = {
    "commits": [
        {"branch": "trunk", "message": "synthetic-base", "files": {"README.md": "Synthetic.\n"}},
        {
            "branch": "synthetic-side",
            "message": "synthetic-side",
            "files": {"side.txt": "Synthetic side.\n"},
        },
    ],
}


def _histories(tmp_path: Path) -> dict[str, dict[str, object]]:
    """The synthetic history with the SHAs a first build gives, so the seed's check passes."""
    shas = build_history(tmp_path / "probe", HISTORY, run_root=tmp_path)
    return {"synthetic": {**HISTORY, "expected_shas": shas}}


def _git(cwd: Path, *args: str) -> str:
    result = subprocess.run(
        ["git", *args], cwd=cwd, capture_output=True, text=True, check=True, timeout=60
    )
    return result.stdout.strip()


def test_dirty_files_are_written_into_the_case_checkout(tmp_path: Path) -> None:
    checkout = tmp_path / "checkout"
    step = {"git": "synthetic", "dirty": {"notes/dirty.txt": "Synthetic dirty.\n"}}
    apply_git_seed(step, checkout=checkout, run_root=tmp_path, histories=_histories(tmp_path))
    assert (checkout / "notes" / "dirty.txt").read_text() == "Synthetic dirty.\n"
    assert _git(checkout, "status", "--porcelain") == "?? notes/"


def test_a_worktree_entry_is_checked_out_under_the_run_root(tmp_path: Path) -> None:
    checkout = tmp_path / "checkout"
    step = {
        "git": "synthetic",
        "worktrees": [{"dir": "worktrees/case", "branch": "synthetic-side"}],
    }
    apply_git_seed(step, checkout=checkout, run_root=tmp_path, histories=_histories(tmp_path))
    linked = tmp_path / "worktrees" / "case"
    assert (linked / "side.txt").read_text() == "Synthetic side.\n"
    assert _git(linked, "rev-parse", "--abbrev-ref", "HEAD") == "synthetic-side"
    assert _git(checkout, "rev-parse", "--abbrev-ref", "HEAD") == "trunk"


def test_a_worktree_entry_outside_the_run_root_is_refused(tmp_path: Path) -> None:
    run_root = tmp_path / "run"
    run_root.mkdir()
    histories = _histories(run_root)
    step = {"git": "synthetic", "worktrees": [{"dir": "../outside", "branch": "synthetic-side"}]}
    with pytest.raises(GitHistoryError, match="outside the run root"):
        apply_git_seed(step, checkout=run_root / "checkout", run_root=run_root, histories=histories)
    assert not (tmp_path / "outside").exists()
