"""Tail-cursor replays for the sessions transcripts corpus: cursors and compact boundaries.

A cursor case runs ``scenarios``. Each scenario lays out its ``files``, opens a cursor
(``cursor``: ``tail``, ``claude``, ``codex``, ``droid`` or ``grok``) or builds an observer
(``observer``: ``interrupt`` or ``turn_settled``, for its ``source``) on its ``transcript``,
then runs ``steps`` in order: ``append``, ``truncate``, ``replace`` and ``remove`` change a
file (the transcript unless the step names a ``path``), and ``call`` invokes one cursor or
observer method. Each step records its answer or the error it raised and the cursor offset.

The lifecycle and turn-initiated interrupt operations answer one ``queries`` entry each.
Compact boundaries: ``between`` asks ``codex_compact_boundary_between`` per query; the fresh
compacted operations are cursor scenarios; ``watch`` drives the out-of-band Codex compact
watch on a clock that moves only when the watch sleeps, with the handoff continuation and
release recorded as calls. A scenario with ``entry: public`` calls the public entry; when it
schedules the watch on the running loop, the replay waits for that task before it records the
scenario. ``reconcile`` is a processor replay.
"""

from __future__ import annotations

import asyncio
import contextlib
import os
from collections.abc import Callable, Mapping
from datetime import datetime
from pathlib import Path
from types import SimpleNamespace
from typing import TYPE_CHECKING, Any, cast
from unittest import mock

from gobby.sessions import codex_compact_watch, transcript_cursor
from gobby.sessions.compact_continuation import (
    arm_compact_boundary_waiter,
    register_compact_boundary_waiter,
)
from gobby.sessions.transcript_cursor import (
    ClaudeTranscriptCursor,
    CodexRolloutCursor,
    DroidTranscriptCursor,
    GrokEventsCursor,
    TranscriptObservationError,
    TranscriptTailCursor,
    codex_compact_boundary_between,
)
from gobby.sessions.transcript_interrupt import (
    lifecycle_interrupt_from_lines,
    turn_interrupt_initiated,
)
from tests.contracts.sessions_transcripts_replay_processor import replay_reconcile
from tests.contracts.sessions_transcripts_support import SESSION_ID, home_path, write_files
from tests.contracts.vector_support import CallLog

if TYPE_CHECKING:
    from gobby.storage.hub.protocol import HubDatabase

Operation = Callable[[Mapping[str, Any], Path], dict[str, Any]]
# The compact watch hands its database only to the continuation and release doubles.
NO_DATABASE = cast("HubDatabase", None)

CURSORS: dict[str, type[TranscriptTailCursor]] = {
    "tail": TranscriptTailCursor,
    "claude": ClaudeTranscriptCursor,
    "codex": CodexRolloutCursor,
    "droid": DroidTranscriptCursor,
    "grok": GrokEventsCursor,
}
# Observer builders by scenario name, resolved on the cursor module at each call.
OBSERVERS = {"interrupt": "build_interrupt_observer", "turn_settled": "build_turn_settled_observer"}
# Cursor methods a scenario may call; observers answer ``observe`` and, for the Grok turn
# probe, ``delivery_turn_recorded``.
CURSOR_CALLS = (
    "fresh_records",
    "tail_records",
    "latest_queued_prompt",
    "latest_local_command_at",
    "turn_settled",
    "saw_fresh_interrupt",
    "saw_fresh_turn_aborted",
    "saw_fresh_turn_cancelled",
    "saw_fresh_compacted",
)


def _error(exc: Exception) -> dict[str, str]:
    return {"error": type(exc).__name__, "message": str(exc)}


def _optional_path(home: Path, relative: Any) -> str | None:
    return None if relative is None else str(home_path(home, str(relative)))


def _change_file(home: Path, default: str | None, step: Mapping[str, Any]) -> bool:
    """Apply a file-changing step; False when the step changes no file."""
    target = step.get("path", default)
    if not any(key in step for key in ("append", "truncate", "replace", "remove")):
        return False
    if target is None:
        raise ValueError(f"step {dict(step)} names no file")
    path = home_path(home, str(target))
    if "append" in step:
        with path.open("ab") as handle:
            handle.write(str(step["append"]).encode("utf-8"))
    elif "truncate" in step:
        os.truncate(path, int(step["truncate"]))
    elif "replace" in step:
        staged = path.with_name(f".{path.name}.replacement")
        staged.write_bytes(str(step["replace"]).encode("utf-8"))
        os.replace(staged, path)
    else:
        path.unlink()
    return True


