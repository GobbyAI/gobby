"""The provider edge of a family group daemon: started only for a startup with channel rows."""

from __future__ import annotations

import socket
from pathlib import Path

import pytest

from tests.contracts.comms.fake_edge import FakeEdge
from tests.contracts.recorder_v3_group_edge import (
    EDGE_DIR_SUFFIX,
    edge_argument,
    group_edge,
    needs_edge,
)

CHANNEL_ROW = {"id": "corpus-channel", "channel_type": "slack", "name": "corpus-slack"}


@pytest.mark.unit
@pytest.mark.parametrize(
    "startup",
    [None, {}, {"config": {"communications.enabled": True}}, {"channels": []}],
    ids=["none", "empty", "config-only", "no-rows"],
)
def test_a_startup_without_channel_rows_needs_no_edge(startup: dict[str, object] | None) -> None:
    assert needs_edge(startup) is False, f"{startup!r} asked for a provider edge"


@pytest.mark.unit
def test_a_startup_with_channel_rows_needs_an_edge() -> None:
    assert needs_edge({"channels": [CHANNEL_ROW]}) is True, "channel rows asked for no edge"


@pytest.mark.unit
def test_a_daemon_without_an_edge_gets_no_edge_keyword(tmp_path: Path) -> None:
    assert edge_argument(None) == {}, "a group without an edge passed an edge keyword"
    edge = FakeEdge(tmp_path)

    assert edge_argument(edge) == {"edge": edge}, "a group's edge did not reach its daemon"


@pytest.mark.unit
def test_a_group_without_channel_rows_starts_no_edge(tmp_path: Path) -> None:
    run_root = tmp_path / "group-0"

    with group_edge({"config": {}}, run_root) as edge:
        assert edge is None, "a group without channel rows started a provider edge"

    assert not (tmp_path / f"group-0{EDGE_DIR_SUFFIX}").exists(), "an edge directory was made"


@pytest.mark.integration
def test_a_group_with_channel_rows_starts_and_stops_its_edge(tmp_path: Path) -> None:
    run_root = tmp_path / "group-0"

    with group_edge({"channels": [CHANNEL_ROW]}, run_root) as edge:
        assert edge is not None, "a group with channel rows started no provider edge"
        host, port = edge.address
        with socket.create_connection((host, port), timeout=5):
            pass
        assert (tmp_path / f"group-0{EDGE_DIR_SUFFIX}").is_dir(), "the edge root is not beside"

    assert not run_root.exists(), "the edge wrote into the group's run root"
    with pytest.raises(OSError):
        socket.create_connection((host, port), timeout=5).close()
