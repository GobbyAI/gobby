"""Git-state snapshots and deltas, and the git seed steps for staging, removal, an origin and hooks."""

from __future__ import annotations

import hashlib
import os
import stat
import subprocess
from collections.abc import Callable, Mapping
from pathlib import Path
from typing import Any

import pytest

from tests.contracts.recorder_v3_captures import git_state, git_state_delta
from tests.contracts.recorder_v3_git import (
    SYSTEM_PATH,
    GitHistoryError,
    apply_git_seed,
    apply_git_steps,
    build_history,
)

pytestmark = pytest.mark.unit

STATE_KEYS = {"head", "refs", "status", "unmerged", "markers", "worktrees", "files"}
HISTORY: dict[str, Any] = {
    "commits": [
        {"branch": "trunk", "message": "first", "files": {"a.txt": "a\n", "b.txt": "b\n"}},
        {"branch": "trunk", "message": "second", "files": {"a.txt": "a2\n"}},
        {"branch": "side", "message": "side", "files": {"s.txt": "s\n"}},
    ],
}
CONFLICTING: dict[str, Any] = {
    "commits": [
        {"branch": "trunk", "message": "base", "files": {"a.txt": "base\n"}},
        {"branch": "side", "message": "side edit", "files": {"a.txt": "side\n"}},
        {"branch": "trunk", "message": "trunk edit", "files": {"a.txt": "trunk\n"}},
    ],
}
REFUSING_HOOK = "#!/bin/sh\necho synthetic refusal >&2\nexit 1\n"


def _run(cwd: Path, *args: str, home: Path) -> subprocess.CompletedProcess[str]:
    env = {
        "PATH": SYSTEM_PATH,
        "HOME": str(home),
        "LANG": "C",
        "GIT_CONFIG_GLOBAL": "/dev/null",
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_TERMINAL_PROMPT": "0",
        "GIT_AUTHOR_DATE": "2026-01-01T00:01:00Z",
        "GIT_COMMITTER_DATE": "2026-01-01T00:01:00Z",
    }
    return subprocess.run(
        ["git", *args], cwd=cwd, env=env, capture_output=True, text=True, timeout=60, check=False
    )


def _git(cwd: Path, *args: str, home: Path) -> str:
    result = _run(cwd, *args, home=home)
    assert result.returncode == 0, f"git {' '.join(args)} failed: {result.stderr}"
    return result.stdout.strip()


def _porcelain(checkout: Path, home: Path) -> list[str]:
    listed = _run(checkout, "status", "--porcelain=v1", "--untracked-files=all", home=home)
    return [line for line in listed.stdout.splitlines() if line]


def _built(tmp_path: Path, history: Mapping[str, Any]) -> tuple[Path, list[str]]:
    checkout = tmp_path / "checkout"
    return checkout, build_history(checkout, history, run_root=tmp_path)


def _state(checkout: Path, run_root: Path, **kwargs: Any) -> dict[str, Any]:
    state = git_state(checkout, run_root=run_root, **kwargs)
    assert set(state) == STATE_KEYS, f"the git state keys are {sorted(state)}"
    return state


def _refusal(call: Callable[[], object]) -> str | None:
    try:
        call()
    except GitHistoryError as error:
        return str(error)
    return None


def test_a_built_history_snapshots_its_head_refs_and_a_clean_tree(tmp_path: Path) -> None:
    checkout, shas = _built(tmp_path, HISTORY)
    state = _state(checkout, tmp_path)
    assert state["head"] == {"ref": "refs/heads/trunk", "sha": shas[1]}, "HEAD differs"
    assert state["refs"] == {"refs/heads/trunk": shas[1], "refs/heads/side": shas[2]}, "refs"
    assert [state[key] for key in ("status", "unmerged", "markers", "worktrees")] == [[]] * 4
    assert state["files"] == {}, "no path was named, yet files were hashed"
    again = git_state(checkout, run_root=tmp_path)
    assert git_state_delta(state, again) == {}, "an unchanged repository has a delta"