def _call(target: Any, step: Mapping[str, Any]) -> Any:
    method = str(step["call"])
    if method == "observe":
        return target()
    if method == "delivery_turn_recorded":
        return target.delivery_turn_recorded()
    if method not in CURSOR_CALLS:
        raise ValueError(f"cursor scenarios cannot call {method!r}")
    kwargs = {key: step[key] for key in ("max_bytes", "required_key") if key in step}
    answer = getattr(target, method)(**kwargs)
    return list(answer) if method == "fresh_records" else answer


def _open(scenario: Mapping[str, Any], home: Path) -> Any:
    transcript = _optional_path(home, scenario.get("transcript"))
    if "observer" in scenario:
        build = getattr(transcript_cursor, OBSERVERS[str(scenario["observer"])])
        return build(scenario.get("source"), transcript, session_id=SESSION_ID)
    cursor = CURSORS[str(scenario["cursor"])]
    if cursor is GrokEventsCursor:
        return GrokEventsCursor.beside_transcript(transcript)
    return cursor.at_eof(transcript)


def _scenario(scenario: Mapping[str, Any], home: Path) -> dict[str, Any]:
    write_files(home, scenario.get("files", []))
    try:
        target = _open(scenario, home)
    except TranscriptObservationError as exc:
        return {"name": scenario["name"], "opened": _error(exc), "steps": []}
    opened: Any = "observer" if callable(target) else "cursor"
    if target is None:
        opened = None
    steps: list[dict[str, Any]] = []
    for step in scenario.get("steps", []):
        if _change_file(home, scenario.get("transcript"), step):
            steps.append({"step": step})
            continue
        try:
            answer: Any = None if target is None else _call(target, step)
        except TranscriptObservationError as exc:
            answer = _error(exc)
        offset = getattr(getattr(target, "_cursor", target), "offset", None)
        steps.append({"step": step, "answer": answer, "offset": offset})
    return {"name": scenario["name"], "opened": opened, "steps": steps}


def _scenarios(case: Mapping[str, Any], home: Path) -> dict[str, Any]:
    return {"scenarios": [_scenario(scenario, home) for scenario in case["scenarios"]]}


def _lifecycle_interrupt(case: Mapping[str, Any], home: Path) -> dict[str, Any]:
    answers = [
        {
            "query": query,
            "interrupted": lifecycle_interrupt_from_lines(query["source"], list(query["lines"])),
        }
        for query in case["queries"]
    ]
    return {"answers": answers}


def _turn_interrupt_initiated(case: Mapping[str, Any], home: Path) -> dict[str, Any]:
    write_files(home, case.get("files", []))
    answers = [
        {
            "query": query,
            "initiated": turn_interrupt_initiated(
                query["source"], _optional_path(home, query.get("transcript"))
            ),
        }
        for query in case["queries"]
    ]
    return {"answers": answers}


CURSOR_OPERATIONS: dict[str, Operation] = {
    "tail": _scenarios,
    "fresh_records": _scenarios,
    "queued_prompt": _scenarios,
    "interrupt_observer": _scenarios,
    "turn_settled_observer": _scenarios,
    "lifecycle_interrupt": _lifecycle_interrupt,
    "turn_interrupt_initiated": _turn_interrupt_initiated,
}


def replay_cursor(case: Mapping[str, Any], home: Path) -> dict[str, Any]:
    return CURSOR_OPERATIONS[str(case["operation"])](case, home)


# --------------------------------------------------------------------------- #
# Codex compact boundaries
# --------------------------------------------------------------------------- #


def _between(case: Mapping[str, Any], home: Path) -> dict[str, Any]:
    write_files(home, case.get("files", []))
    answers = [
        {
            "query": query,
            "boundary": codex_compact_boundary_between(
                _optional_path(home, query.get("transcript")),
                str(query["external_id"]),
                datetime.fromisoformat(str(query["authored_at"])),
                datetime.fromisoformat(str(query["deadline"])),
            ),
        }
        for query in case["queries"]
    ]
    return {"answers": answers}


class _ClockLoop:
    """The loop view the compact watch reads: ``time()`` follows the watch clock."""

    def __init__(self, watch: _WatchClock) -> None:
        self._watch = watch

    def time(self) -> float:
        return self._watch.elapsed


