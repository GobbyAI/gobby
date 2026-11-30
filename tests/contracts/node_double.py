"""The frame-recording node double for the in-process agents and checkout vector families.

``NodeDouble`` stands in for the hub's node-command client. It records every outbound frame
(machine, command, payload, timeout) as sent, answers each command from a script (a result,
or a routing code raised as ``NodeCommandError`` with its delivery stage), reports which
machines are connected, and records reported-pane entries as case inputs. ``installed``
routes every consumer module's ``node_command_client`` to the double for a block.
"""

from __future__ import annotations

import contextlib
import copy
import importlib
from collections.abc import Iterable, Iterator, Mapping, Sequence
from dataclasses import dataclass
from typing import Any

from gobby.hub.node_client import DeliveryStage, NodeCommandError

NODE_CONSUMER_MODULES: tuple[str, ...] = (
    "gobby.hooks.checkout_reads",
    "gobby.hub.machine_routing",
    "gobby.hub.remote_cancel",
    "gobby.hub.remote_reconcile",
    "gobby.hub.remote_spawn",
    "gobby.hub.remote_terminal",
    "gobby.hub.remote_workspaces",
    "gobby.servers.routes.source_control",
)
"""Modules that bind ``node_command_client`` by name; ``installed`` patches each one."""

_CLIENT_ATTRIBUTE = "node_command_client"


class NodeDoubleUnscripted(AssertionError):
    """A case sent a command the double has no script for."""


@dataclass(frozen=True)
class Frame:
    """One outbound node command as it was sent."""

    machine_id: str
    command: str
    payload: dict[str, Any]
    timeout_ms: int


@dataclass(frozen=True)
class _Answer:
    """One scripted answer: a result, or a routing code raised with its stage."""

    result: dict[str, Any]
    code: str | None
    stage: DeliveryStage


class NodeDouble:
    """Scripted node answers plus the ordered log of every frame sent."""

    def __init__(self, connected: Iterable[str] = ()) -> None:
        self._connected: set[str] = set(connected)
        self._scripts: dict[tuple[str, str | None], list[_Answer]] = {}
        self._frames: list[Frame] = []
        self._reported: list[dict[str, Any]] = []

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
        answer = _Answer(result=copy.deepcopy(dict(result or {})), code=code, stage=stage)
        self._scripts.setdefault((command, machine_id), []).append(answer)

    def connect(self, machine_id: str) -> None:
        """Report ``machine_id`` as connected."""
        self._connected.add(machine_id)

    def disconnect(self, machine_id: str) -> None:
        """Stop reporting ``machine_id`` as connected."""
        self._connected.discard(machine_id)

    def _next_answer(self, machine_id: str, command: str) -> _Answer | None:
        queue = self._scripts.get((command, machine_id)) or self._scripts.get((command, None))
        if not queue:
            return None
        return queue.pop(0) if len(queue) > 1 else queue[0]

    async def send(
        self, machine_id: str, command: str, payload: dict[str, Any], timeout_ms: int = 30000
    ) -> dict[str, Any]:
        """Record the frame, then return its scripted result or raise its routing code.

        An unscripted command is recorded and refused with ``NodeDoubleUnscripted``.
        """
        self._frames.append(Frame(machine_id, command, copy.deepcopy(payload), timeout_ms))
        answer = self._next_answer(machine_id, command)
        if answer is None:
            raise NodeDoubleUnscripted(
                f"no scripted answer for node command {command} to machine {machine_id}"
            )
        if answer.code is not None:
            raise NodeCommandError(answer.code, stage=answer.stage)
        return copy.deepcopy(answer.result)

    async def connected_machine_ids(self) -> set[str]:
        """The connected machines."""
        return set(self._connected)

    async def is_connected(self, machine_id: str) -> bool:
        """Whether ``machine_id`` is connected."""
        return machine_id in self._connected

    def report_panes(
        self, machine_id: str, panes: Sequence[Mapping[str, Any]]
    ) -> list[dict[str, Any]]:
        """Record a node's reported-pane entries as case inputs; return a copy to apply."""
        entries = [copy.deepcopy(dict(pane)) for pane in panes]
        self._reported.append({"machine_id": machine_id, "panes": entries})
        return copy.deepcopy(entries)

    def frames(self) -> list[Frame]:
        """The frames sent, in order."""
        return [
            Frame(frame.machine_id, frame.command, copy.deepcopy(frame.payload), frame.timeout_ms)
            for frame in self._frames
        ]

    def frame_log(self) -> list[dict[str, Any]]:
        """The frames as JSON-shaped entries, for a case's recorded side effects."""
        return [
            {
                "machine_id": frame.machine_id,
                "command": frame.command,
                "payload": copy.deepcopy(frame.payload),
                "timeout_ms": frame.timeout_ms,
            }
            for frame in self._frames
        ]

    def reported(self) -> list[dict[str, Any]]:
        """The reported-pane inputs, in order, as ``{"machine_id", "panes"}`` entries."""
        return copy.deepcopy(self._reported)

    @contextlib.contextmanager
    def installed(self) -> Iterator[NodeDouble]:
        """Route each ``NODE_CONSUMER_MODULES`` module's client to this double for the block."""
        with contextlib.ExitStack() as stack:
            for name in NODE_CONSUMER_MODULES:
                module = importlib.import_module(name)
                original = getattr(module, _CLIENT_ATTRIBUTE)
                setattr(module, _CLIENT_ATTRIBUTE, self._client)
                stack.callback(setattr, module, _CLIENT_ATTRIBUTE, original)
            yield self

    def _client(self) -> NodeDouble:
        return self
