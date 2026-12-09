"""Record summary outcomes with the Python routes and controlled dependencies."""

from __future__ import annotations

import asyncio
import json
import time
from collections.abc import Callable, Mapping
from datetime import UTC, datetime, tzinfo
from pathlib import Path
from types import SimpleNamespace
from typing import Any, Protocol
from unittest.mock import patch

import httpx
from fastapi import APIRouter, FastAPI
from fastapi.testclient import TestClient
from psycopg.rows import dict_row
from websockets.sync.client import connect

from gobby.servers.routes.sessions.analytics import register_analytics_routes
from gobby.servers.routes.sessions.core import register_core_routes
from gobby.servers.routes.sessions.messages import register_message_routes
from gobby.sessions import machine_scope, summarize
from gobby.sessions.handoff_records import (
    build_handoff_payload,
    insert_handoff_record,
    record_handoff_delivery,
)
from gobby.sessions.transcript_reader import TranscriptReader
from gobby.sessions.transcripts.base import TranscriptReadError
from gobby.storage import token_events
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.sessions import SessionManager
from tests.contracts.pilot_replay import GroupDaemon
from tests.contracts.pilot_send import ws_connect_arguments
from tests.contracts.sessions_lifecycle_recorder import case_context
from tests.contracts.sessions_lifecycle_seed import LOCAL_MACHINE_ID

_SESSION = "58100000-0000-4000-9000-000000000010"
_UPDATE = "/api/sessions/update_summary"
_GENERATE = f"/api/sessions/{_SESSION}/generate-summary"
_SENTINEL = "synthetic transcript source unavailable"
_INVALID_SUMMARY = "Unable to generate a valid session summary"
_MARKDOWN = """# Synthetic session summary

## Goal
Record a summary from the same Python session route.

## Current State
Reviewed a synthetic transcript and recorded its observed outcome.

## Next Steps
None. The synthetic session completed successfully.
"""


async def _broadcast(*_args: Any) -> None:
    raise RuntimeError("unused broadcast boundary")


def _app(server: Any) -> FastAPI:
    app = FastAPI()
    routes = APIRouter(prefix="/api/sessions")
    register_analytics_routes(routes, server, lambda: server.session_manager, _broadcast)
    register_core_routes(routes, server, lambda: server.session_manager, _broadcast)
    register_message_routes(routes, server, lambda: server.session_manager)
    app.include_router(routes)
    return app


class _JsonResponse(Protocol):
    status_code: int

    def json(self) -> Any: ...


def _record(method: str, path: str, response: _JsonResponse, effects: list[Any]) -> dict[str, Any]:
    body = response.json()
    if "response_time_ms" in body:
        body["response_time_ms"] = "<elapsed>"
    return {
        "harness": "route_testclient",
        "provenance": "synthetic",
        "request": {"method": method, "path": path},
        "response": {"status": response.status_code, "body": body},
        "effects": list(effects),
    }


def _candidate(reason: str) -> dict[str, Any]:
    return {"status": 422, "body": {"detail": f"{_INVALID_SUMMARY}: {reason}"}}


class _TokenClock(datetime):
    @classmethod
    def now(cls, tz: tzinfo | None = None) -> _TokenClock:
        frozen = cls(2026, 1, 1, 0, 0, 1, 543_210, tzinfo=UTC)
        return frozen.replace(tzinfo=None) if tz is None else frozen.astimezone(tz)


def frozen_since_cases(daemon: GroupDaemon, path: str) -> dict[str, Any]:
    db = PostgresHubDatabase(daemon.run.url)

    async def run_db(operation: Any, *args: Any, **kwargs: Any) -> Any:
        return operation(*args, **kwargs)

    try:
        server = SimpleNamespace(session_manager=SessionManager(db), run_db=run_db)
        with (
            patch.object(token_events, "datetime", _TokenClock),
            TestClient(_app(server)) as client,
        ):
            output = {}
            for identifier, since in (("malformed", "synthetic-invalid"), ("whitespace", "  ")):
                response = client.get(path, params={"since": since})
                case = _record("GET", path, response, [])
                case["request"]["query"] = {"since": since}
                case["fixture"] = {"clock": "2026-01-01T00:00:01.543210Z"}
                output[f"token_events.since_{identifier}"] = case
            return output
    finally:
        db.close()


