"""Live message processor replays for the sessions transcripts corpus.

A processor case runs ``steps`` against one ``SessionMessageProcessor`` on call-log doubles:
the websocket server, a session manager answering the case's ``sessions`` rows (omitted when
the case sets ``session_manager`` false), an optional communications manager (the case's
``communications`` entry) and an unmodeled-observation store. The processor has no hub
database; a case that would reach one is a case defect. The turn lifecycle reducer the
interrupt reduction builds is a call-log double (turn lifecycle vectors live in their own
family), and the transcript-order hold the mirror makes on a failed block is a call-log
double (the communications ledger is recorded elsewhere).

Steps, each recorded with its answer and the processor's state for the session afterwards:
``register`` (a case path and ``source``), ``unregister``, ``process`` (one bounded pass,
``at_eof`` optional), ``flush``, ``complete_turn`` (``expected_final_text`` optional),
``reconcile``, ``stop``, ``new_processor`` (a fresh processor on the same doubles),
``mirror`` (``_mirror_text_blocks``), ``broadcast`` (``_broadcast_rendered_session_message``)
and ``set_mirror`` (the mirror floor and eligible ids and lines), plus the file steps
``append``, ``truncate``, ``replace`` and ``remove``. The event loop's clock and the lifecycle
module's sleep read one frozen clock, so a turn-completion wait records its sleeps instead of
waiting. Device, inode and mtime values are recorded only as present.
"""

from __future__ import annotations

import asyncio
import os
from collections.abc import Mapping
from pathlib import Path
from types import SimpleNamespace
from typing import TYPE_CHECKING, Any, cast
from unittest import mock

from gobby.communications import transcript_order
from gobby.sessions import processor_transcripts
from gobby.sessions.processor import SessionMessageProcessor
from tests.contracts.sessions_transcripts_doubles import (
    CommunicationsDouble,
    ObservationStoreDouble,
    SessionManagerDouble,
    WebsocketDouble,
    case_sessions,
)
from tests.contracts.sessions_transcripts_support import (
    SESSION_ID,
    home_path,
    redact,
    to_json,
    write_files,
)
from tests.contracts.vector_clock import FrozenClock, frozen_clock
from tests.contracts.vector_support import CallLog, InjectedFailure

if TYPE_CHECKING:
    from gobby.communications.manager import CommunicationsManager
    from gobby.sessions.processor_types import WebSocketServer
    from gobby.storage.hub.protocol import HubDatabase
    from gobby.storage.sessions import SessionManager
    from gobby.storage.unmodeled_observations import UnmodeledObservationStore

LIFECYCLE_MODULE = "gobby.sessions.processor_lifecycle"
# A turn-evidence timestamp defaults to the wall clock when the dataclass is built.
REDACTED = ("event_time",)
FILE_STEPS = ("append", "truncate", "replace", "remove")
# A ``register`` step naming this registers the case's provider fixture in place.
FIXTURE_TRANSCRIPT = "<fixture>"


class HubDatabaseReachedError(BaseException):
    """Raised when a processor replay reaches the hub database it does not have.

    It derives from ``BaseException`` so no ``except Exception`` handler in the processor can
    turn a case defect into a recorded answer.
    """


class _NoHubDatabase:
    """The processor's database: any use is a case defect."""

    def __getattr__(self, name: str) -> Any:
        raise HubDatabaseReachedError(f"a processor replay reached the hub database ({name})")


def _turn_lifecycle_double(calls: CallLog) -> type:
    """A turn lifecycle reducer double class logging into ``calls``."""

    class TurnLifecycleDouble:
        """The current turn is generation 3 of a synthetic provider turn key."""

        def __init__(self, session_manager: Any) -> None:
            self._calls = calls

        def get(self, session_id: str) -> Any:
            self._calls.record("turn_lifecycle", "get", (session_id,))
            return SimpleNamespace(generation=3, provider_turn_key="synthetic-turn")

        def end_turn(self, session_id: str, disposition: str, evidence: Any) -> None:
            self._calls.record("turn_lifecycle", "end_turn", (session_id, disposition, evidence))

    return TurnLifecycleDouble


