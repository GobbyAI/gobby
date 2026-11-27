"""The provider edge of one family group daemon.

A group whose startup declares channel rows starts a daemon whose channels reach their
providers, so the daemon is started behind a loopback provider edge, as a landed communications
case's daemon is. The edge lives for the group daemon's life, beside the group's run root (the
run root itself becomes the daemon's project directory), and a group with no channel rows gets
none.
"""

from __future__ import annotations

from collections.abc import Iterator, Mapping
from contextlib import contextmanager
from pathlib import Path
from typing import Any

from tests.contracts.comms.fake_edge import FakeEdge

EDGE_DIR_SUFFIX = "-provider-edge"


def needs_edge(startup: Mapping[str, Any] | None) -> bool:
    """Whether a group startup declares channel rows, whose daemon needs a provider edge."""
    return bool(startup and startup.get("channels"))


def edge_argument(edge: FakeEdge | None) -> dict[str, FakeEdge]:
    """The daemon launcher's ``edge`` keyword for a group with an edge, else nothing.

    A group without channel rows starts its daemon exactly as before, with no edge keyword.
    """
    return {} if edge is None else {"edge": edge}


@contextmanager
def group_edge(startup: Mapping[str, Any] | None, run_root: Path) -> Iterator[FakeEdge | None]:
    """A started provider edge for a group daemon whose startup has channels, else None."""
    if not needs_edge(startup):
        yield None
        return
    root = run_root.parent / f"{run_root.name}{EDGE_DIR_SUFFIX}"
    root.mkdir(parents=True, exist_ok=True)
    edge = FakeEdge(root)
    edge.start()
    try:
        yield edge
    finally:
        edge.stop()