class _WatchClock:
    """A clock that moves only when the watch sleeps, running a scenario's poll actions."""

    def __init__(self, home: Path, scenario: Mapping[str, Any]) -> None:
        self.elapsed = 0.0
        self.polls = 0
        self._home = home
        self._scenario = scenario
        self.module = SimpleNamespace(
            get_running_loop=lambda: _ClockLoop(self),
            sleep=self.sleep,
            to_thread=asyncio.to_thread,
        )

    async def sleep(self, seconds: float) -> None:
        self.elapsed += float(seconds)
        self.polls += 1
        for action in self._scenario.get("poll_actions", []):
            if int(action["poll"]) != self.polls:
                continue
            if action.get("submit_wait"):
                session_id = str(self._scenario.get("session_id", SESSION_ID))
                register_compact_boundary_waiter(
                    session_id, "synthetic-attempt", "synthetic-handoff", None
                )
                arm_compact_boundary_waiter(session_id, "synthetic-attempt")
            else:
                _change_file(self._home, self._scenario.get("transcript"), action)
        await asyncio.sleep(0)


def _watch_calls(calls: CallLog) -> dict[str, Callable[..., Any]]:
    def continue_pending_handoff(db: Any, session: Any, **kwargs: Any) -> bool:
        calls.record("compact_watch", "continue_pending_handoff", (str(session.id),))
        return True

    def release_awaiting_handoff(db: Any, session_id: str) -> None:
        calls.record("compact_watch", "release_awaiting_handoff", (session_id,))

    return {
        "continue_pending_handoff": continue_pending_handoff,
        "release_awaiting_handoff": release_awaiting_handoff,
    }


async def _run_watch(scenario: Mapping[str, Any], home: Path, clock: _WatchClock) -> Any:
    session_id = str(scenario.get("session_id", SESSION_ID))
    session = SimpleNamespace(
        id=session_id, transcript_path=_optional_path(home, scenario.get("transcript"))
    )
    if scenario.get("entry") == "public":
        if scenario.get("submit_wait_first"):
            register_compact_boundary_waiter(
                session_id, "synthetic-attempt", "synthetic-handoff", None
            )
            arm_compact_boundary_waiter(session_id, "synthetic-attempt")
        scheduled = codex_compact_watch.watch_codex_out_of_band_compact(
            NO_DATABASE, session, loop=None, terminal_manager=None, terminal_runtime_registry=None
        )
        current = asyncio.current_task()
        pending = [task for task in asyncio.all_tasks() if task is not current]
        await asyncio.gather(*pending)
        return scheduled
    cursor = CodexRolloutCursor.at_eof(session.transcript_path)
    return await codex_compact_watch._watch(
        NO_DATABASE,
        session,
        cursor,
        loop=None,
        terminal_manager=None,
        terminal_runtime_registry=None,
    )


def _watch(case: Mapping[str, Any], home: Path) -> dict[str, Any]:
    answers: list[dict[str, Any]] = []
    for scenario in case["scenarios"]:
        write_files(home, scenario.get("files", []))
        calls = CallLog()
        clock = _WatchClock(home, scenario)
        with contextlib.ExitStack() as stack:
            stack.enter_context(mock.patch.object(codex_compact_watch, "asyncio", clock.module))
            for name, double in _watch_calls(calls).items():
                stack.enter_context(mock.patch.object(codex_compact_watch, name, double))
            returned = asyncio.run(_run_watch(scenario, home, clock))
        answers.append(
            {
                "name": scenario["name"],
                "returned": returned,
                "polls": clock.polls,
                "elapsed_seconds": clock.elapsed,
                "calls": calls.entries(),
            }
        )
    return {
        "watch_seconds": codex_compact_watch.CODEX_COMPACT_WATCH_SECONDS,
        "poll_seconds": codex_compact_watch.CODEX_COMPACT_WATCH_POLL_SECONDS,
        "scenarios": answers,
    }


COMPACT_OPERATIONS: dict[str, Operation] = {
    "between": _between,
    "codex_fresh_compacted": _scenarios,
    "droid_fresh_compacted": _scenarios,
    "watch": _watch,
    "reconcile": replay_reconcile,
}


def replay_compact_boundary(case: Mapping[str, Any], home: Path) -> dict[str, Any]:
    return COMPACT_OPERATIONS[str(case["operation"])](case, home)
