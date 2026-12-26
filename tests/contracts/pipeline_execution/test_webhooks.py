"""Record pipeline webhook delivery against an in-process receiver."""

from __future__ import annotations

import json
import logging
import os
from collections.abc import Sequence
from dataclasses import replace
from datetime import UTC, datetime
from functools import partial
from pathlib import Path
from typing import Any

import httpx
import pytest

from gobby.servers.websocket.broadcast import BroadcastMixin
from gobby.utils.webhook_transport import WebhookTransport
from gobby.workflows.definitions import PipelineDefinition, WebhookConfig, WebhookEndpoint
from gobby.workflows.pipeline_state import ExecutionStatus, PipelineExecution
from gobby.workflows.pipeline_webhooks import WebhookNotifier

pytestmark = pytest.mark.unit

PYTHON_SHA = "397c80e9350ab0d9a23286b693352cc9bb1311dd"
RECEIVER = "http://127.0.0.1:8080"
BASE_URL = "http://localhost:60887"
TIMESTAMP = datetime.fromisoformat("2026-01-02T03:04:05Z")
EXECUTION_ID = "00000000-0000-4000-8000-000000000001"


class _RecordingBroadcast(BroadcastMixin):
    def __init__(self) -> None:
        self.messages: list[dict[str, Any]] = []

    async def broadcast(
        self,
        message: dict[str, Any],
        *,
        frames: Sequence[dict[str, Any]] = (),
        source_bytes: int | None = None,
    ) -> None:
        assert not frames
        assert source_bytes is None
        timestamp = datetime.fromisoformat(message["timestamp"])
        assert timestamp.tzinfo == UTC
        self.messages.append({**message, "timestamp": "UTC"})


async def _event_frames() -> list[dict[str, Any]]:
    receiver = _RecordingBroadcast()
    broadcast = receiver.broadcast_pipeline_event
    await broadcast(
        "pipeline_started", EXECUTION_ID, pipeline_name="synthetic-webhook", inputs={}, step_count=1
    )
    await broadcast("step_started", EXECUTION_ID, step_id="gate", step_name="gate")
    await broadcast(
        "step_completed", EXECUTION_ID, step_id="gate", step_name="gate", output={"result": "ok"}
    )
    await broadcast(
        "pipeline_completed",
        EXECUTION_ID,
        pipeline_name="synthetic-webhook",
        outputs={"result": "ok"},
    )
    await broadcast(
        "approval_required",
        EXECUTION_ID,
        step_id="gate",
        step_name="gate",
        message="Wait",
        token="synthetic-token",
    )
    return receiver.messages


def _notifier_errors(caplog: pytest.LogCaptureFixture) -> int:
    return sum(
        record.levelno >= logging.ERROR and record.name == WebhookNotifier.__module__
        for record in caplog.records
    )


@pytest.mark.asyncio
async def test_pipeline_webhook_corpus(
    monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    requests: list[dict[str, object]] = []
    reply_status = 204

    def receive(request: httpx.Request) -> httpx.Response:
        requests.append(
            {
                "method": request.method,
                "path": request.url.path,
                "fixture_header": request.headers.get("x-fixture"),
                "payload": json.loads(request.content),
            }
        )
        return httpx.Response(reply_status, headers={"Location": f"{RECEIVER}/redirected"})

    monkeypatch.setattr(
        httpx, "AsyncClient", partial(httpx.AsyncClient, transport=httpx.MockTransport(receive))
    )
    monkeypatch.setenv("PIPELINE_FIXTURE_VALUE", "synthetic-process-value")
    execution = PipelineExecution(
        id=EXECUTION_ID,
        pipeline_name="synthetic-webhook",
        project_id="synthetic-project",
        status=ExecutionStatus.RUNNING,
        created_at=TIMESTAMP,
        updated_at=TIMESTAMP,
        session_id="synthetic-session",
    )
    definition = PipelineDefinition(
        name=execution.pipeline_name,
        steps=[{"id": "gate", "exec": "echo synthetic"}],
        webhooks=WebhookConfig(
            on_approval_pending=WebhookEndpoint(
                url=f"{RECEIVER}/approval",
                headers={"X-Fixture": "${PIPELINE_FIXTURE_VALUE}"},
            ),
            on_complete=WebhookEndpoint(url=f"{RECEIVER}/complete", method="PUT"),
            on_failure=WebhookEndpoint(url=f"{RECEIVER}/failure", method="PATCH"),
        ),
    )
    # MockTransport owns all I/O here. Exercise the restricted default separately.
    notifier = WebhookNotifier(BASE_URL, WebhookTransport(allow_private_addresses=True))
    completed = replace(
        execution,
        status=ExecutionStatus.COMPLETED,
        outputs_json='{"result":"synthetic"}',
    )
    failed = replace(execution, status=ExecutionStatus.FAILED)
    await notifier.notify_approval_pending(execution, definition, "gate", "synthetic-token", "Wait")
    await notifier.notify_complete(completed, definition)
    await notifier.notify_complete(replace(completed, outputs_json="legacy-output"), definition)
    await notifier.notify_complete(replace(completed, outputs_json=None), definition)
    await notifier.notify_failure(failed, definition, "synthetic failure")
    disabled = definition.model_copy(update={"webhooks": WebhookConfig()})
    await notifier.notify_approval_pending(execution, disabled, "gate", "synthetic-token", "Wait")
    await notifier.notify_complete(completed, disabled)
    await notifier.notify_failure(failed, disabled, "synthetic failure")

    assert len(requests) == 5
    delivery = requests.copy()
    requests.clear()
    response_outcomes = []
    for status in (301, 302, 303, 307, 308, 503):
        reply_status = status
        caplog.clear()
        await notifier.notify_complete(completed, definition)
        response_outcomes.append(
            {
                "status": status,
                "paths": [request["path"] for request in requests],
                "errors": _notifier_errors(caplog),
            }
        )
        requests.clear()

    reply_status = 204
    caplog.clear()
    await notifier.notify_complete(replace(completed, completed_at=TIMESTAMP), definition)
    timestamp_outcome = {"requests": len(requests), "errors": _notifier_errors(caplog)}
    assert timestamp_outcome == {"requests": 0, "errors": 1}
    error = next(record for record in caplog.records if record.name == WebhookNotifier.__module__)
    assert error.exc_info is not None
    assert isinstance(error.exc_info[1], TypeError)

    caplog.clear()
    await WebhookNotifier(BASE_URL).notify_complete(completed, definition)
    assert not requests
    assert _notifier_errors(caplog) == 1

    snapshot = {
        "python_sha": PYTHON_SHA,
        "delivery": delivery,
        "populated_completion_timestamp": timestamp_outcome,
        "redirects_and_failure": response_outcomes,
        "private_address": {"requests": len(requests), "errors": _notifier_errors(caplog)},
        "events": await _event_frames(),
    }
    committed_path = Path(__file__).with_name("webhooks.json")
    path = Path(os.environ.get("GOBBY_PIPELINE_WEBHOOK_CORPUS", committed_path))
    if os.environ.get("GOBBY_CORPUS_RECORD") == "1":
        assert path.is_absolute()
        assert path.resolve() != committed_path.resolve()
        with path.open("x", encoding="utf-8") as stream:
            stream.write(json.dumps(snapshot, indent=2) + "\n")
    else:
        assert snapshot == json.loads(path.read_text(encoding="utf-8"))
