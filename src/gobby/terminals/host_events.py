"""Typed lifecycle events carried by a dedicated gterm control connection."""

from __future__ import annotations

import asyncio
from collections.abc import AsyncIterator, Awaitable, Callable
from dataclasses import dataclass
from typing import Any, Literal

from gobby.terminals.composer_edits import ComposerEdit, decode_edits
from gobby.terminals.host_protocol import HostListRow

InputKind = Literal["input", "paste"]
InputEffect = Literal["control", "cursor", "edit"]
InterruptKind = Literal["esc", "ctrl_c"]


@dataclass(frozen=True)
class HostInventorySnapshot:
    rows: tuple[HostListRow, ...]
    epoch: str
    seq: int


@dataclass(frozen=True)
class TerminalExitedEvent:
    terminal_id: str
    host_terminal_id: str
    exit_code: int | None
    epoch: str
    seq: int


@dataclass(frozen=True)
class InputActivityEvent:
    """One accepted ``Input``/``Paste`` on a granted frame stream, without its payload."""

    terminal_id: str
    host_terminal_id: str
    attachment_id: str
    kind: InputKind
    bytes: int
    interrupt: InterruptKind | None
    epoch: str
    seq: int
    # The chunk holds CR outside bracketed paste; ``None`` from a host without the flag.
    submit: bool | None = None
    effect: InputEffect = "edit"
    edits: tuple[ComposerEdit, ...] | None = None
    edit_summary_present: bool = False


@dataclass(frozen=True)
class ControlWriteEvent:
    """Accepted control input, distinct from viewer input and without its text."""

    terminal_id: str
    host_terminal_id: str
    connection_id: str
    epoch: str
    seq: int


HostEvent = TerminalExitedEvent | InputActivityEvent | ControlWriteEvent
GAP_BUFFER_ENTRIES = 4_096
GAP_BUFFER_BYTES = 4 * 1024 * 1024


def _input_kind(value: object) -> InputKind:
    if value == "input":
        return "input"
    if value == "paste":
        return "paste"
    raise ValueError(f"unknown input_activity kind: {value!r}")


def _interrupt_kind(value: object) -> InterruptKind | None:
    if value is None:
        return None
    if value == "esc":
        return "esc"
    if value == "ctrl_c":
        return "ctrl_c"
    raise ValueError(f"unknown input_activity interrupt: {value!r}")


def _input_effect(value: object) -> InputEffect:
    if value == "control":
        return "control"
    if value == "cursor":
        return "cursor"
    if value == "edit":
        return "edit"
    raise ValueError(f"unknown input_activity effect: {value!r}")


def decode_host_event(payload: dict[str, Any]) -> HostEvent:
    event = str(payload.get("event", ""))
    if event == "control_write":
        terminal, host_id = payload["terminal_id"], payload["host_terminal_id"]
        connection, epoch, seq = payload["connection_id"], payload["epoch"], payload["seq"]
        if (
            not all(isinstance(key, str) and key for key in (terminal, host_id, epoch, connection))
            or type(seq) is not int
            or seq <= 0
        ):
            raise ValueError("invalid control write event")
        return ControlWriteEvent(terminal, host_id, connection, epoch, seq)
    if event == "terminal_exited":
        return TerminalExitedEvent(
            terminal_id=str(payload["terminal_id"]),
            host_terminal_id=str(payload["host_terminal_id"]),
            exit_code=(int(payload["exit_code"]) if payload.get("exit_code") is not None else None),
            epoch=str(payload["epoch"]),
            seq=int(payload["seq"]),
        )
    if event == "input_activity":
        return InputActivityEvent(
            terminal_id=str(payload["terminal_id"]),
            host_terminal_id=str(payload["host_terminal_id"]),
            attachment_id=str(payload["attachment_id"]),
            kind=_input_kind(payload["kind"]),
            bytes=int(payload["bytes"]),
            interrupt=_interrupt_kind(payload.get("interrupt")),
            epoch=str(payload["epoch"]),
            seq=int(payload["seq"]),
            submit=submit if isinstance(submit := payload.get("submit"), bool) else None,
            effect=_input_effect(payload.get("effect", "edit")),
            edits=decode_edits(payload.get("edits"), submit=payload.get("submit")),
            edit_summary_present="edits" in payload,
        )
    raise ValueError(f"unknown host event: {event}")


