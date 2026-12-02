"""A replayed case runs in a scratch outside its group daemon's run root.

The group daemon's run root is its e2e project directory and git repository. A CLI case whose
sandbox sits inside it resolves that project and repository from its cwd, so replay must hand
the case a scratch outside the run root, as the family recorder does.

No daemon starts here: the run database, the group daemon and the per-case observation are
fakes, and the fake observation records the scratch it was given.
"""

from __future__ import annotations

from collections.abc import Iterator, Mapping
from contextlib import contextmanager
from pathlib import Path
from typing import Any

import pytest

from tests.contracts import pilot_replay, recorder_v3, recorder_v3_isolation

pytestmark = pytest.mark.unit

FAMILY = "pilot_scratch"
CASE = {"name": "pilot_scratch_a", "kind": "cli", "family": FAMILY}


def _cli_sandbox(scratch: Path) -> Path:
    """Where a family's CLI sandbox sits: a directory nested under the case scratch."""
    return (scratch / "cli" / FAMILY).resolve()


class _FakeDaemon:
    def __init__(self, run_root: Path) -> None:
        self.project_dir = run_root
        self.home = run_root / ".gobby-home"

    def operator_headers(self) -> dict[str, str]:
        return {}


class _Edge:
    """A provider edge that serves no host: a group daemon is refused without one."""

    def hits(self) -> list[dict[str, Any]]:
        return []

    def clear(self) -> None:
        return None


def _project(run_root: Path) -> None:
    """Lay out the run root as the group daemon's e2e project and git repository."""
    (run_root / ".gobby").mkdir(parents=True)
    (run_root / ".gobby" / "project.json").write_text("{}")
    (run_root / ".git").mkdir()


def _replay_scratch(monkeypatch: pytest.MonkeyPatch, run_root: Path) -> Path:
    """Run one case through a group daemon on fakes and return the scratch it was given."""
    seen: list[Path] = []

    @contextmanager
    def fake_daemon(
        run: object, *, run_root: Path, startup: object = None, edge: object = None
    ) -> Iterator[Any]:
        recorder_v3_isolation.require_provider_edge(edge, "a recorder daemon")
        _project(run_root)
        yield _FakeDaemon(run_root)

    @contextmanager
    def fake_database() -> Iterator[object]:
        yield object()

    def fake_observe(
        run: object, daemon: object, template: Mapping[str, Any], *, scratch: Path, **_: Any
    ) -> tuple[dict[str, Any], tuple[str, ...]]:
        seen.append(scratch)
        return {"response": {}}, ()

    def no_seed(registry: object, daemon: object, run: object) -> None:
        return None

    monkeypatch.setattr(recorder_v3_isolation, "isolated_recorder_daemon", fake_daemon)
    monkeypatch.setattr(recorder_v3, "open_run_database", fake_database)
    monkeypatch.setattr(recorder_v3, "observe_template", fake_observe)
    monkeypatch.setattr(pilot_replay, "_seed_registry", no_seed)
    group = pilot_replay.GroupDaemon(FAMILY, FAMILY, {}, run_root, edge=_Edge())
    try:
        group.run_case(CASE)
    finally:
        group.close()
    assert len(seen) == 1, f"the group daemon observed {len(seen)} cases for one run_case"
    return seen[0]


def test_group_daemon_runs_a_case_in_a_scratch_outside_its_run_root(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    run_root = tmp_path / "group-0"
    scratch = _replay_scratch(monkeypatch, run_root)
    resolved, root = scratch.resolve(), run_root.resolve()
    assert resolved != root and root not in resolved.parents, (
        f"the replayed case's scratch {scratch} lies inside the group daemon's run root {run_root}"
    )


def test_a_replayed_cli_sandbox_sees_no_group_project_or_git_repository(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    run_root = tmp_path / "group-0"
    scratch = _replay_scratch(monkeypatch, run_root)
    sandbox = _cli_sandbox(scratch)
    top = tmp_path.resolve()
    ancestors = [sandbox, *(parent for parent in sandbox.parents if top in parent.parents)]
    found = [
        str(directory)
        for directory in ancestors
        if (directory / ".gobby" / "project.json").exists() or (directory / ".git").exists()
    ]
    assert found == [], f"the replayed CLI sandbox {sandbox} resolves a project or repo in {found}"