def messages_machine_fixture(
    daemon: GroupDaemon, path: str, *, owner: str | None, local: str | None
) -> dict[str, Any]:
    db = PostgresHubDatabase(daemon.run.url)
    try:
        manager = SessionManager(db)
        session_id = path.split("/")[3]
        session = manager.get(session_id)
        if session is None:
            raise RuntimeError("missing synthetic session for machine fault")
        ownership = SimpleNamespace(id=session.id, machine_id=owner)
        server = SimpleNamespace(
            session_manager=manager,
            transcript_reader=TranscriptReader(
                manager, archive_dir=str(daemon.run_home / "session_transcripts")
            ),
        )
        with (
            patch.object(manager, "get", return_value=ownership),
            patch.object(machine_scope, "get_machine_id", return_value=local),
            TestClient(_app(server)) as client,
        ):
            case = _record("GET", path, client.get(path), [])
            case["fixture"] = {"owner_machine": owner, "local_machine": local}
            return case
    finally:
        db.close()


class _SummaryManager:
    def __init__(self, effects: list[Any]) -> None:
        self.effects = effects
        self.session = SimpleNamespace(
            id=_SESSION,
            status="active",
            source="claude",
            machine_id=LOCAL_MACHINE_ID,
            transcript_path=None,
            summary_markdown=None,
            summary_source_context_hash=None,
        )

    def get(self, _session_id: str) -> Any:
        return self.session

    def persist_summary_state(self, _session_id: str, **fields: Any) -> Any:
        self.session.summary_markdown = fields["summary_markdown"]
        self.effects.append({"effect": "persist_summary", "markdown": fields["summary_markdown"]})
        return self.session

    def reset_transcript_processing_failures(self, _session_id: str, **_fields: Any) -> None:
        self.effects.append({"effect": "reset_transcript_processing_failures"})


class _Model:
    def __init__(self, effects: list[Any], *, fail: bool = False) -> None:
        self.effects = effects
        self.fail = fail
        self.entered = asyncio.Event()
        self.release = asyncio.Event()

    async def call_feature(self, _config: Any, _prompt: str, **_options: Any) -> str:
        self.effects.append({"effect": "model_call"})
        self.entered.set()
        if self.fail:
            raise RuntimeError("synthetic model unavailable")
        await self.release.wait()
        return _MARKDOWN


async def _source(*_args: Any, **_kwargs: Any) -> Any:
    return SimpleNamespace(
        turns=[],
        handoff_ctx=SimpleNamespace(
            active_gobby_task=None, files_modified=[], git_commits=[], initial_goal="Synthetic goal"
        ),
        source_hash="1" * 64,
        summary_context={"subject": "Synthetic session"},
        prompt_template="Generate a summary for {subject}.\n\n## Current State\n\n## Next Steps\n",
    )


async def _source_failure(*_args: Any, **_kwargs: Any) -> Any:
    raise TranscriptReadError(Path("synthetic-unavailable.jsonl"), 36)


async def _unsupported_source(*_args: Any, **_kwargs: Any) -> Any:
    raise ValueError(f"Unsupported transcript source: {_SENTINEL}")


async def _internal_error(*_args: Any, **_kwargs: Any) -> Any:
    raise RuntimeError("synthetic summary internal error")


