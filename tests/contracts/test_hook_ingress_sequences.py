"""Replay hook ingress captures against the isolated Python route."""

from __future__ import annotations

import contextlib
import hashlib
import json
import re
import threading
import time
from collections.abc import Iterator, Mapping, Sequence
from datetime import UTC, datetime, timedelta
from functools import partial
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from types import SimpleNamespace
from typing import Any, cast
from unittest.mock import AsyncMock, MagicMock, patch

import pytest
from fastapi.testclient import TestClient
from httpx2 import Response

from gobby.hooks.agent_run_ingress import AgentRunIngressRetryableError
from gobby.hooks.envelope_dedupe import (
    ENVELOPE_ID_HEADER,
    bump_stop_replay_epoch,
    claim_envelope_processing,
    envelope_terminal_response,
    mark_envelope_processed,
)
from gobby.hooks.health_gate import DaemonNotReadyError
from gobby.hooks.hook_manager import HookManager
from gobby.hooks.receipt_redelivery import DELIVERY_RECEIPT_FIELD
from gobby.hooks.startup_claim_preflight import StartupClaimPreflightTimeout
from gobby.hooks.webhooks import WebhookDispatcher
from gobby.servers.routes.mcp import hooks as hooks_route
from gobby.storage.hook_receipts import get_receipt
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.sessions import SessionManager
from gobby.utils.machine_id import get_machine_id
from gobby.workflows.hooks import WorkflowHookHandler
from gobby.workflows.state_manager import SessionVariableManager
from tests.contracts.pipeline_recorder import (
    MACHINE_ID,
    _build_manager,
    _CallLog,
    _checkout,
    _fill,
    _patched_harness,
    _seed_identity,
)
from tests.contracts.rules_recorder import _hub_database, _seed_rules
from tests.servers.conftest import create_http_server

pytestmark = pytest.mark.unit
CORPUS = Path(__file__).with_name("hooks")
KINDS = frozenset(
    {
        "execute_markers",
        "retry_classes",
        "corrected_outcomes",
        "rule_outcomes",
        "rule_pass_failures",
        "delivery_receipts",
        "webhook_blocking",
        "materialization_passes",
    }
)
SESSION_ID = "3f2b1c0d-9e8f-4a7b-8c6d-5e4f3a2b1c0d"
CODEX_SESSION_ID = "019a8c2e-4b5d-7e6f-8a9b-0c1d2e3f4a5b"
REMOTE_MACHINE_ID = "c3d4e5f6-0718-4293-a4b5-c6d7e8f90a1b"
SCRUBBED_RECEIPT = "<receipt>"
# The platform session id is minted per run; the session reference before it is stable.
# The recorder harness swaps in a mock transport; webhook rows here reach a loopback listener.
REAL_NEW_CLIENT = WebhookDispatcher._new_client
PLATFORM_SESSION = re.compile(r"(Gobby Session ID: \S+ \()[0-9a-f-]{36}(\))")


def _read_case(path: Path) -> dict[str, Any]:
    case: dict[str, Any] = json.loads(path.read_text(encoding="utf-8"))
    if case["kind"] not in KINDS:
        raise ValueError(f"Unknown hook ingress case kind: {case['kind']}")
    return case


def _read_manifest(root: Path) -> dict[str, dict[str, Any]]:
    manifest = json.loads((root / "manifest.json").read_text(encoding="utf-8"))
    cases = (_read_case(root / name) for name in manifest["cases"])
    return {case["kind"]: case["rows"] for case in cases}


def test_manifest_rejects_unknown_case_kind(tmp_path: Path) -> None:
    (tmp_path / "manifest.json").write_text('{"cases": ["unknown.json"]}', encoding="utf-8")
    (tmp_path / "unknown.json").write_text('{"kind": "unknown"}', encoding="utf-8")
    with pytest.raises(ValueError, match="Unknown hook ingress case kind: unknown"):
        _read_manifest(tmp_path)


def test_manifest_lists_every_kind_once() -> None:
    manifest = json.loads((CORPUS / "manifest.json").read_text(encoding="utf-8"))
    kinds = [_read_case(CORPUS / name)["kind"] for name in manifest["cases"]]
    assert sorted(kinds) == sorted(KINDS)