def test_a_delta_names_added_removed_and_moved_refs_head_and_status(tmp_path: Path) -> None:
    checkout, shas = _built(tmp_path, HISTORY)
    before = _state(checkout, tmp_path)
    _git(checkout, "branch", "fresh", shas[0], home=tmp_path)
    _git(checkout, "branch", "-D", "side", home=tmp_path)
    _git(checkout, "commit", "-q", "--allow-empty", "-m", "third", home=tmp_path)
    third = _git(checkout, "rev-parse", "HEAD", home=tmp_path)
    (checkout / "a.txt").write_text("edited\n")
    (checkout / "new.txt").write_text("new\n")
    after = _state(checkout, tmp_path)
    assert git_state_delta(before, after) == {
        "head": {
            "before": {"ref": "refs/heads/trunk", "sha": shas[1]},
            "after": {"ref": "refs/heads/trunk", "sha": third},
        },
        "refs": {
            "added": {"refs/heads/fresh": shas[0]},
            "removed": {"refs/heads/side": shas[2]},
            "changed": {"refs/heads/trunk": {"before": shas[1], "after": third}},
        },
        "status": {"before": [], "after": [" M a.txt", "?? new.txt"]},
    }, "the delta differs"


def test_a_conflicted_merge_shows_its_markers_and_unmerged_stages(tmp_path: Path) -> None:
    checkout, _ = _built(tmp_path, CONFLICTING)
    merged = _run(checkout, "merge", "-q", "side", home=tmp_path)
    assert merged.returncode != 0, "the fixture merge did not conflict"
    state = _state(checkout, tmp_path)
    assert state["markers"] == ["MERGE_HEAD", "ORIG_HEAD"], f"markers: {state['markers']}"
    stages = [(line.split()[2], line.split("\t")[1]) for line in state["unmerged"]]
    assert stages == [("1", "a.txt"), ("2", "a.txt"), ("3", "a.txt")], f"stages: {stages}"
    assert state["status"] == ["UU a.txt"], f"status: {state['status']}"


def test_named_paths_hash_their_bytes_and_a_missing_path_is_null(tmp_path: Path) -> None:
    checkout, _ = _built(tmp_path, HISTORY)
    state = _state(checkout, tmp_path, paths=("a.txt", "gone.txt"))
    digest = hashlib.sha256(b"a2\n").hexdigest()
    assert state["files"] == {"a.txt": digest, "gone.txt": None}, f"files: {state['files']}"


def test_linked_worktrees_are_listed_relative_to_the_run_root(tmp_path: Path) -> None:
    checkout, _ = _built(tmp_path, HISTORY)
    _git(checkout, "worktree", "add", "-q", str(tmp_path / "wt-side"), "side", home=tmp_path)
    state = _state(checkout, tmp_path)
    assert state["worktrees"] == [{"path": "wt-side", "branch": "refs/heads/side"}], "worktrees"


def test_staged_and_removed_paths_are_in_the_index(tmp_path: Path) -> None:
    checkout, _ = _built(tmp_path, HISTORY)
    step = {"git": "synthetic", "staged": {"a.txt": "changed\n", "c.txt": "c\n"}}
    apply_git_steps({**step, "removed": ["b.txt"]}, checkout=checkout, run_root=tmp_path)
    assert _porcelain(checkout, tmp_path) == ["M  a.txt", "D  b.txt", "A  c.txt"], "the index"
    assert not (checkout / "b.txt").exists(), "a removed path is still on disk"
    escaping = {"git": "synthetic", "staged": {"../escape.txt": "x\n"}}
    refusal = _refusal(lambda: apply_git_steps(escaping, checkout=checkout, run_root=tmp_path))
    assert refusal is not None and "outside the checkout" in refusal, f"escape: {refusal}"
    assert not (tmp_path / "escape.txt").exists(), "a refused staged path was written"


def test_a_checkout_hook_is_installed_executable_and_runs(tmp_path: Path) -> None:
    checkout, _ = _built(tmp_path, HISTORY)
    step = {"git": "synthetic", "hooks": {"pre-commit": REFUSING_HOOK}}
    apply_git_steps(step, checkout=checkout, run_root=tmp_path)
    hook = checkout / ".git" / "hooks" / "pre-commit"
    assert hook.is_file() and hook.read_text() == REFUSING_HOOK, "the hook was not written"
    assert hook.stat().st_mode & stat.S_IXUSR, "the hook is not executable"
    committed = _run(checkout, "commit", "-q", "--allow-empty", "-m", "blocked", home=tmp_path)
    assert committed.returncode != 0 and "synthetic refusal" in committed.stderr, "hook not run"
    unknown = {"git": "synthetic", "hooks": {"synthetic-hook": REFUSING_HOOK}}
    refusal = _refusal(lambda: apply_git_steps(unknown, checkout=checkout, run_root=tmp_path))
    assert refusal is not None and "hook" in refusal, f"unknown hook: {refusal}"


