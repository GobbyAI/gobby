"""Shared world, pane double and event loop for the sessions lifecycle handoff replays.

- ``handoff_world``: the case's rows seeded on an isolated schema (``seeded_world``), plus
  its transcript files, agent runs, claimed tasks and session columns; the session's live
  pane is served by ``PaneRuntime`` through the real terminal manager and runtime registry.
- ``PaneRuntime``: a recording terminal runtime for every seeded pane. It records each write
  (``send_key``, ``type_text``) and each ``terminate`` in order; snapshots are answered from
  the scripted screen and not recorded, since the boundary watch polls the pane a number of
  times that depends on thread scheduling. A scripted pane plays the provider: an interrupt
  key or a submitted command can append transcript records and change the screen.
- ``run_replay``: one event loop per replay that drains every task the replay left (delivery
  dispatches, continuation prompts, queued web-chat drains) and re-raises a ``BaseException``
  that is not an ``Exception`` from any of them or from a loop callback, so a broken
  production path cannot be swallowed by a done callback or the loop's exception handler.
- ``signal_spy``: ``os.kill`` and ``os.killpg`` recorded and never delivered; a signal-0
  liveness probe is recorded apart from the signals a case sends.
- ``handoff_state``: each seeded session's status, its handoff variables and its staged and
  delivered handoff rows; ``HexIds`` writes 32-hex attempt ids as ordinals.
"""

from __future__ import annotations

import asyncio
import contextlib
import json
import os
import re
import uuid
from collections.abc import Awaitable, Callable, Iterator, Mapping, Sequence
from dataclasses import dataclass, field
from datetime import datetime, tzinfo
from pathlib import Path
from typing import Any, Self, cast
from unittest import mock

import gobby.sessions.compact_continuation as compact_continuation_module
import gobby.sessions.compact_continuation_store as compact_continuation_store_module
from gobby.sessions.handoff import DISPATCH_OWNER
from gobby.sessions.turn_lifecycle import TurnEvidence, TurnLifecycleReducer
from gobby.storage.terminals import TerminalManager
from gobby.terminals.composer_ledger import ComposerLedger, bind_composer_ledger
from gobby.terminals.runtime import (
    Delivered,
    SnapshotMode,
    SnapshotResult,
    TerminalRuntime,
    TerminalRuntimeRegistry,
    TerminalWriteError,
    WriteOutcome,
)
from tests.contracts.agents_launcher import LaunchGuardViolation, no_subprocess_guard
from tests.contracts.sessions_lifecycle_seed import HOST_EPOCH, MACHINES, World
from tests.contracts.sessions_lifecycle_support import CaseContext, SeededWorld, seeded_world

# Variables a handoff answer reads back from each seeded session, in this order.
HANDOFF_VARIABLES = (
    "set_handoff_pending",
    "context_compact_handoff_result",
    "handoff_pull_pending",
    "_handoff_turn_end_pending",
    "set_handoff_found_work",
    "failed_handoff_attempt",
    "context_compact_handoff_delivery_failures",
    "context_compact_handoff_unavailable",
    "handoff_compact_continue_pending",
    "clear_attempt",
    "fresh_session_retired",
)
DISPATCH_OWNER_ALIAS = "dispatch-owner"
_HEX = re.compile(r"(?<![0-9a-f])[0-9a-f]{32}(?![0-9a-f])")
_SNAPSHOT_FAILURE = "synthetic pane is not live"
# The longest key block ``pane_calls`` folds into a repeat.
_MAX_KEY_BLOCK = 8
# Loop turns with no task left before a replay's loop is closed.
_DRAIN_IDLE_TURNS = 5
# Modules that stamp continuation markers with ``datetime.now`` rather than ``utc_now``.
DATETIME_MODULES = (compact_continuation_module, compact_continuation_store_module)


def _frozen_datetime(clock: Any) -> type[datetime]:
    class FrozenDatetime(datetime):
        """``datetime`` whose ``now`` reads the case clock."""

        @classmethod
        def now(cls, tz: tzinfo | None = None) -> Self:
            current: datetime = clock.now()
            return cls.fromtimestamp(current.timestamp(), tz)

    return FrozenDatetime


