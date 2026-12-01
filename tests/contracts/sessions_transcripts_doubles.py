"""Call-log doubles for the sessions transcripts live replays: readers, status and processor.

- ``LOCAL_MACHINE`` is the machine id every replay reports as local; ``local_machine`` patches
  the machine-ownership guard to read it.
- ``case_sessions`` builds the session rows a case declares, each a plain namespace whose
  transcript path resolves under the case home.
- ``SessionManagerDouble`` answers ``get`` from those rows and logs every other call the
  transcript reader and the message processor make; a case may make a method fail.
- ``WebsocketDouble`` and ``CommunicationsDouble`` log the processor's broadcasts and
  transcript mirror calls; the mirror double refuses the keys a case names.
- ``ObservationStoreDouble`` logs unmodeled-observation writes.
"""

from __future__ import annotations

import contextlib
from collections.abc import Iterator, Mapping
from pathlib import Path
from types import SimpleNamespace
from typing import Any
from unittest import mock

from gobby.sessions import machine_scope
from tests.contracts.sessions_transcripts_support import home_path
from tests.contracts.vector_support import CallLog, InjectedFailure

LOCAL_MACHINE = "synthetic-machine"
REMOTE_MACHINE = "synthetic-remote-machine"
# Session-manager methods the reader and the processor call besides ``get``.
SESSION_MANAGER_METHODS = (
    "update",
    "touch",
    "update_stats",
    "update_usage",
    "update_model",
    "update_context_usage",
    "revive_expired_terminal_session",
)


@contextlib.contextmanager
def local_machine() -> Iterator[None]:
    """Make the machine-ownership guard report ``LOCAL_MACHINE`` as this machine."""
    with mock.patch.object(machine_scope, "get_machine_id", lambda: LOCAL_MACHINE):
        yield


def case_sessions(home: Path, declared: Mapping[str, Mapping[str, Any]]) -> dict[str, Any]:
    """The session rows a case declares, keyed by id.

    Each entry names ``source``, an optional ``transcript`` (a case path, or ``missing`` for
    a path that does not exist), ``external_id`` and ``machine_id`` (``local`` by default,
    or ``remote``).
    """
    sessions: dict[str, Any] = {}
    for session_id, entry in declared.items():
        transcript = entry.get("transcript")
        machine = entry.get("machine_id", "local")
        sessions[session_id] = SimpleNamespace(
            id=session_id,
            source=entry.get("source"),
            transcript_path=None if transcript is None else str(home_path(home, str(transcript))),
            external_id=entry.get("external_id"),
            machine_id=LOCAL_MACHINE if machine == "local" else REMOTE_MACHINE,
        )
    return sessions


class SessionManagerDouble:
    """Session manager double: ``get`` reads the case rows; other calls are logged."""

    def __init__(self, calls: CallLog, sessions: Mapping[str, Any]) -> None:
        self._calls = calls
        self._sessions = dict(sessions)
        for method in SESSION_MANAGER_METHODS:
            setattr(self, method, calls.recorder("session_manager", method))

    def get(self, session_id: str) -> Any:
        self._calls.record("session_manager", "get", (session_id,))
        return self._sessions.get(session_id)


class WebsocketDouble:
    """Websocket server double: logs each broadcast the processor sends."""

    def __init__(self, calls: CallLog) -> None:
        self._calls = calls

    async def broadcast(self, payload: dict[str, Any]) -> None:
        self._calls.record("websocket", "broadcast", (payload,))

    async def broadcast_token_event(self, payload: dict[str, Any]) -> None:
        self._calls.record("websocket", "broadcast_token_event", (payload,))

    async def broadcast_session_usage_updated(self, payload: dict[str, Any]) -> None:
        self._calls.record("websocket", "broadcast_session_usage_updated", (payload,))


class CommunicationsDouble:
    """Communications manager double for the transcript mirror.

    ``mirror_floor`` is the attachment's mirror start offset, ``deliveries`` the message ids
    with a durable delivery row and ``refused_keys`` the mirror keys whose send fails.
    """

    def __init__(
        self,
        calls: CallLog,
        *,
        mirror_floor: int = 0,
        deliveries: tuple[str, ...] = (),
        refused_keys: tuple[str, ...] = (),
    ) -> None:
        self._calls = calls
        self._floor = mirror_floor
        self._deliveries = frozenset(deliveries)
        self._refused = frozenset(refused_keys)

    async def retry_transcript_deliveries(self, session_id: str) -> None:
        self._calls.record("communications", "retry_transcript_deliveries", (session_id,))

    def get_transcript_delivery(self, session_id: str, message_id: str) -> dict[str, str] | None:
        self._calls.record("communications", "get_transcript_delivery", (session_id, message_id))
        return {"message_id": message_id} if message_id in self._deliveries else None

    def transcript_mirror_start_offset(self, session_id: str) -> int:
        self._calls.record("communications", "transcript_mirror_start_offset", (session_id,))
        return self._floor

    async def mirror_session_message(
        self, session_id: str, message_id: str, text: str, order: dict[str, Any]
    ) -> None:
        refused = message_id in self._refused
        self._calls.record(
            "communications",
            "mirror_session_message",
            (session_id, message_id, text, order),
            outcome="failed" if refused else "ok",
        )
        if refused:
            raise InjectedFailure(f"mirror refused {message_id}")


class ObservationStoreDouble:
    """Unmodeled-observation store double: logs each write."""

    def __init__(self, calls: CallLog) -> None:
        self._calls = calls

    def record(self, observation: Any) -> None:
        self._calls.record("observation_store", "record", (observation,))

    def record_many(self, observations: list[Any], *, search_trace: Any = None) -> None:
        self._calls.record("observation_store", "record_many", (observations,))
