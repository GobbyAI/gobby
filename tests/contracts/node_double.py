"""The frame-recording node double for the in-process agents and checkout vector families.

``NodeDouble`` stands in for the hub's node-command client. It records every outbound frame
(machine, command, payload, timeout) as sent, answers each command from a script (a result,
or a routing code raised as ``NodeCommandError`` with its delivery stage), reports which
machines are connected, and records reported-pane entries as case inputs. ``installed``
routes every consumer module's ``node_command_client`` to the double for a block.
"""

from __future__ import annotations

import contextlib
from collections.abc import Iterable, Iterator, Mapping, Sequence
from dataclasses import dataclass
from typing import Any

from gobby.hub.node_client import DeliveryStage

NODE_CONSUMER_MODULES: tuple[str, ...] = ()
"""Modules that bind ``node_command_client`` by name; ``installed`` patches each one."""


class NodeDoubleUnscripted(AssertionError):
    """A case sent a command the double has no script for."""


@dataclass(frozen=True)
class Frame:
    """One outbound node command as it was sent."""

    machine_id: str
    command: str
    payload: dict[str, Any]
    timeout_ms: int


class NodeDouble:
    """Scripted node answers plus the ordered log of every frame sent."""

    def __init__(self, connected: Iterable[str] = ()) -> None:
        del connected

    def script(
        self,
        command: str,
        result: Mapping[str, Any] | None = None,
        *,
        code: str | None = None,
        stage: DeliveryStage = None,
        machine_id: str | None = None,
    ) -> None:
        """Queue one answer for ``command``: ``result``, or ``code`` raised with ``stage``.

        A ``machine_id`` script answers only that machine and wins over the command's
        default. Answers are used in queue order and the last one repeats.
        """

    def connect(self, machine_id: str) -> None:
        """Report ``machine_id`` as connected."""

    def disconnect(self, machine_id: str) -> None:
        """Stop reporting ``machine_id`` as connected."""

    async def send(
        self, machine_id: str, command: str, payload: dict[str, Any], timeout_ms: int = 30000
    ) -> dict[str, Any]:
        """Record the frame, then return its scripted result or raise its routing code.

        An unscripted command is recorded and refused with ``NodeDoubleUnscripted``.
        """
        return {}

    async def connected_machine_ids(self) -> set[str]:
        """The connected machines."""
        return set()

    async def is_connected(self, machine_id: str) -> bool:
        """Whether ``machine_id`` is connected."""
        return False

    def report_panes(
        self, machine_id: str, panes: Sequence[Mapping[str, Any]]
    ) -> list[dict[str, Any]]:
        """Record a node's reported-pane entries as case inputs; return a copy to apply."""
        return []

    def frames(self) -> list[Frame]:
        """The frames sent, in order."""
        return []

    def frame_log(self) -> list[dict[str, Any]]:
        """The frames as JSON-shaped entries, for a case's recorded side effects."""
        return []

    def reported(self) -> list[dict[str, Any]]:
        """The reported-pane inputs, in order, as ``{"machine_id", "panes"}`` entries."""
        return []

    @contextlib.contextmanager
    def installed(self) -> Iterator[NodeDouble]:
        """Route each ``NODE_CONSUMER_MODULES`` module's client to this double for the block."""
        yield self