async def _concurrent_join() -> dict[str, Any]:
    effects: list[Any] = []
    manager = _SummaryManager(effects)
    model = _Model(effects)
    server = SimpleNamespace(
        session_manager=manager,
        llm_service=model,
        config=SimpleNamespace(session_summary=object()),
    )
    app = _app(server)
    second_entered = asyncio.Event()
    real_generate = summarize.generate_session_summaries
    entrants = 0

    async def observe_join(*args: Any, **kwargs: Any) -> Any:
        nonlocal entrants
        entrants += 1
        if entrants == 2:
            second_entered.set()
        return await real_generate(*args, **kwargs)

    with (
        patch.object(summarize, "build_summary_source_context", _source),
        patch.object(summarize, "generate_session_summaries", observe_join),
    ):
        async with (
            asyncio.timeout(10),
            httpx.AsyncClient(
                transport=httpx.ASGITransport(app=app), base_url="http://isolated"
            ) as client,
            asyncio.TaskGroup() as requests,
        ):
            first = requests.create_task(client.post(_GENERATE))
            await model.entered.wait()
            second = requests.create_task(client.post(_GENERATE))
            await second_entered.wait()
            model.release.set()
    assert first.result().status_code == second.result().status_code == 200
    assert effects.count({"effect": "model_call"}) == 1
    record = _record("POST", _GENERATE, first.result(), effects)
    record["second_response"] = _record("POST", _GENERATE, second.result(), [])["response"]
    return record


def summary_fault_cases() -> dict[str, Any]:
    server = SimpleNamespace(session_manager=None, llm_service=None, transcript_reader=None)
    with TestClient(_app(server)) as client:
        output = {
            "messages.no_reader": _record(
                "GET",
                f"/api/sessions/{_SESSION}/messages",
                client.get(f"/api/sessions/{_SESSION}/messages"),
                [],
            ),
            "update_summary.no_service": _record(
                "POST", _UPDATE, client.post(_UPDATE, json={}), []
            ),
            "generate_summary.no_service": _record("POST", _GENERATE, client.post(_GENERATE), []),
        }
    for identifier, boundary in (
        ("provider_failure", _source),
        ("source_exception", _source_failure),
        ("route_source_exception", _unsupported_source),
        ("internal_error", _internal_error),
    ):
        effects: list[Any] = []
        server.session_manager = _SummaryManager(effects)
        server.llm_service = _Model(effects, fail=True)
        server.config = SimpleNamespace(session_summary=object())
        with (
            patch.object(summarize, "build_summary_source_context", boundary),
            case_context(),
            TestClient(_app(server)) as client,
        ):
            response = client.post(_GENERATE)
        record = _record("POST", _GENERATE, response, effects)
        if identifier == "provider_failure":
            assert effects == [{"effect": "model_call"}]
        if identifier != "internal_error":
            reason = (
                "provider error" if identifier == "provider_failure" else "transcript unavailable"
            )
            record["candidate_response"] = _candidate(reason)
        output[f"generate_summary.{identifier}"] = record
    with case_context():
        output["generate_summary.concurrent_join"] = asyncio.run(_concurrent_join())
    return output


def _summary_state(daemon: GroupDaemon, session_id: str) -> dict[str, Any]:
    with daemon.run.connect() as connection, connection.cursor(row_factory=dict_row) as cursor:
        result = cursor.execute(
            """
            SELECT summary_path, summary_markdown, summary_generation_mode,
                summary_source_context_hash, summary_generated_at IS NOT NULL AS has_generated_at
            FROM sessions WHERE id = %s
            """,
            (session_id,),
        ).fetchone()
    if result is None:
        raise RuntimeError("missing synthetic session")
    return dict(result)