class HexIds:
    """32-hex ids written as ``@hex:<n>@`` in first-appearance order, aliases by name."""

    def __init__(self) -> None:
        self._names: dict[str, str] = {DISPATCH_OWNER: DISPATCH_OWNER_ALIAS}

    def _token(self, match: re.Match[str]) -> str:
        value = match.group(0)
        if value not in self._names:
            self._names[value] = f"hex:{len(self._names)}"
        return f"@{self._names[value]}@"

    def normalize(self, value: Any) -> Any:
        if isinstance(value, str):
            return _HEX.sub(self._token, value)
        if isinstance(value, Mapping):
            return {str(key): self.normalize(item) for key, item in value.items()}
        if isinstance(value, list | tuple):
            return [self.normalize(item) for item in value]
        return value


@dataclass
class PaneScript:
    """What one seeded pane shows and how the provider answers its writes."""

    screen: str = ""
    dead: bool = False
    on_interrupt: Mapping[str, Any] = field(default_factory=dict)
    on_submit: Mapping[str, Any] = field(default_factory=dict)
    terminate_error: str | None = None
    present_after_terminate: bool = False


@dataclass
class PaneRuntime:
    """Recording terminal runtime for the seeded panes; ``backend`` matches their rows."""

    home: Path
    scripts: dict[str, PaneScript]
    names: dict[str, str]
    calls: list[dict[str, Any]] = field(default_factory=list)
    backend: str = "native"
    # Plays the provider's prompt-submit hook for the session bound to a terminal.
    on_prompt: Callable[[Any], None] | None = None
    _typed: dict[str, str] = field(default_factory=dict)
    _submitted: set[str] = field(default_factory=set)

    def _pane(self, terminal: Any) -> tuple[str, PaneScript]:
        name = self.names.get(str(terminal.id), str(terminal.id))
        return name, self.scripts.setdefault(name, PaneScript())

    def _play(self, name: str, effect: Mapping[str, Any]) -> None:
        script = self.scripts[name]
        if "screen" in effect:
            script.screen = str(effect["screen"])
        for relative, records in effect.get("transcript", {}).items():
            with (self.home / str(relative)).open("a") as handle:
                for record in records:
                    handle.write(json.dumps(record) + "\n")

    async def write_key(self, terminal: Any, key: str) -> WriteOutcome:
        name, script = self._pane(terminal)
        self.calls.append({"method": "send_key", "pane": name, "key": key})
        if script.dead:
            raise TerminalWriteError(stage="none")
        if key == script.on_interrupt.get("key"):
            self._play(name, script.on_interrupt)
        typed = self._typed.pop(name, None) if key == "enter" else None
        if typed is not None and typed.startswith("/") and name not in self._submitted:
            self._submitted.add(name)
            self._play(name, script.on_submit)
        if typed is not None and not typed.startswith("/") and self.on_prompt is not None:
            # A submitted prompt starts a turn: the CLI's prompt hook reaches the daemon.
            self.on_prompt(terminal)
        return Delivered()

    async def write_text(self, terminal: Any, text: str, *, submit: bool = False) -> WriteOutcome:
        name, script = self._pane(terminal)
        self.calls.append({"method": "type_text", "pane": name, "text": text, "submit": submit})
        if script.dead:
            raise TerminalWriteError(stage="none")
        self._typed[name] = text.rstrip("\n")
        return Delivered()

    async def snapshot(
        self, terminal: Any, lines: int = 50, *, mode: SnapshotMode = "text"
    ) -> SnapshotResult:
        _name, script = self._pane(terminal)
        if script.dead:
            raise RuntimeError(_SNAPSHOT_FAILURE)
        size = len(script.screen.encode())
        return SnapshotResult(script.screen, truncated=False, dropped_bytes=0, total_bytes=size)

    async def is_live(self, terminal: Any) -> bool:
        _name, script = self._pane(terminal)
        return not script.dead

    async def session_present(self, terminal: Any) -> bool:
        _name, script = self._pane(terminal)
        return script.present_after_terminate

    async def terminate(self, terminal: Any, grace_seconds: float = 1.0) -> None:
        name, script = self._pane(terminal)
        self.calls.append({"method": "terminate", "pane": name, "grace_seconds": grace_seconds})
        if script.terminate_error is not None:
            raise RuntimeError(script.terminate_error)


