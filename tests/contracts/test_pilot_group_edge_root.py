"""Where a replay's shared provider edge keeps its files relative to the group run roots."""

from __future__ import annotations

from collections.abc import Mapping
from pathlib import Path
from typing import Any

import pytest

from tests.contracts import corpus_v3, pilot_replay

FAMILY = "synthetic-family"
MANIFEST = {"shared_families": [FAMILY]}
CASES = (
    {"name": "synthetic-a", "family": FAMILY, "group": "first"},
    {"name": "synthetic-b", "family": FAMILY, "group": "second"},
)


class _StubEdge:
    """Stands in for a started provider edge; records only where it was rooted."""

    def __init__(self, root: Path) -> None:
        self.root = root
        self.stopped = False

    def stop(self) -> None:
        self.stopped = True


class _StubDaemon:
    """Stands in for a group daemon; records the run root and edge it was handed."""

    def __init__(
        self,
        group: str,
        family: str,
        manifest: Mapping[str, Any],
        run_root: Path,
        *,
        edge: Any = None,
        scratch: Path | None = None,
    ) -> None:
        self.run_root = run_root
        self.edge = edge
        self.scratch = scratch

    def close(self) -> None:
        return None


@pytest.mark.unit
def test_the_group_edge_root_lies_in_the_replay_scratch_outside_every_group_run_root(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    edges: list[_StubEdge] = []
    daemons: list[_StubDaemon] = []

    def stub_daemon(
        group: str,
        family: str,
        manifest: Mapping[str, Any],
        run_root: Path,
        *,
        edge: Any = None,
        scratch: Path | None = None,
    ) -> _StubDaemon:
        daemon = _StubDaemon(group, family, manifest, run_root, edge=edge, scratch=scratch)
        daemons.append(daemon)
        return daemon

    def stub_start_edge(root: Path) -> _StubEdge:
        edge = _StubEdge(root)
        edges.append(edge)
        return edge

    monkeypatch.setattr(pilot_replay, "start_edge", stub_start_edge)
    monkeypatch.setattr(pilot_replay, "GroupDaemon", stub_daemon)
    monkeypatch.setattr(corpus_v3, "load_manifest", lambda _corpus_dir: MANIFEST)
    groups = pilot_replay.ReplayGroups((FAMILY,), scratch=tmp_path)

    handed = [groups.daemon_for(case) for case in CASES]

    assert [id(daemon) for daemon in handed] == [id(daemon) for daemon in daemons], (
        "a case was not handed the daemon its group started"
    )
    assert len(edges) == 1, f"one replay started {len(edges)} provider edges"
    edge_root = edges[0].root
    run_roots = [daemon.run_root for daemon in daemons]
    assert len(set(run_roots)) == len(CASES), f"two groups shared a run root: {run_roots}"
    assert edge_root.parent == tmp_path, f"{edge_root} is not in the replay scratch {tmp_path}"
    for run_root in run_roots:
        inside = run_root.is_relative_to(tmp_path)
        assert inside, f"{run_root} is outside the replay scratch {tmp_path}"
        assert not edge_root.is_relative_to(run_root), f"{edge_root} is inside {run_root}"
        assert not run_root.is_relative_to(edge_root), f"{run_root} is inside {edge_root}"
    assert all(daemon.edge is edges[0] for daemon in daemons), "a group got another edge"

    groups.close()

    assert edges[0].stopped, "closing the replay left its provider edge running"