def test_retired_rows_cite_ruling_44() -> None:
    """The rows ruling 44 retired are listed by corpus file and row id."""
    retired = json.loads((CORPUS / "retired_rows.json").read_text(encoding="utf-8"))
    assert retired["ruling"] == "docs/port/rulings.md ruling 44"
    assert retired["rows"]
    for entry in retired["rows"]:
        assert set(entry) == {"file", "id"}, entry


def _delivery(
    client: TestClient,
    envelope_id: str,
    machine_id: str,
    hook_type: Any,
    *,
    input_data: dict[str, Any] | None = None,
    source: str = "claude",
) -> Response:
    data = input_data or {"machine_id": machine_id, "message": "synthetic ingress fixture"}
    return client.post(
        "/api/hooks/execute",
        headers={ENVELOPE_ID_HEADER: envelope_id},
        json={
            "schema_version": 1,
            "enqueued_at": "2026-01-01T00:00:00Z",
            "critical": False,
            "response_capability": "hook-response.v1",
            "hook_type": hook_type,
            "source": source,
            "input_data": data,
        },
    )


def _capture(response: Response, adapter_calls: int) -> dict[str, Any]:
    return {
        "status": response.status_code,
        "body": response.json(),
        "adapter_calls": adapter_calls,
    }


def _marker_path(processed: Path, envelope_id: str) -> Path:
    return processed / f"{hashlib.sha256(envelope_id.encode()).hexdigest()}.json"


def _record_stop_markers(processed: Path, now: datetime) -> None:
    for variant, age in (("fresh", 75), ("grace", 120), ("epoch", 81)):
        envelope_id = f"n-1767225600000-fixture-stop-{variant}"
        _marker_path(processed, envelope_id).write_text(
            json.dumps(
                {
                    "envelope_id": envelope_id,
                    "status": "processed",
                    "hook_type": "Stop",
                    "processed_at": (now - timedelta(seconds=age)).isoformat(),
                    "response": {"decision": "block", "reason": "synthetic stop hold"},
                }
            ),
            encoding="utf-8",
        )