@dataclass
class HandoffWorld:
    seeded: SeededWorld
    runtime: PaneRuntime
    terminal_manager: TerminalManager
    runtime_registry: TerminalRuntimeRegistry
    runs: dict[str, str] = field(default_factory=dict)
    tasks: dict[str, str] = field(default_factory=dict)
    hex_ids: HexIds = field(default_factory=HexIds)

    @property
    def world(self) -> World:
        return self.seeded.world

    @property
    def db(self) -> Any:
        return self.seeded.world.db

    def session_id(self, name: str) -> str:
        return self.world.sessions[name]

    def normalize(self, answer: Any) -> dict[str, Any]:
        normalized = self.hex_ids.normalize(self.world.normalizer.normalize(answer))
        if not isinstance(normalized, dict):
            raise TypeError("a handoff answer must be a JSON object")
        return normalized


def _write_transcripts(home: Path, transcripts: Mapping[str, Sequence[Any]]) -> None:
    for relative, records in transcripts.items():
        path = home / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text("".join(json.dumps(record) + "\n" for record in records))


def _seed_session_columns(hw: HandoffWorld, rows: Sequence[Mapping[str, Any]]) -> None:
    for row in rows:
        session_id = hw.session_id(str(row["name"]))
        if "agent_depth" in row:
            hw.db.execute(
                "UPDATE sessions SET agent_depth = %s WHERE id = %s",
                (int(row["agent_depth"]), session_id),
            )
        if "external_id" in row:
            hw.db.execute(
                "UPDATE sessions SET external_id = %s WHERE id = %s",
                (str(row["external_id"]), session_id),
            )


def _seed_runs(hw: HandoffWorld, rows: Sequence[Mapping[str, Any]]) -> None:
    for row in rows:
        run_id = str(uuid.uuid4())
        name = str(row["name"])
        hw.runs[name] = run_id
        hw.world.normalizer.alias(run_id, name)
        child = hw.session_id(str(row["session"]))
        terminal = row.get("terminal")
        hw.db.execute(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, "
            "provider, status, prompt, pid, resume_metadata_json, terminal_id) "
            "VALUES (%s, %s, %s, %s, %s, %s, %s, %s, %s::jsonb, %s)",
            (
                run_id,
                MACHINES["local"],
                hw.session_id(str(row["parent"])),
                child,
                str(row["provider"]),
                str(row.get("status", "running")),
                "synthetic prompt",
                row.get("pid"),
                json.dumps(row["resume_metadata"]) if "resume_metadata" in row else None,
                hw.world.terminals[str(terminal)] if terminal is not None else None,
            ),
        )
        if row.get("bind_session", True):
            hw.db.execute("UPDATE sessions SET agent_run_id = %s WHERE id = %s", (run_id, child))


def _seed_tasks(hw: HandoffWorld, rows: Sequence[Mapping[str, Any]]) -> None:
    for row in rows:
        task_id = str(uuid.uuid4())
        hw.tasks[str(row["name"])] = task_id
        hw.world.normalizer.alias(task_id, str(row["name"]))
        claimant = row.get("claimed_by")
        hw.db.execute(
            "INSERT INTO tasks (id, project_id, title, claimed_by_session_id) "
            "VALUES (%s, %s, %s, %s)",
            (
                task_id,
                hw.world.project_id,
                str(row["name"]),
                hw.session_id(str(claimant)) if claimant is not None else None,
            ),
        )


def _pane_scripts(case: Mapping[str, Any]) -> dict[str, PaneScript]:
    return {
        str(name): PaneScript(
            screen=str(script.get("screen", "")),
            dead=bool(script.get("dead", False)),
            on_interrupt=dict(script.get("on_interrupt", {})),
            on_submit=dict(script.get("on_submit", {})),
            terminate_error=script.get("terminate_error"),
            present_after_terminate=bool(script.get("present_after_terminate", False)),
        )
        for name, script in case.get("panes", {}).items()
    }