def decode_composer_gap(proof: object, since: int | None, through: int) -> frozenset[str] | None:
    """Only a complete account of this subscription's missing interval is usable."""
    if not isinstance(proof, dict) or since is None or not 0 <= since < through:
        return None
    start, end, changed = proof.get("since"), proof.get("through"), proof.get("changed")
    if (
        type(start) is not int
        or type(end) is not int
        or start != since
        or end != through
        or not isinstance(changed, list)
        or len(changed) > through - since
        or not all(isinstance(key, str) and key for key in changed)
    ):
        return None
    terminals = frozenset(changed)
    return terminals if len(terminals) == len(changed) else None


class HostEventStream(AsyncIterator[HostEvent]):
    def __init__(
        self,
        client: Any,
        *,
        epoch: str,
        seq: int,
        gap: bool,
        composer_gap: frozenset[str] | None = None,
        composer_floor: int | None = None,
    ) -> None:
        self._client = client
        self.epoch = epoch
        self.seq = seq
        self.gap = gap
        self.composer_gap = composer_gap
        self.composer_floor = composer_floor

    def __aiter__(self) -> HostEventStream:
        return self

    async def __anext__(self) -> HostEvent:
        payload = await self._client._next_event_payload()
        if payload is None:
            raise StopAsyncIteration
        return decode_host_event(payload)

    async def aclose(self) -> None:
        await self._client.close()


async def collect_gap_cut(
    stream: HostEventStream,
    fetch_inventory: Callable[[], Awaitable[HostInventorySnapshot]],
    observe: Callable[[HostEvent], None] | None = None,
) -> tuple[HostInventorySnapshot, list[HostEvent]]:
    """Buffer a subscribed stream around an inventory cut, repeating after overflow.

    ``observe`` sees every event read, including those the cut and an overflow drop.
    """
    while True:
        buffered: list[HostEvent] = []
        buffered_bytes = 0
        overflowed = False
        inventory_task: asyncio.Future[HostInventorySnapshot] = asyncio.ensure_future(
            fetch_inventory()
        )
        next_event: asyncio.Task[HostEvent] | None = None
        try:
            while not inventory_task.done():
                next_event = asyncio.create_task(anext(stream))
                pending: set[asyncio.Future[HostInventorySnapshot] | asyncio.Task[HostEvent]] = {
                    inventory_task,
                    next_event,
                }
                done, _ = await asyncio.wait(pending, return_when=asyncio.FIRST_COMPLETED)
                if next_event in done:
                    event = next_event.result()
                    if observe is not None:
                        observe(event)
                    event_bytes = len(repr(event).encode("utf-8"))
                    if (
                        len(buffered) >= GAP_BUFFER_ENTRIES
                        or buffered_bytes + event_bytes > GAP_BUFFER_BYTES
                    ):
                        buffered.clear()
                        buffered_bytes = 0
                        overflowed = True
                    elif not overflowed:
                        buffered.append(event)
                        buffered_bytes += event_bytes
                    next_event = None
            snapshot = await inventory_task
            if next_event is not None:
                if next_event.done():
                    event = next_event.result()
                    if observe is not None:
                        observe(event)
                    event_bytes = len(repr(event).encode("utf-8"))
                    if (
                        len(buffered) >= GAP_BUFFER_ENTRIES
                        or buffered_bytes + event_bytes > GAP_BUFFER_BYTES
                    ):
                        buffered.clear()
                        overflowed = True
                    elif not overflowed:
                        buffered.append(event)
                else:
                    next_event.cancel()
                    await asyncio.gather(next_event, return_exceptions=True)
        except BaseException:
            inventory_task.cancel()
            if next_event is not None:
                next_event.cancel()
            await asyncio.gather(
                inventory_task,
                *([next_event] if next_event is not None else []),
                return_exceptions=True,
            )
            raise
        if overflowed:
            continue
        replay = sorted(
            (
                event
                for event in buffered
                if event.epoch == snapshot.epoch and event.seq > snapshot.seq
            ),
            key=lambda event: event.seq,
        )
        return snapshot, replay
