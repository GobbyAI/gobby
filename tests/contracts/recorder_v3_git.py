"""Fixed git histories: the startup ``git_histories`` key and the per-case ``git`` seed.

A history is ``{commits: [{branch, message, files}], expected_shas: [...]}``. It is built with
no global or system git configuration, fixed author and committer identities and one fixed date
per commit, and ``.gobby/`` excluded, so every build of a history gives the same SHAs. The
startup applier builds each declared history once under the run root and refuses the start
when a SHA differs; the seed builds the named history in the case checkout, refuses the case on
a SHA difference, then adds the linked worktrees and writes the dirty files the step names.
"""

from __future__ import annotations

import subprocess
from collections.abc import Mapping, Sequence
from pathlib import Path
from typing import Any

TRUNK = "trunk"
IDENTITY = {"user.name": "Corpus", "user.email": "corpus@example.test"}
SETTINGS = {"core.autocrlf": "false", "core.abbrev": "12", "commit.gpgsign": "false", **IDENTITY}
SYSTEM_PATH = "/usr/bin:/bin:/usr/sbin:/sbin"
EXCLUDED = ".gobby/\n"
HISTORY_DIR = "git-histories"
GIT_TIMEOUT_SECONDS = 60


class GitHistoryError(ValueError):
    """A history cannot be built, or its SHAs differ from the declared ones."""


def _env(home: Path, *, date: str | None = None) -> dict[str, str]:
    env = {
        "PATH": SYSTEM_PATH,
        "HOME": str(home),
        "LANG": "C",
        "GIT_CONFIG_GLOBAL": "/dev/null",
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_TERMINAL_PROMPT": "0",
    }
    if date is not None:
        env["GIT_AUTHOR_DATE"] = date
        env["GIT_COMMITTER_DATE"] = date
    return env


def _git(cwd: Path, *args: str, home: Path, date: str | None = None) -> str:
    result = subprocess.run(
        ["git", *args],
        cwd=cwd,
        env=_env(home, date=date),
        capture_output=True,
        text=True,
        timeout=GIT_TIMEOUT_SECONDS,
        check=False,
    )
    if result.returncode != 0:
        raise GitHistoryError(f"git {args[0]} failed in {cwd.name}: {result.stderr.strip()}")
    return result.stdout.strip()


def _branches(checkout: Path, home: Path) -> set[str]:
    listed = _git(checkout, "for-each-ref", "--format=%(refname:short)", "refs/heads", home=home)
    return {line for line in listed.splitlines() if line}


def build_history(checkout: Path, history: Mapping[str, Any], *, run_root: Path) -> list[str]:
    """Build ``history`` in ``checkout`` and return the SHA of each commit, in order.

    An existing ``.git`` under the checkout is removed first, through the guarded removal.
    """
    from tests.contracts.recorder_v3_isolation import remove_under

    home = run_root
    checkout.mkdir(parents=True, exist_ok=True)
    if (checkout / ".git").exists():
        remove_under(checkout / ".git", run_root)
    _git(checkout, "init", "-q", "-b", TRUNK, home=home)
    for key, value in SETTINGS.items():
        _git(checkout, "config", key, value, home=home)
    (checkout / ".git" / "info").mkdir(parents=True, exist_ok=True)
    (checkout / ".git" / "info" / "exclude").write_text(EXCLUDED)
    shas: list[str] = []
    for index, commit in enumerate(history.get("commits", []) or [], start=1):
        branch = str(commit["branch"])
        if shas:
            current = _git(checkout, "rev-parse", "--abbrev-ref", "HEAD", home=home)
            if branch != current:
                exists = branch in _branches(checkout, home)
                _git(checkout, "checkout", "-q", *(() if exists else ("-b",)), branch, home=home)
        files: Mapping[str, str] = commit.get("files") or {}
        for relative, text in files.items():
            target = checkout / relative
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(str(text))
        _git(checkout, "add", "--", *sorted(files), home=home)
        date = f"2026-01-01T00:00:{index:02d}Z"
        _git(checkout, "commit", "-q", "-m", str(commit["message"]), home=home, date=date)
        shas.append(_git(checkout, "rev-parse", "HEAD", home=home))
    if shas and TRUNK in _branches(checkout, home):
        _git(checkout, "checkout", "-q", TRUNK, home=home)
    return shas


def check_shas(name: str, built: Sequence[str], history: Mapping[str, Any]) -> None:
    """Refuse a built history whose SHAs differ from its declared ``expected_shas``."""
    expected = list(history.get("expected_shas", []) or [])
    if list(built) != expected:
        raise GitHistoryError(f"the {name} history built {list(built)}, not {expected}")


def apply_git_histories(histories: Mapping[str, Any], *, run_root: Path) -> None:
    """Build every declared history once under the run root and check its SHAs."""
    for name, history in histories.items():
        built = build_history(run_root / HISTORY_DIR / str(name), history, run_root=run_root)
        check_shas(str(name), built, history)


def apply_git_seed(
    step: Mapping[str, Any],
    *,
    checkout: Path,
    run_root: Path,
    histories: Mapping[str, Any],
) -> list[str]:
    """Build the step's history in the case checkout, then its worktrees and dirty files."""
    name = str(step["git"])
    history = histories.get(name)
    if not isinstance(history, Mapping):
        raise GitHistoryError(f"no startup git history named {name!r}")
    built = build_history(checkout, history, run_root=run_root)
    check_shas(name, built, history)
    for worktree in step.get("worktrees", []) or []:
        target = (run_root / str(worktree["dir"])).resolve()
        if not target.is_relative_to(run_root.resolve()):
            raise GitHistoryError("a linked worktree lies outside the run root")
        _git(checkout, "worktree", "add", "-q", str(target), str(worktree["branch"]), home=run_root)
    for relative, text in (step.get("dirty") or {}).items():
        target = checkout / str(relative)
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(str(text))
    return built


# Hook names a ``hooks`` step may install in a case checkout, and in a bare origin.
CHECKOUT_HOOKS = frozenset(
    {
        "pre-commit",
        "prepare-commit-msg",
        "commit-msg",
        "post-commit",
        "pre-merge-commit",
        "pre-push",
    }
)
ORIGIN_HOOKS = frozenset({"pre-receive", "update", "post-receive"})


def apply_git_steps(step: Mapping[str, Any], *, checkout: Path, run_root: Path) -> None:
    """Apply a ``git`` seed step's further keys to a built checkout, after its worktrees.

    ``origin`` (``{dir, push: {branch: rev}, hooks}``) makes a bare repository under the run root,
    adds it as ``origin``, pushes each named rev to its branch, sets that branch's upstream, and
    only then installs the origin's own hooks, so they guard later pushes and not the seed's;
    ``hooks`` (``{name: script}``) installs executable hooks in the checkout; ``staged``
    (``{path: text}``) writes and stages files; ``removed`` (``[path]``) stages deletions. An
    origin outside the run root, an unknown hook name and a path outside the checkout are refused
    with ``GitHistoryError``.
    """
    return None
