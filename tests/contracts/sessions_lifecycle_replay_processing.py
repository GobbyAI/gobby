"""Transcript-processing replays for the sessions lifecycle corpus.

- ``pending``: ``SessionManager.get_pending_transcript_sessions`` over seeded rows, one call
  per ``queries`` entry (``limit``, and ``after: "previous"`` for the cursor after the last
  row of the previous page); ``expect`` holds each page's session names.
- ``cycle``: ``TranscriptProcessingMixin._process_pending_transcripts`` on a lifecycle manager
  whose session manager is a call-log double. ``pages`` scripts what each pending-page call
  returns; each ``sessions`` entry scripts its stats pass (``stats``), its re-read
  (``current``), its artifact result (``artifacts``), whether the processed mark lands
  (``marked``) and whether its transcript file exists (``transcript``). ``cursor`` names the
  session the processing cursor starts after. ``expect`` holds the processed count, the
  collaborator calls in order and the cursor the cycle leaves.
- ``loop``: ``_process_loop`` for ``iterations`` passes with the processing cycle doubled;
  ``failing_iterations`` raise, and the loop records that it goes on.
"""

from __future__ import annotations

from collections.abc import Mapping
from datetime import timedelta
from types import SimpleNamespace
from typing import TYPE_CHECKING, Any, cast
from unittest import mock

import gobby.sessions.transcript_processing as processing_module
from gobby.config.sessions import SessionSummaryConfig
from tests.contracts.sessions_lifecycle_support import (
    CaseContext,
    Marker,
    Replay,
    daemon_config,
    describe,
    lifecycle_manager,
    run,
    seeded_world,
)
from tests.contracts.vector_clock import FIXED_INSTANT
from tests.contracts.vector_support import CallLog, IdNormalizer, InjectedFailure

if TYPE_CHECKING:
    from gobby.storage.sessions import SessionManager

SESSION_ID_PREFIX = "5e55a11f-0000-4000-9000-"
TRANSCRIPT_DIR = "transcripts"


def replay_pending(case: Mapping[str, Any], context: CaseContext) -> dict[str, Any]:
    with seeded_world(case, context) as seeded:
        pages: list[list[str]] = []
        previous: Any = None
        for query in case.get("queries", []):
            after = None
            if query.get("after") == "previous" and previous:
                after = (previous[-1].created_at, previous[-1].id)
            page = seeded.manager.get_pending_transcript_sessions(
                limit=int(query["limit"]), after=after
            )
            pages.append([seeded.world.session_name(session.id) for session in page])
            previous = page or previous
        return {"pages": pages}


def _session_ids(case: Mapping[str, Any], normalizer: IdNormalizer) -> dict[str, str]:
    ids: dict[str, str] = {}
    for index, entry in enumerate(case.get("sessions", []), start=1):
        session_id = f"{SESSION_ID_PREFIX}{index:012d}"
        ids[str(entry["name"])] = session_id
        normalizer.alias(session_id, str(entry["name"]))
    return ids


def _sessions(case: Mapping[str, Any], context: CaseContext, ids: Mapping[str, str]) -> Any:
    sessions: dict[str, SimpleNamespace] = {}
    for index, entry in enumerate(case.get("sessions", []), start=1):
        name = str(entry["name"])
        path = context.home / TRANSCRIPT_DIR / f"{name}.jsonl"
        if entry.get("transcript", True):
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text("{}\n")
        sessions[name] = SimpleNamespace(
            id=ids[name],
            external_id=name,
            transcript_path=str(path),
            created_at=FIXED_INSTANT + timedelta(minutes=index),
        )
    return sessions


class _ProcessingManagerDouble:
    """The session manager calls one processing cycle makes, logged and scripted."""

    def __init__(
        self,
        log: CallLog,
        case: Mapping[str, Any],
        sessions: Mapping[str, SimpleNamespace],
    ) -> None:
        self._log = log
        self._pages = [[sessions[name] for name in page] for page in case.get("pages", [])]
        self._entries = {str(entry["name"]): entry for entry in case.get("sessions", [])}
        self._names = {session.id: name for name, session in sessions.items()}
        self._sessions = sessions

    def get_pending_transcript_sessions(self, **kwargs: Any) -> list[SimpleNamespace]:
        self._log.record("session_manager", "get_pending_transcript_sessions", (), describe(kwargs))
        return self._pages.pop(0) if self._pages else []

    def get(self, session_id: str) -> SimpleNamespace | None:
        self._log.record("session_manager", "get", (session_id,))
        current = self._entries[self._names[session_id]].get("current")
        if current is None:
            return None
        session = self._sessions[self._names[session_id]]
        return SimpleNamespace(id=session.id, **current)

    def mark_transcript_processed(self, session_id: str, **kwargs: Any) -> Any:
        self._log.record(
            "session_manager", "mark_transcript_processed", (session_id,), describe(kwargs)
        )
        marked = self._entries[self._names[session_id]].get("marked", True)
        return self._sessions[self._names[session_id]] if marked else None

    def record_transcript_processing_failure(self, session_id: str, **kwargs: Any) -> None:
        self._log.record(
            "session_manager",
            "record_transcript_processing_failure",
            (session_id,),
            describe(kwargs),
        )