def record_summary_success(daemon: GroupDaemon, case: Mapping[str, Any]) -> dict[str, Any]:
    from tests.contracts.sessions_3b_public import _request

    session_id = case["request"]["body"]["session_id"]
    with daemon.run.connect() as connection:
        connection.execute(
            """
            UPDATE sessions SET summary_markdown = %s, summary_generation_mode = 'agent_authored',
                summary_source_context_hash = %s, summary_generated_at = '2026-01-01T00:00:00Z'
            WHERE id = %s
            """,
            (_MARKDOWN, "2" * 64, session_id),
        )
    before = _summary_state(daemon, session_id)
    verbatim = "synthetic/../archive/summary file?.md"
    updated = _update_with_notifications(daemon, session_id, verbatim)
    missing = _update_with_notifications(daemon, _SESSION, verbatim)
    after = _summary_state(daemon, session_id)
    state_record = {**updated, "effects": [{"before": before, "after": after}]}

    db = PostgresHubDatabase(daemon.run.url)
    try:
        payload = build_handoff_payload(
            current_state="The synthetic session completed its work.",
            next_steps=["Archive the delivered handoff."],
            key_decisions=["Reuse the previously recorded checkpoint."],
        )
        with db.transaction() as connection:
            handoff_id, _ = insert_handoff_record(connection, session_id, payload)
        record_handoff_delivery(
            db,
            handoff_id=handoff_id,
            attempt_id="1" * 32,
            boundary_kind="clear",
            continuation_session_id=session_id,
        )
        db.execute("UPDATE sessions SET status = 'expired' WHERE id = %s", (session_id,))
    finally:
        db.close()
    generated = _request(daemon, "POST", f"/api/sessions/{session_id}/generate-summary")
    generated["fixture"] = {
        "session_status": "expired",
        "delivered_handoff": {
            "id": handoff_id,
            "attempt_id": "1" * 32,
            "boundary_kind": "clear",
            "continuation_session_id": session_id,
            "current_state": payload.current_state,
            "next_steps": payload.next_steps,
            "key_decisions": payload.key_decisions,
            "content_sha256": payload.content_sha256,
        },
        "source_hash_domain": "session-handoff-summary-v1",
    }
    generated["effects"] = [{"before": after, "after": _summary_state(daemon, session_id)}]
    return {
        "update_summary.preserve_markdown_and_provenance": state_record,
        "update_summary.verbatim_path": state_record,
        "update_summary.notify_after_commit": updated,
        "update_summary.missing_row_no_notification": missing,
        "generate_summary.no_body": generated,
    }


def _update_with_notifications(
    daemon: GroupDaemon, session_id: str, summary_path: str
) -> dict[str, Any]:
    from tests.contracts.sessions_3b_public import _request

    record, effects = observe_summary_notifications(
        daemon,
        session_id,
        lambda: _request(
            daemon, "POST", _UPDATE, body={"session_id": session_id, "summary_path": summary_path}
        ),
    )
    if record["response"]["status"] == 200:
        record["response"]["body"]["session"]["updated_at"] = "<update_time>"
        assert len(effects) == 1 and effects[0]["committed"]["summary_path"] == summary_path
    else:
        assert not effects
    record["effects"] = effects
    return record


def observe_summary_notifications(
    daemon: GroupDaemon, session_id: str, send: Callable[[], dict[str, Any]]
) -> tuple[dict[str, Any], list[dict[str, Any]]]:
    uri, options = ws_connect_arguments(daemon.daemon.ws_port)
    effects: list[dict[str, Any]] = []
    with connect(uri, additional_headers=daemon.daemon.operator_headers(), **options) as stream:
        stream.send(json.dumps({"type": "subscribe", "events": ["session_event"]}))
        deadline = time.monotonic() + 5
        while (timeout := deadline - time.monotonic()) > 0:
            acknowledgement = json.loads(stream.recv(timeout=timeout))
            if acknowledgement == {"type": "subscribe_success", "events": ["session_event"]}:
                break
        else:
            raise RuntimeError("summary notification WebSocket did not confirm its subscription")
        record = send()
        deadline = time.monotonic() + (3 if record["response"]["status"] == 200 else 1)
        while (timeout := deadline - time.monotonic()) > 0:
            try:
                frame = json.loads(stream.recv(timeout=timeout))
            except TimeoutError:
                break
            if frame.get("event") == "session_updated" and frame.get("session_id") == session_id:
                frame["timestamp"] = "<event_time>"
                effects.append(
                    {"notification": frame, "committed": _summary_state(daemon, session_id)}
                )
    return record, effects