def test_required_rows_are_recorded(
    temp_db: HubDatabase, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    cases = _read_manifest(CORPUS)
    home = tmp_path / "gobby-home"
    monkeypatch.setenv("GOBBY_HOME", str(home))
    processed = home / "hooks" / "inbox" / "processed"
    mismatch_id = "n-1767225600000-fixture-machine"
    terminal_id = "n-1767225600000-fixture-terminal"
    processing_id = "n-1767225600000-fixture-processing"
    malformed_id = "n-1767225600000-fixture-malformed"
    response_less_id = "n-1767225600000-fixture-response-less"
    assert claim_envelope_processing(processing_id, processed_dir=processed) is not None
    _marker_path(processed, malformed_id).write_text("{}", encoding="utf-8")
    mark_envelope_processed(response_less_id, processed_dir=processed)
    now = datetime(2026, 1, 1, tzinfo=UTC)
    _record_stop_markers(processed, now)
    monkeypatch.setattr(
        hooks_route, "envelope_terminal_response", partial(envelope_terminal_response, now=now)
    )

    server = create_http_server(session_manager=SessionManager(temp_db))
    server.app.state.hook_manager = MagicMock()
    server.app.state.hook_manager.shutdown_async = AsyncMock()
    with (
        TestClient(server.app) as client,
        patch("gobby.adapters.claude_code.ClaudeCodeAdapter") as adapter_class,
    ):
        adapter = adapter_class.return_value
        adapter.handle_native.return_value = {"continue": True}
        machine_id = get_machine_id()
        assert machine_id is not None
        observed = {}
        for name, envelope_id, machine, event in (
            ("machine_mismatch", mismatch_id, "fixture-foreign-machine", "Notification"),
            ("first_delivery", terminal_id, machine_id, "Notification"),
            ("duplicate_terminal_response", terminal_id, machine_id, "Notification"),
            ("processing", processing_id, machine_id, "Notification"),
            ("malformed_marker", malformed_id, machine_id, "Notification"),
            ("processed_without_response", response_less_id, machine_id, "Notification"),
            ("stop_fresh", "n-1767225600000-fixture-stop-fresh", machine_id, "Stop"),
            ("stop_grace_elapsed", "n-1767225600000-fixture-stop-grace", machine_id, "Stop"),
            ("stop_before_epoch", "n-1767225600000-fixture-stop-epoch", machine_id, "Stop"),
        ):
            if name == "stop_before_epoch":
                bump_stop_replay_epoch(processed_dir=processed, now=now - timedelta(seconds=80))
            response = _delivery(client, envelope_id, machine, event)
            observed[name] = _capture(response, adapter.handle_native.call_count)
    assert observed == cases["execute_markers"]


def _mocked_server(temp_db: HubDatabase) -> Any:
    server = create_http_server(session_manager=SessionManager(temp_db))
    server.app.state.hook_manager = MagicMock()
    server.app.state.hook_manager.shutdown_async = AsyncMock()
    return server


def test_retry_classes_are_recorded(
    temp_db: HubDatabase, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """Each 503 retry class: the route releases the claim and asks ghook to redeliver."""
    cases = _read_manifest(CORPUS)
    monkeypatch.setenv("GOBBY_HOME", str(tmp_path / "gobby-home"))
    preflight = AsyncMock(side_effect=StartupClaimPreflightTimeout("synthetic preflight budget"))
    raised: dict[str, BaseException | None] = {
        "preflight_timeout": None,
        "adapter_timeout": TimeoutError("synthetic adapter deadline"),
        "agent_run_identity_pending": AgentRunIngressRetryableError(
            session_id=SESSION_ID,
            expected_run_id="synthetic-run",
            reason="synthetic identity pending",
        ),
        "daemon_not_ready": DaemonNotReadyError(
            daemon_status="starting", reason="synthetic daemon start"
        ),
    }
    server = _mocked_server(temp_db)
    observed = {}
    with (
        TestClient(server.app) as client,
        patch("gobby.adapters.claude_code.ClaudeCodeAdapter") as adapter_class,
    ):
        adapter = adapter_class.return_value
        adapter.handle_native.return_value = {"continue": True}
        machine_id = get_machine_id()
        assert machine_id is not None
        for name, error in raised.items():
            adapter.handle_native.side_effect = error
            stimulus = (
                patch.object(hooks_route, "preflight_agy_startup_claim_bounded", preflight)
                if name == "preflight_timeout"
                else contextlib.nullcontext()
            )
            with stimulus:
                response = _delivery(
                    client, f"n-1767225600000-fixture-retry-{name}", machine_id, "Notification"
                )
            observed[name] = _capture(response, adapter.handle_native.call_count)
        manager = server.app.state.hook_manager
        del server.app.state.hook_manager
        try:
            response = _delivery(
                client, "n-1767225600000-fixture-retry-manager", machine_id, "Notification"
            )
        finally:
            server.app.state.hook_manager = manager
        observed["manager_unavailable"] = _capture(response, adapter.handle_native.call_count)
    assert observed == cases["retry_classes"], json.dumps(observed, indent=2, sort_keys=True)


def test_corrected_outcomes_record_python(
    temp_db: HubDatabase, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """D18 rows: Python's outcome is recorded here; the native row asserts the refusal."""
    cases = _read_manifest(CORPUS)
    home = tmp_path / "gobby-home"
    monkeypatch.setenv("GOBBY_HOME", str(home))
    server = _mocked_server(temp_db)
    observed = {}
    with (
        TestClient(server.app) as client,
        patch("gobby.adapters.claude_code.ClaudeCodeAdapter") as adapter_class,
    ):
        adapter = adapter_class.return_value
        adapter.handle_native.return_value = {"continue": True}
        for name, remote in (
            ("hub_machine_missing", REMOTE_MACHINE_ID),
            ("remote_machine_not_uuid", "synthetic-remote-machine"),
        ):
            identity = SimpleNamespace(
                user_id="synthetic-user", machine_id=remote, key_id="synthetic-key"
            )
            with patch.object(
                server.auth_service, "verified_front_door_identity", return_value=identity
            ):
                response = _delivery(
                    client, f"n-1767225600000-fixture-{name}", remote, "Notification"
                )
            observed[name] = _capture(response, adapter.handle_native.call_count)
        machine_id = get_machine_id()
        assert machine_id is not None
        response = _delivery(client, "n-1767225600000-fixture-hook-type", machine_id, 5)
        observed["non_string_hook_type"] = _capture(response, adapter.handle_native.call_count)
    expected = {name: row["python"] for name, row in cases["corrected_outcomes"].items()}
    assert observed == expected, json.dumps(observed, indent=2, sort_keys=True)


def _claude_payload(project: str, event: str, **fields: Any) -> dict[str, Any]:
    payload = {
        "hook_event_name": event,
        "session_id": SESSION_ID,
        "transcript_path": f"<project>/.provider/{SESSION_ID}.jsonl",
        "cwd": "<project>",
        "machine_id": "<machine>",
        "permission_mode": "default",
        **fields,
    }
    filled: dict[str, Any] = _fill(payload, project)
    return filled


def _codex_payload(project: str, event: str, **fields: Any) -> dict[str, Any]:
    payload = {
        "hook_event_name": event,
        "session_id": CODEX_SESSION_ID,
        "turn_id": "turn-1",
        "transcript_path": f"<project>/.provider/rollout-{CODEX_SESSION_ID}.jsonl",
        "cwd": "<project>",
        "model": "gpt-5-codex",
        "machine_id": "<machine>",
        **fields,
    }
    filled: dict[str, Any] = _fill(payload, project)
    return filled


def _scrub_session(value: Any) -> Any:
    if isinstance(value, str):
        return PLATFORM_SESSION.sub(r"\1<session>\2", value)
    if isinstance(value, dict):
        return {key: _scrub_session(item) for key, item in value.items()}
    return value


def _scrub(body: Any, *, receipt_detail: bool = False) -> Any:
    """Replace the delivery receipt with a presence marker, or only its random id.

    A carried-forward receipt depends on the 15 s redelivery grace, so rows that do not
    acknowledge earlier receipts record only that a receipt is attached.
    """
    body = _scrub_session(body)
    if not isinstance(body, dict) or not isinstance(body.get(DELIVERY_RECEIPT_FIELD), dict):
        return body
    receipt: Any = SCRUBBED_RECEIPT
    if receipt_detail:
        receipt = {**body[DELIVERY_RECEIPT_FIELD], "receipt_id": SCRUBBED_RECEIPT}
    return {**body, DELIVERY_RECEIPT_FIELD: receipt}


SESSION_START_ID = "n-1767225600000-fixture-session-start"


class _RuleRoute:
    """The isolated route over a real HookManager on a cloned hub database."""

    def __init__(self, client: TestClient, db: Any, project: str, home: Path) -> None:
        self.client = client
        self.db = db
        self.project = project
        self.home = home

    def deliver(self, envelope_id: str, hook_type: str, event: str, **fields: Any) -> Response:
        payload = _claude_payload(self.project, event, **fields)
        return _delivery(self.client, envelope_id, MACHINE_ID, hook_type, input_data=payload)

    def deliver_codex(self, envelope_id: str, event: str, **fields: Any) -> Response:
        payload = _codex_payload(self.project, event, **fields)
        return _delivery(
            self.client, envelope_id, MACHINE_ID, event, input_data=payload, source="codex"
        )

    def start_session(self) -> Response:
        response = self.deliver(
            SESSION_START_ID,
            "session-start",
            "SessionStart",
            source="startup",
        )
        assert response.status_code == 200, response.text
        return response

    def acknowledge(self, envelope_id: str, response: Response) -> Path:
        """Write ghook's delivery-receipt ack over the envelope's inbox path."""
        receipt = response.json()[DELIVERY_RECEIPT_FIELD]
        ack = self.home / "hooks" / "inbox" / f"{envelope_id}.json"
        ack.write_text(
            json.dumps(
                {
                    "kind": "delivery-receipt",
                    "receipt_id": receipt["receipt_id"],
                    "delivery_generation": receipt["delivery_generation"],
                }
            ),
            encoding="utf-8",
        )
        return ack


def _row(response: Response) -> dict[str, Any]:
    return {"status": response.status_code, "body": _scrub(response.json())}


@contextlib.contextmanager
def _rule_route(
    rules: Sequence[Mapping[str, Any]],
    home: Path,
    monkeypatch: pytest.MonkeyPatch,
    case: Mapping[str, Any] | None = None,
) -> Iterator[tuple[_RuleRoute, Response]]:
    """Yield the route and its SessionStart response.

    The app's lifespan builds the harness manager, so the manager holds the app's loop.
    A case with a webhook endpoint configures the manager's dispatcher with the real HTTP
    client, so the endpoint's requests reach its listener.
    """
    case = case or {}
    monkeypatch.setenv("GOBBY_HOME", str(home))
    with _hub_database() as db, _checkout() as project, contextlib.ExitStack() as stack:
        _seed_identity(db)
        _seed_rules(db, list(rules))
        log = _CallLog({})
        _patched_harness(case, log, stack)
        if case.get("webhook") is not None:
            stack.enter_context(patch.object(WebhookDispatcher, "_new_client", REAL_NEW_CLIENT))
        stack.enter_context(
            patch(
                "gobby.servers.app_factory.HookManager",
                lambda **_kwargs: _build_manager(db, case, log),
            )
        )
        server = create_http_server(session_manager=SessionManager(db))
        client = stack.enter_context(TestClient(server.app))
        route = _RuleRoute(client, db, project, home)
        yield route, route.start_session()


DENIAL_RULE = {
    "name": "synthetic-ingress-deny-recursive-remove",
    "event": "before_tool",
    "priority": 10,
    "effects": [
        {
            "type": "block",
            "tools": ["Bash"],
            "command_pattern": "\\brm\\s+-rf\\b",
            "reason": "Recursive removal is not allowed here.",
        }
    ],
}
CONTEXT_RULE = {
    "name": "synthetic-ingress-prompt-context",
    "event": "before_agent",
    "priority": 10,
    "effects": [{"type": "inject_context", "template": "synthetic ingress context"}],
}


def test_rule_outcomes_are_recorded(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    """A rule denial and a rule context answer as the route renders them for the provider."""
    cases = _read_manifest(CORPUS)
    observed = {}
    rules = [DENIAL_RULE, CONTEXT_RULE]
    with _rule_route(rules, tmp_path / "gobby-home", monkeypatch) as (route, _start):
        observed["context"] = _row(
            route.deliver(
                "n-1767225600000-fixture-rule-context",
                "user-prompt-submit",
                "UserPromptSubmit",
                prompt="Summarise the open tasks in this project.",
            )
        )
        observed["denial"] = _row(
            route.deliver(
                "n-1767225600000-fixture-rule-denial",
                "pre-tool-use",
                "PreToolUse",
                tool_name="Bash",
                tool_input={"command": "rm -rf build"},
                tool_use_id="toolu_ingress_denial",
            )
        )
        codex_start = route.deliver_codex(
            "n-1767225600000-fixture-codex-session-start", "SessionStart", source="startup"
        )
        assert codex_start.status_code == 200, codex_start.text
        observed["codex_denial"] = _row(
            route.deliver_codex(
                "n-1767225600000-fixture-rule-codex-denial",
                "PreToolUse",
                tool_name="Bash",
                tool_input={"command": "rm -rf build"},
                tool_use_id="call_ingress_denial",
            )
        )
    assert observed == cases["rule_outcomes"], json.dumps(observed, indent=2, sort_keys=True)


def _slow_observers(*_args: Any, **_kwargs: Any) -> set[str]:
    time.sleep(0.5)
    return set()


@contextlib.contextmanager
def _past_deadline() -> Iterator[None]:
    """A 50 ms rule-pass budget that the observers outlast."""
    with (
        patch.object(WorkflowHookHandler, "_resolve_policy", return_value=(True, 0.05)),
        patch.object(WorkflowHookHandler, "_run_observers", side_effect=_slow_observers),
    ):
        yield


def test_rule_pass_failures_are_recorded(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    """The four rule-pass failure classes through the route and a real rule pass."""
    cases = _read_manifest(CORPUS)
    tool = {
        "tool_name": "Bash",
        "tool_input": {"command": "ls"},
    }
    stimuli: dict[str, tuple[Any, str, str, dict[str, Any]]] = {
        "tool_state": (
            lambda: patch.object(
                WorkflowHookHandler,
                "_run_observers",
                side_effect=RuntimeError("synthetic tool state failure"),
            ),
            "pre-tool-use",
            "PreToolUse",
            {**tool, "tool_use_id": "toolu_ingress_tool_state"},
        ),
        "deadline": (
            _past_deadline,
            "pre-tool-use",
            "PreToolUse",
            {**tool, "tool_use_id": "toolu_ingress_deadline"},
        ),
        "load": (
            lambda: patch.object(
                SessionVariableManager,
                "get_variables",
                side_effect=RuntimeError("synthetic variable load failure"),
            ),
            "stop",
            "Stop",
            {"stop_hook_active": False},
        ),
        "stop_state": (
            lambda: patch(
                "gobby.workflows.observers.reconcile_claimed_tasks",
                side_effect=RuntimeError("synthetic reconcile failure"),
            ),
            "stop",
            "Stop",
            {"stop_hook_active": False},
        ),
    }
    observed = {}
    with _rule_route([], tmp_path / "gobby-home", monkeypatch) as (route, _start):
        for name, (stimulus, hook_type, event, fields) in stimuli.items():
            with stimulus():
                response = route.deliver(
                    f"n-1767225600000-fixture-rule-pass-{name}", hook_type, event, **fields
                )
            observed[name] = _row(response)
    assert observed == cases["rule_pass_failures"], json.dumps(observed, indent=2, sort_keys=True)


def test_delivery_receipts_are_recorded(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    """A receipted response, then ghook's ack swept by the next delivery."""
    cases = _read_manifest(CORPUS)
    home = tmp_path / "gobby-home"
    observed: dict[str, Any] = {}
    with _rule_route([], home, monkeypatch) as (route, start):
        # Acknowledge SessionStart's receipt so nothing undelivered carries forward.
        route.acknowledge(SESSION_START_ID, start)
        attached_id = "n-1767225600000-fixture-receipt"
        response = route.deliver(
            attached_id,
            "user-prompt-submit",
            "UserPromptSubmit",
            prompt="Summarise the open tasks in this project.",
        )
        observed["receipt_attached"] = {
            "status": response.status_code,
            "body": _scrub(response.json(), receipt_detail=True),
        }
        receipt = response.json()[DELIVERY_RECEIPT_FIELD]
        ack = route.acknowledge(attached_id, response)
        response = route.deliver(
            "n-1767225600000-fixture-receipt-sweep",
            "user-prompt-submit",
            "UserPromptSubmit",
            prompt="List the open tasks again.",
        )
        stored = get_receipt(route.db, receipt_id=receipt["receipt_id"])
        assert stored is not None
        observed["ack_consumed"] = {
            "status": response.status_code,
            "receipt_state": stored.state,
            "delivery_generation": stored.delivery_generation,
            "ack_file_present": ack.exists(),
        }
    assert observed == cases["delivery_receipts"], json.dumps(observed, indent=2, sort_keys=True)


class _Listener(ThreadingHTTPServer):
    """A loopback webhook endpoint that counts POSTs and answers each with one reply."""

    daemon_threads = True

    def __init__(self, status: int, body: bytes) -> None:
        super().__init__(("127.0.0.1", 0), _ListenerHandler)
        self.status = status
        self.body = body
        self.attempts = 0
        self.lock = threading.Lock()

    @property
    def url(self) -> str:
        return f"http://127.0.0.1:{self.server_address[1]}/synthetic-webhook"


class _ListenerHandler(BaseHTTPRequestHandler):
    def do_POST(self) -> None:
        listener = cast(_Listener, self.server)
        # Read the whole request first, so the client never sees a reset.
        self.rfile.read(int(self.headers.get("Content-Length", "0")))
        with listener.lock:
            listener.attempts += 1
        self.send_response(listener.status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(listener.body)))
        self.end_headers()
        self.wfile.write(listener.body)

    def log_message(self, *_args: Any) -> None:
        return


@contextlib.contextmanager
def _listener(status: int, body: bytes) -> Iterator[_Listener]:
    server = _Listener(status, body)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield server
    finally:
        server.shutdown()
        server.server_close()
        thread.join()


# Each row: endpoint flags, then the listener's status and body. A 503 has no body and no
# Retry-After, so the two retries wait the 0.1 s and 0.2 s backoff.
WEBHOOK_ROWS: dict[str, tuple[dict[str, Any], int, bytes]] = {
    "fail_closed": ({"can_block": True, "fail_closed": True}, 503, b""),
    "fail_open": ({"can_block": True, "fail_closed": False}, 503, b""),
    "allow_with_reason": (
        {"can_block": True},
        200,
        json.dumps({"decision": "allow", "reason": "synthetic allow reason"}).encode(),
    ),
}


def test_webhook_blocking_is_recorded(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    """A blocking webhook after exhausted 503 retries, closed and open, and an allow with a reason.

    Each row runs on its own route, because the manager's endpoint is fixed when it is built.
    A prompt delivery first carries the deferred startup's materialization, so the recorded
    PreToolUse delivery is a later delivery. The endpoint listens for before_tool only.
    """
    cases = _read_manifest(CORPUS)
    observed = {}
    for name, (flags, status, body) in WEBHOOK_ROWS.items():
        with _listener(status, body) as listener:
            endpoint = {
                "name": "synthetic-blocking-webhook",
                "url": listener.url,
                "events": ["before_tool"],
                "timeout": 5.0,
                "retry_count": 2,
                "retry_delay": 0.1,
                **flags,
            }
            home = tmp_path / f"gobby-home-{name}"
            case = {"webhook": {"endpoint": endpoint}}
            with _rule_route([], home, monkeypatch, case) as (route, _start):
                warm = route.deliver(
                    f"n-1767225600000-fixture-webhook-{name}-prompt",
                    "user-prompt-submit",
                    "UserPromptSubmit",
                    prompt="Summarise the open tasks in this project.",
                )
                assert warm.status_code == 200, warm.text
                response = route.deliver(
                    f"n-1767225600000-fixture-webhook-{name}",
                    "pre-tool-use",
                    "PreToolUse",
                    tool_name="Bash",
                    tool_input={"command": "ls"},
                    tool_use_id=f"toolu_ingress_webhook_{name}",
                )
            observed[name] = {**_row(response), "attempts": listener.attempts}
    assert observed == cases["webhook_blocking"], json.dumps(observed, indent=2, sort_keys=True)


def test_materialization_passes_are_recorded(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """The rule passes each delivery runs, in order, after a CLI startup SessionStart.

    Both rule-pass sites call the manager's rule evaluation: the deferred session's synthetic
    session_start (session_materialize.py:132) and the delivery's own pass
    (hook_manager.py:630). The pass-through wrapper records each event type and changes
    nothing else.
    """
    cases = _read_manifest(CORPUS)
    evaluate = HookManager._evaluate_workflow_rules
    passes: list[str] = []

    def counted(manager: HookManager, event: Any, *args: Any, **kwargs: Any) -> Any:
        passes.append(event.event_type.value)
        return evaluate(manager, event, *args, **kwargs)

    def take() -> list[str]:
        taken = list(passes)
        passes.clear()
        return taken

    observed: dict[str, Any] = {}
    with (
        patch.object(HookManager, "_evaluate_workflow_rules", counted),
        _rule_route([], tmp_path / "gobby-home", monkeypatch) as (route, _start),
    ):
        observed["session_start"] = {"passes": take()}
        for name in ("first_contact", "later_delivery"):
            response = route.deliver(
                f"n-1767225600000-fixture-passes-{name}",
                "pre-tool-use",
                "PreToolUse",
                tool_name="Bash",
                tool_input={"command": "ls"},
                tool_use_id=f"toolu_ingress_passes_{name}",
            )
            observed[name] = {"status": response.status_code, "passes": take()}
    assert observed == cases["materialization_passes"], json.dumps(
        observed, indent=2, sort_keys=True
    )