class _Harness:
    """One case's doubles and the processor they back."""

    def __init__(self, case: Mapping[str, Any], home: Path, calls: CallLog) -> None:
        self.case = case
        self.home = home
        self.calls = calls
        self.websocket = WebsocketDouble(calls)
        sessions = case_sessions(home, case.get("sessions", {}))
        self.session_manager = SessionManagerDouble(calls, sessions)
        comms = case.get("communications")
        self.communications = (
            None
            if comms is None
            else CommunicationsDouble(
                calls,
                mirror_floor=int(comms.get("mirror_floor", 0)),
                deliveries=tuple(comms.get("deliveries", ())),
                refused_keys=tuple(comms.get("refused_keys", ())),
            )
        )
        for collaborator, method, message in case.get("failures", []):
            calls.fail(collaborator, method, message)
        self.processor = self.new_processor(bool(case.get("session_manager", True)))

    def new_processor(self, with_session_manager: bool) -> SessionMessageProcessor:
        processor = SessionMessageProcessor(
            cast("HubDatabase", _NoHubDatabase()),
            websocket_server=cast("WebSocketServer", self.websocket),
            session_manager=(
                cast("SessionManager", self.session_manager) if with_session_manager else None
            ),
            communications_manager=cast("CommunicationsManager | None", self.communications),
        )
        processor._observation_store = cast(
            "UnmodeledObservationStore", ObservationStoreDouble(self.calls)
        )
        return processor


def _state(processor: SessionMessageProcessor, session_id: str) -> dict[str, Any]:
    render = processor._render_states.get(session_id)
    current = render.current_message if render is not None else None
    return {
        "registered_path": processor._active_sessions.get(session_id),
        "source": processor._session_sources.get(session_id),
        "has_parser": session_id in processor._parsers,
        "has_index_appender": session_id in processor._index_appenders,
        "file_state_recorded": session_id in processor._transcript_file_state,
        "byte_offset": processor._byte_offsets.get(session_id),
        "message_index": processor._message_indices.get(session_id),
        "stats": processor._stats.get(session_id),
        "stats_hydration_skipped": session_id in processor._stats_hydration_skipped,
        "current_group": None if current is None else current.id,
        "restored_render": session_id in processor._restored_render_sessions,
        "mirror_start_offset": processor._mirror_start_offsets.get(session_id),
        "mirror_eligible_ids": sorted(processor._mirror_eligible_ids.get(session_id, set())),
        "mirror_eligible_lines": sorted(processor._mirror_eligible_lines.get(session_id, set())),
        "pending_turn_completion": session_id in processor._pending_turn_completions,
        "quota_caught_up": session_id in processor._quota_caught_up,
        "stopped": processor._stopped,
    }


def _change_file(home: Path, step: Mapping[str, Any]) -> None:
    path = home_path(home, str(step["path"]))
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


def _set_mirror(
    processor: SessionMessageProcessor, session_id: str, spec: Mapping[str, Any]
) -> None:
    if spec.get("start_offset") is None:
        processor._mirror_start_offsets.pop(session_id, None)
    else:
        processor._mirror_start_offsets[session_id] = int(spec["start_offset"])
    processor._mirror_eligible_ids[session_id] = set(spec.get("eligible_ids", ()))
    processor._mirror_eligible_lines[session_id] = set(spec.get("eligible_lines", ()))