def test_a_bare_origin_holds_the_pushed_revs_and_sets_each_upstream(tmp_path: Path) -> None:
    checkout, shas = _built(tmp_path, HISTORY)
    origin = {"dir": "origins/synthetic", "push": {"trunk": shas[0], "side": "side"}}
    apply_git_steps({"git": "synthetic", "origin": origin}, checkout=checkout, run_root=tmp_path)
    bare = tmp_path / "origins" / "synthetic"
    assert bare.is_dir(), "no origin repository was made"
    assert _git(bare, "rev-parse", "--is-bare-repository", home=tmp_path) == "true", "not bare"
    url = _git(checkout, "remote", "get-url", "origin", home=tmp_path)
    assert Path(url).resolve() == bare.resolve(), f"origin url: {url}"
    pushed = _git(bare, "for-each-ref", "--format=%(refname) %(objectname)", home=tmp_path)
    assert pushed.splitlines() == [f"refs/heads/side {shas[2]}", f"refs/heads/trunk {shas[0]}"]
    upstream = _git(checkout, "rev-parse", "--abbrev-ref", "trunk@{upstream}", home=tmp_path)
    assert upstream == "origin/trunk", f"trunk tracks {upstream}"
    counts = _git(
        checkout, "rev-list", "--left-right", "--count", "trunk...trunk@{u}", home=tmp_path
    )
    assert counts.split() == ["1", "0"], f"ahead and behind: {counts}"
    outside = {"git": "synthetic", "origin": {"dir": "../outside", "push": {}}}
    refusal = _refusal(lambda: apply_git_steps(outside, checkout=checkout, run_root=tmp_path))
    assert refusal is not None and "outside the run root" in refusal, f"outside: {refusal}"


@pytest.mark.parametrize("directory", [".", "origin-alias"])
def test_git_origin_refuses_the_run_root(tmp_path: Path, directory: str) -> None:
    checkout, _ = _built(tmp_path, HISTORY)
    (tmp_path / "origin-alias").symlink_to(tmp_path, target_is_directory=True)
    step = {"origin": {"dir": directory}}
    with pytest.raises(GitHistoryError, match="a git origin must be below the run root"):
        apply_git_steps(step, checkout=checkout, run_root=tmp_path)
    assert not (tmp_path / "HEAD").exists()


def test_an_origin_hook_is_installed_after_the_pushes_and_guards_later_ones(
    tmp_path: Path,
) -> None:
    checkout, shas = _built(tmp_path, HISTORY)
    guarded = {
        "dir": "origins/guarded",
        "push": {"trunk": "trunk"},
        "hooks": {"pre-receive": REFUSING_HOOK},
    }
    apply_git_steps({"git": "synthetic", "origin": guarded}, checkout=checkout, run_root=tmp_path)
    bare = tmp_path / "origins" / "guarded"
    assert bare.is_dir(), "no origin repository was made"
    assert _git(bare, "rev-parse", "refs/heads/trunk", home=tmp_path) == shas[1], "not pushed"
    hook = bare / "hooks" / "pre-receive"
    assert hook.is_file() and os.access(hook, os.X_OK), "the origin hook is not executable"
    refused = _run(checkout, "push", "-q", "origin", "side", home=tmp_path)
    assert refused.returncode != 0 and "synthetic refusal" in refused.stderr, "push not guarded"


def test_a_git_seed_applies_its_further_steps_after_the_history(tmp_path: Path) -> None:
    probe = build_history(tmp_path / "probe", HISTORY, run_root=tmp_path)
    histories = {"synthetic": {**HISTORY, "expected_shas": probe}}
    checkout = tmp_path / "checkout"
    step = {"git": "synthetic", "staged": {"c.txt": "c\n"}, "removed": ["b.txt"]}
    built = apply_git_seed(step, checkout=checkout, run_root=tmp_path, histories=histories)
    assert built == probe, "the seed built another history"
    assert _porcelain(checkout, tmp_path) == ["D  b.txt", "A  c.txt"], "the steps were not applied"