def _prompt_hook(seeded: SeededWorld, context: CaseContext) -> Callable[[Any], None]:
    """What the provider's prompt-submit hook records: a new turn for the pane's session."""

    def begin(terminal: Any) -> None:
        session_id = getattr(terminal, "session_id", None)
        if session_id:
            TurnLifecycleReducer(seeded.manager).begin_turn(
                str(session_id),
                TurnEvidence(source="synthetic.prompt_hook", event_time=context.clock.now()),
            )

    return begin


@contextlib.contextmanager
def handoff_world(case: Mapping[str, Any], context: CaseContext) -> Iterator[HandoffWorld]:
    """Seed the case's rows, transcripts, runs and tasks; serve its panes."""
    _write_transcripts(context.home, case.get("transcripts", {}))
    with seeded_world(case, context) as seeded:
        world = seeded.world
        runtime = PaneRuntime(
            home=context.home,
            scripts=_pane_scripts(case),
            names={value: name for name, value in world.terminals.items()},
        )
        registry = TerminalRuntimeRegistry()
        registry.register(cast(TerminalRuntime, runtime))
        hw = HandoffWorld(
            seeded=seeded,
            runtime=runtime,
            terminal_manager=TerminalManager(world.db),
            runtime_registry=registry,
        )
        runtime.on_prompt = _prompt_hook(seeded, context)
        _seed_session_columns(hw, case.get("sessions", []))
        _seed_runs(hw, case.get("agent_runs", []))
        _seed_tasks(hw, case.get("tasks", []))
        frozen = _frozen_datetime(context.clock)
        # Each live pane was spawned on this host, so its composer starts empty.
        ledger = ComposerLedger()
        for row in case.get("terminals", []):
            if str(row.get("state", "exited")) == "live":
                ledger.record_spawn(world.terminals[str(row["name"])], HOST_EPOCH)
        # The schema is built by a subprocess, so the guard starts once it exists.
        with contextlib.ExitStack() as stack:
            guard = stack.enter_context(no_subprocess_guard())
            for module in DATETIME_MODULES:
                stack.enter_context(mock.patch.object(module, "datetime", frozen))
            bind_composer_ledger(ledger)
            stack.callback(bind_composer_ledger, None)
            yield hw
        if guard.reached:
            raise LaunchGuardViolation(f"the case reached process launches {guard.reached}")


def _segments(keys: Sequence[str]) -> list[tuple[list[str], int]]:
    """``keys`` as blocks and repeat counts: a repeated block of up to 8 keys is written once."""
    segments: list[tuple[list[str], int]] = []
    loose: list[str] = []
    index = 0
    while index < len(keys):
        best_size, best_repeat = 1, 1
        for size in range(1, _MAX_KEY_BLOCK + 1):
            block = list(keys[index : index + size])
            repeat = 1
            while list(keys[index + repeat * size : index + (repeat + 1) * size]) == block:
                repeat += 1
            if repeat > 1 and size * repeat > best_size * best_repeat:
                best_size, best_repeat = size, repeat
        if best_repeat == 1:
            loose.append(str(keys[index]))
            index += 1
            continue
        if loose:
            segments.append((loose, 1))
            loose = []
        segments.append((list(keys[index : index + best_size]), best_repeat))
        index += best_size * best_repeat
    if loose:
        segments.append((loose, 1))
    return segments


def pane_calls(hw: HandoffWorld) -> list[dict[str, Any]]:
    """The recorded pane calls with each run of keys to one pane written as blocks.

    A run becomes ``{"method": "send_key", "pane", "keys", "repeat"}`` entries, ``repeat``
    copies of ``keys`` each, since a composer drain sends one block of keys per line.
    """
    calls: list[dict[str, Any]] = []
    run: list[str] = []
    pane: str | None = None

    def flush() -> None:
        for keys, repeat in _segments(run):
            calls.append({"method": "send_key", "pane": pane, "keys": keys, "repeat": repeat})
        run.clear()

    for call in hw.runtime.calls:
        if call["method"] == "send_key" and (not run or call["pane"] == pane):
            pane = str(call["pane"])
            run.append(str(call["key"]))
            continue
        flush()
        if call["method"] == "send_key":
            pane = str(call["pane"])
            run.append(str(call["key"]))
        else:
            calls.append(dict(call))
    flush()
    return calls