async def _step(harness: _Harness, step: Mapping[str, Any], session_id: str) -> Any:
    processor = harness.processor
    path = processor._active_sessions.get(session_id, "")
    if "register" in step:
        fixture = harness.case.get("fixture_path")
        target = (
            Path(str(fixture))
            if step["register"] == FIXTURE_TRANSCRIPT and fixture is not None
            else home_path(harness.home, str(step["register"]))
        )
        processor.register_session(
            session_id, str(target), source=str(step.get("source", "claude"))
        )
        return None
    if "fail" in step:
        collaborator, method, message = step["fail"]
        harness.calls.fail(str(collaborator), str(method), str(message))
        return None
    if "unregister" in step:
        processor.unregister_session(session_id)
        return None
    if "process" in step:
        return await processor._process_session(
            session_id, path, at_eof=bool(step["process"].get("at_eof", False))
        )
    if "flush" in step:
        return await processor.flush_session(session_id)
    if "complete_turn" in step:
        expected = step["complete_turn"].get("expected_final_text")
        return await processor.complete_turn(session_id, expected)
    if "reconcile" in step:
        return await processor.reconcile_codex_transcript(session_id)
    if "stop" in step:
        await processor.stop()
        return None
    if "new_processor" in step:
        harness.processor = harness.new_processor(
            bool(step["new_processor"].get("session_manager", True))
        )
        return None
    if "mirror" in step:
        spec = step["mirror"]
        await processor._mirror_text_blocks(
            session_id, str(spec["message_id"]), list(spec["texts"])
        )
        return None
    if "broadcast" in step:
        spec = step["broadcast"]
        await processor._broadcast_rendered_session_message(
            session_id, dict(spec["rendered"]), complete=bool(spec["complete"])
        )
        return None
    if "set_mirror" in step:
        _set_mirror(processor, session_id, step["set_mirror"])
        return None
    raise ValueError(f"unknown processor step {dict(step)}")


async def _run_steps(harness: _Harness, clock: FrozenClock) -> list[dict[str, Any]]:
    with mock.patch.object(asyncio.get_running_loop(), "time", clock.monotonic):
        return await _record_steps(harness, clock)


async def _record_steps(harness: _Harness, clock: FrozenClock) -> list[dict[str, Any]]:
    recorded: list[dict[str, Any]] = []
    for step in harness.case["steps"]:
        session_id = str(step.get("session_id", SESSION_ID))
        if any(key in step for key in FILE_STEPS):
            _change_file(harness.home, step)
            recorded.append({"step": step})
            continue
        sleeps_before = len(clock.sleeps)
        calls_before = len(harness.calls.entries())
        try:
            answer = await _step(harness, step, session_id)
        except InjectedFailure as exc:
            answer = {"error": type(exc).__name__, "message": str(exc)}
        entry: dict[str, Any] = {
            "step": step,
            "answer": to_json(answer),
            "calls": harness.calls.entries()[calls_before:],
            "state": _state(harness.processor, session_id),
        }
        if len(clock.sleeps) > sleeps_before:
            entry["sleeps"] = {
                "count": len(clock.sleeps) - sleeps_before,
                "seconds": round(sum(clock.sleeps[sleeps_before:]), 6),
            }
        recorded.append(entry)
    return recorded


def _hold_double(calls: CallLog, refused: frozenset[str]) -> Any:
    async def hold(
        manager: Any, session_id: str, message_id: str, content: str, metadata: dict[str, Any]
    ) -> None:
        failed = message_id in refused
        calls.record(
            "transcript_order",
            "hold_transcript_message",
            (session_id, message_id, content, metadata),
            outcome="failed" if failed else "ok",
        )
        if failed:
            raise InjectedFailure(f"hold refused {message_id}")

    return hold


def replay_processor(case: Mapping[str, Any], home: Path) -> dict[str, Any]:
    write_files(home, case.get("files", []))
    calls = CallLog()
    harness = _Harness(case, home, calls)
    refused_holds = frozenset(case.get("refused_holds", ()))
    loop = asyncio.new_event_loop()
    try:
        hold = _hold_double(calls, refused_holds)
        reducer = _turn_lifecycle_double(calls)
        with (
            frozen_clock(sleep_modules=(LIFECYCLE_MODULE,)) as clock,
            mock.patch.object(processor_transcripts, "TurnLifecycleReducer", reducer),
            mock.patch.object(transcript_order, "hold_transcript_message", hold),
        ):
            steps = loop.run_until_complete(_run_steps(harness, clock))
    finally:
        loop.run_until_complete(loop.shutdown_default_executor())
        loop.close()
    answer: dict[str, Any] = redact(to_json({"steps": steps}), REDACTED)
    return answer


def replay_reconcile(case: Mapping[str, Any], home: Path) -> dict[str, Any]:
    """Codex reconcile: a processor case whose steps call ``reconcile``."""
    return replay_processor(case, home)
