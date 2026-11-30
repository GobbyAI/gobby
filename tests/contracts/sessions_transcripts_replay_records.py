"""Record-level replays for the sessions transcripts corpus: parse, normalize, statistics,
token events and observations.

Each replay reads the case's transcript as the full-file processing path does and records
the production answer:

- ``parsed``: the parser's records in source order.
- ``normalized``: ``normalize_transcript_records`` over those records for the CLI format.
- ``statistics``: ``compute_message_stats`` over the records the full-file path counts
  (every normalized record for AGY, the normalized messages otherwise), with the CLI format as
  the source.
- ``token_event``: ``TranscriptProcessingMixin._persist_session_token_usage`` over the
  normalized messages, on a host whose token-event store and session manager are call-log
  doubles. The host has no hub database and no application context, so the context window
  resolves from the bundled provider catalog and the default model aliases. The store's
  retention cutoff is a wall-clock value and is recorded as ``<retention_cutoff>``.
- ``observation``: ``render_transcript`` over the parsed messages with an
  ``ObservationTracker`` whose store is a call-log double; the answer is the store calls and
  the rendered groups' ids and roles.
"""

from __future__ import annotations

from collections.abc import Mapping, Sequence
from pathlib import Path
from types import SimpleNamespace
from typing import TYPE_CHECKING, Any, cast
from unittest import mock

import gobby.app_context as app_context
from gobby.sessions.message_stats import compute_message_stats
from gobby.sessions.observation_tracker import ObservationTracker
from gobby.sessions.transcript_normalization import normalize_transcript_records
from gobby.sessions.transcript_processing import TranscriptProcessingMixin
from gobby.sessions.transcript_renderer import render_transcript
from gobby.sessions.transcripts.base import ParsedMessage
from tests.contracts.sessions_transcripts_support import (
    SESSION_ID,
    TranscriptRecord,
    case_cli_format,
    parse_case,
    record_json,
)
from tests.contracts.vector_clock import frozen_clock
from tests.contracts.vector_support import CallLog

if TYPE_CHECKING:
    from gobby.storage.hub.protocol import HubDatabase
    from gobby.storage.session_models import Session
    from gobby.storage.sessions import SessionManager
    from gobby.storage.token_events import TokenEvent, TokenEventStore
    from gobby.storage.unmodeled_observations import (
        UnmodeledObservationInput,
        UnmodeledObservationStore,
    )

RETENTION_CUTOFF = "<retention_cutoff>"
# Modules whose ``utc_now`` stamps a context-usage snapshot on the token-event path.
TOKEN_EVENT_CLOCK_MODULES = ("gobby.storage.context_usage_snapshot",)
ZERO_TOTALS = {
    "input_tokens": 0,
    "output_tokens": 0,
    "cache_creation_tokens": 0,
    "cache_read_tokens": 0,
}


def _normalized(case: Mapping[str, Any]) -> list[TranscriptRecord]:
    return normalize_transcript_records(parse_case(case), case_cli_format(case))


def _messages(records: Sequence[TranscriptRecord]) -> list[ParsedMessage]:
    return [record for record in records if isinstance(record, ParsedMessage)]


def replay_parsed(case: Mapping[str, Any], home: Path) -> dict[str, Any]:
    return {"records": [record_json(record) for record in parse_case(case)]}


def replay_normalized(case: Mapping[str, Any], home: Path) -> dict[str, Any]:
    return {"records": [record_json(record) for record in _normalized(case)]}


def replay_statistics(case: Mapping[str, Any], home: Path) -> dict[str, Any]:
    source = case_cli_format(case)
    normalized = _normalized(case)
    counted: Sequence[TranscriptRecord] = normalized if source == "agy" else _messages(normalized)
    return {
        "counted_records": len(counted),
        "stats": compute_message_stats(counted, source=source),
    }


class _TokenEventStore:
    """Token-event store double: logs each call; every batched event inserts."""

    def __init__(self, calls: CallLog) -> None:
        self._calls = calls

    def delete_session_events(self, session_id: str, *, origin: str, retention_cutoff: Any) -> int:
        self._calls.record(
            "token_event_store",
            "delete_session_events",
            (session_id,),
            {"origin": origin, "retention_cutoff": RETENTION_CUTOFF},
        )
        return 0

    def get_session_totals(self, session_id: str) -> dict[str, int]:
        self._calls.record("token_event_store", "get_session_totals", (session_id,))
        return dict(ZERO_TOTALS)

    def record_batch(self, events: list[TokenEvent], *, retention_cutoff: Any) -> list[bool]:
        self._calls.record(
            "token_event_store",
            "record_batch",
            (events,),
            {"retention_cutoff": RETENTION_CUTOFF},
        )
        return [True] * len(events)


class _SessionManager:
    """Session manager double: logs the usage writes the token-event path makes."""

    def __init__(self, calls: CallLog) -> None:
        self._calls = calls

    def update_usage(self, **kwargs: Any) -> None:
        self._calls.record("session_manager", "update_usage", (), kwargs)

    def update_context_usage(self, session_id: str, snapshot: Any) -> None:
        self._calls.record("session_manager", "update_context_usage", (session_id, snapshot))


class _TokenEventHost(TranscriptProcessingMixin):
    """The processing mixin on doubles, with no hub database."""

    def __init__(self, calls: CallLog) -> None:
        self.db = cast("HubDatabase", None)
        self.token_event_store = cast("TokenEventStore", _TokenEventStore(calls))
        self.session_manager = cast("SessionManager", _SessionManager(calls))


def _token_session() -> Session:
    """A session row with no model, window, project or prior usage."""
    return cast(
        "Session",
        SimpleNamespace(
            project_id=None,
            context_window=None,
            model=None,
            usage_input_tokens=0,
            usage_output_tokens=0,
            usage_cache_creation_tokens=0,
            usage_cache_read_tokens=0,
        ),
    )


def replay_token_event(case: Mapping[str, Any], home: Path) -> dict[str, Any]:
    source = case_cli_format(case)
    messages = _messages(_normalized(case))
    transcript_path = str(case.get("fixture_path") or home / "transcript.jsonl")
    calls = CallLog()
    host = _TokenEventHost(calls)
    with (
        mock.patch.object(app_context, "_current_container", None),
        frozen_clock(utc_now_modules=TOKEN_EVENT_CLOCK_MODULES),
    ):
        payloads = host._persist_session_token_usage(
            SESSION_ID, _token_session(), messages, source, transcript_path
        )
    return {"message_count": len(messages), "payloads": payloads, "calls": calls.entries()}


class _ObservationStore:
    """Unmodeled-observation store double: logs each write."""

    def __init__(self, calls: CallLog) -> None:
        self._calls = calls

    def record(self, observation: UnmodeledObservationInput) -> None:
        self._calls.record("observation_store", "record", (observation,))

    def record_many(
        self, observations: list[UnmodeledObservationInput], *, search_trace: Any = None
    ) -> None:
        self._calls.record("observation_store", "record_many", (observations,))


def replay_observation(case: Mapping[str, Any], home: Path) -> dict[str, Any]:
    source = case_cli_format(case)
    calls = CallLog()
    tracker = ObservationTracker(cast("UnmodeledObservationStore", _ObservationStore(calls)))
    rendered = render_transcript(
        _messages(parse_case(case)),
        session_id=SESSION_ID,
        cli_name=source,
        source=source,
        observation_tracker=tracker,
    )
    return {
        "observations": calls.entries(),
        "rendered": [{"id": message.id, "role": message.role} for message in rendered],
    }