def replay_processing_cycle(case: Mapping[str, Any], context: CaseContext) -> dict[str, Any]:
    config = daemon_config(case)
    normalizer = IdNormalizer()
    ids = _session_ids(case, normalizer)
    sessions = _sessions(case, context, ids)
    entries = {str(entry["name"]): entry for entry in case.get("sessions", [])}
    names = {session.id: name for name, session in sessions.items()}
    log = CallLog()
    manager = lifecycle_manager(Marker("<unused database>"), config)
    manager.session_manager = cast("SessionManager", _ProcessingManagerDouble(log, case, sessions))
    cursor = case.get("cursor")
    if cursor is not None:
        start = sessions[str(cursor)]
        manager._transcript_processing_cursor = (start.created_at, start.id)

    async def stats(session_id: str, transcript_path: str | None) -> None:
        failing = entries[names[session_id]].get("stats") == "raise"
        log.record(
            "lifecycle",
            "_process_session_transcript",
            (session_id, transcript_path),
            outcome="failed" if failing else "ok",
        )
        if failing:
            raise InjectedFailure("synthetic stats failure")

    async def artifacts(
        session_id: str,
        session_summary_config: SessionSummaryConfig,
        *,
        allow_llm: bool = True,
        archive_dir: str | None = None,
    ) -> dict[str, Any]:
        result = entries[names[session_id]].get("artifacts", {"success": True})
        failing = result == "raise"
        log.record(
            "lifecycle",
            "_generate_artifacts_if_needed",
            (session_id, "<session_summary config>"),
            {"allow_llm": allow_llm, "archive_dir": archive_dir},
            outcome="failed" if failing else "ok",
        )
        if failing:
            raise InjectedFailure("synthetic artifact failure")
        return dict(result)

    def backup(*args: Any) -> None:
        log.record("transcript_processing", "backup_transcript", describe(args))

    with (
        mock.patch.multiple(
            manager,
            _process_session_transcript=stats,
            _generate_artifacts_if_needed=artifacts,
        ),
        mock.patch.object(processing_module, "backup_transcript", backup),
    ):
        processed = run(manager._process_pending_transcripts(config))
    answer = {
        "processed": processed,
        "calls": log.entries(),
        "cursor": describe(manager._transcript_processing_cursor),
    }
    return dict(normalizer.normalize(answer))


def replay_processing_loop(case: Mapping[str, Any], context: CaseContext) -> dict[str, Any]:
    config = daemon_config(case)
    iterations = int(case.get("iterations", 1))
    failing = {int(item) for item in case.get("failing_iterations", [])}
    log = CallLog()
    manager = lifecycle_manager(Marker("<unused database>"), config)

    async def cycle(active: Any) -> int:
        iteration = 1 + sum(
            entry["method"] == "_process_pending_transcripts" for entry in log.entries()
        )
        if iteration >= iterations:
            manager._running = False
        outcome = "failed" if iteration in failing else "ok"
        log.record(
            "lifecycle",
            "_process_pending_transcripts",
            describe([active], {id(config): "<active config>"}),
            outcome=outcome,
        )
        if iteration in failing:
            raise InjectedFailure("synthetic processing failure")
        return 0

    manager._running = True
    with mock.patch.object(manager, "_process_pending_transcripts", cycle):
        run(manager._process_loop())
    return {"calls": log.entries(), "sleeps": list(context.clock.sleeps)}


PROCESSING_REPLAYS: dict[tuple[str, str], Replay] = {
    ("processing", "pending"): replay_pending,
    ("processing", "cycle"): replay_processing_cycle,
    ("processing", "loop"): replay_processing_loop,
}
