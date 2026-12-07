"""Replay hook ingress captures against the isolated Python route."""

from __future__ import annotations

import hashlib
import json
from datetime import UTC, datetime, timedelta
from functools import partial
from pathlib import Path
from typing import Any
from unittest.mock import AsyncMock, MagicMock, patch

import pytest
from fastapi.testclient import TestClient
from httpx2 import Response

from gobby.hooks.envelope_dedupe import (
    ENVELOPE_ID_HEADER,
    bump_stop_replay_epoch,
    claim_envelope_processing,
    envelope_terminal_response,
    mark_envelope_processed,
)
from gobby.servers.routes.mcp import hooks as hooks_route
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.sessions import SessionManager
from gobby.utils.machine_id import get_machine_id
from tests.servers.conftest import create_http_server

pytestmark = pytest.mark.unit
CORPUS = Path(__file__).with_name("hooks")


def _read_case(path: Path) -> dict[str, Any]:
    case: dict[str, Any] = json.loads(path.read_text(encoding="utf-8"))
    if case["kind"] != "execute_markers":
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


def _delivery(client: TestClient, envelope_id: str, machine_id: str, hook_type: str) -> Response:
    return client.post(
        "/api/hooks/execute",
        headers={ENVELOPE_ID_HEADER: envelope_id},
        json={
            "schema_version": 1,
            "enqueued_at": "2026-01-01T00:00:00Z",
            "critical": False,
            "response_capability": "hook-response.v1",
            "hook_type": hook_type,
            "source": "claude",
            "input_data": {"machine_id": machine_id, "message": "synthetic ingress fixture"},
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