def handoff_state(hw: HandoffWorld) -> dict[str, Any]:
    """Each seeded session's status, handoff variables and staged and delivered rows."""
    db = hw.db
    statuses = {
        str(row["id"]): str(row["status"]) for row in db.fetchall("SELECT id, status FROM sessions")
    }
    variables = {
        str(row["session_id"]): row["variables"]
        for row in db.fetchall("SELECT session_id, variables FROM session_variables")
    }
    staged = db.fetchall("SELECT id, session_id FROM session_handoffs")
    delivered = {
        str(row["handoff_id"]): str(row["boundary_kind"])
        for row in db.fetchall("SELECT handoff_id, boundary_kind FROM session_handoff_deliveries")
    }
    state: dict[str, Any] = {}
    for name, session_id in sorted(hw.world.sessions.items()):
        raw = variables.get(session_id)
        values: dict[str, Any] = json.loads(raw) if isinstance(raw, str) else dict(raw or {})
        rows = [row for row in staged if str(row["session_id"]) == session_id]
        state[name] = {
            "status": statuses.get(session_id, "absent"),
            "variables": {key: values[key] for key in HANDOFF_VARIABLES if key in values},
            "handoffs": {
                "staged": len(rows),
                "delivered": sorted(
                    delivered[str(row["id"])] for row in rows if str(row["id"]) in delivered
                ),
            },
        }
    return state


@dataclass
class SignalLog:
    signals: list[list[int]] = field(default_factory=list)
    probes: list[int] = field(default_factory=list)


@contextlib.contextmanager
def signal_spy() -> Iterator[SignalLog]:
    """Record ``os.kill`` and ``os.killpg`` calls; no signal reaches any process."""
    log = SignalLog()

    def record(pid: int, signal_number: int) -> None:
        if int(signal_number) == 0:
            log.probes.append(int(pid))
        else:
            log.signals.append([int(pid), int(signal_number)])
        raise ProcessLookupError(f"synthetic pid {pid} names no process")

    real_kill, real_killpg = os.kill, os.killpg
    os.kill, os.killpg = record, record
    try:
        yield log
    finally:
        os.kill, os.killpg = real_kill, real_killpg


def _bare(error: BaseException | None) -> BaseException | None:
    """A failure no ``except Exception`` handler can own; it must leave the replay."""
    if error is None or isinstance(error, Exception | asyncio.CancelledError):
        return None
    return error


async def _drain(errors: list[BaseException]) -> None:
    """Wait out every task, including ones a thread-safe submit creates on a later turn."""
    current = asyncio.current_task()
    idle_turns = 0
    while idle_turns < _DRAIN_IDLE_TURNS:
        pending = {task for task in asyncio.all_tasks() if task is not current}
        if not pending:
            idle_turns += 1
            await asyncio.sleep(0)
            continue
        idle_turns = 0
        done, _ = await asyncio.wait(pending)
        for task in done:
            if not task.cancelled() and (error := _bare(task.exception())) is not None:
                errors.append(error)


def run_replay(main: Callable[[], Awaitable[None]]) -> None:
    """Run ``main`` on a fresh loop, drain what it scheduled and surface a bare failure."""
    loop = asyncio.new_event_loop()
    errors: list[BaseException] = []

    def handler(_loop: asyncio.AbstractEventLoop, context: dict[str, Any]) -> None:
        if (error := _bare(context.get("exception"))) is not None:
            errors.append(error)

    loop.set_exception_handler(handler)

    async def body() -> None:
        try:
            await main()
        finally:
            await _drain(errors)

    try:
        loop.run_until_complete(body())
    finally:
        loop.run_until_complete(loop.shutdown_default_executor())
        loop.close()
    if errors:
        raise errors[0]
