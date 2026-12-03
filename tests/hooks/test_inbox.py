from __future__ import annotations

import asyncio
import json
import logging
import os
import threading
from collections.abc import Callable, Iterator
from concurrent.futures import ThreadPoolExecutor
from contextlib import nullcontext
from datetime import UTC, datetime, timedelta
from pathlib import Path
from types import SimpleNamespace
from typing import TYPE_CHECKING, Any, cast
from unittest.mock import AsyncMock, MagicMock, patch

import httpx
import pytest
from fastapi import FastAPI

from gobby.hooks import inbox_envelopes, inbox_maintenance
from gobby.hooks.envelope_dedupe import (
    ENVELOPE_ID_HEADER,
    ENVELOPE_REPLAY_GRACE_SECONDS,
    claim_envelope_processing,
    finalize_envelope_processed,
    is_envelope_processed,
    is_inbox_envelope_fresh,
    mark_envelope_processed,
    read_envelope_marker,
    release_envelope_processing_claim,
)
from gobby.hooks.inbox import (
    HookInboxBarrierResult,
    _get_hook_inbox_drain_lock,
    _get_hook_settle_listeners,
    _post_envelope,
    drain_hook_inbox_barrier,
    drain_hook_inbox_once,
)
from gobby.hooks.inbox_envelopes import (
    get_hook_quarantine_dir,
)
from gobby.hooks.inbox_envelopes import (
    load_envelope as _load_envelope,
)
from gobby.hooks.inbox_envelopes import (
    quarantine_file as _quarantine_file,
)
from gobby.hooks.inbox_maintenance import _compute_sleep_seconds
from gobby.hooks.runtime_compat import SUPPORTED_HOOK_RESPONSE_CAPABILITY
from gobby.servers.auth_service import AuthService
from gobby.servers.middleware.auth import AuthMiddleware
from gobby.storage import workspace_machine_scope
from gobby.storage.machines import LocalMachineManager
from gobby.storage.sessions import SessionManager
from gobby.workflows.state_manager import SessionVariableManager
from tests.fixtures.postgres import TEST_USER_ID

if TYPE_CHECKING:
    from gobby.servers.http import HTTPServer

pytestmark = pytest.mark.unit


@pytest.fixture(autouse=True)
def _operator_token() -> Iterator[None]:
    with (
        patch("gobby.hooks.inbox.read_local_api_token", return_value="test-operator-token"),
        patch("gobby.utils.daemon_url.resolve_daemon_url", return_value="http://front-door.test"),
    ):
        yield


def _valid_envelope() -> dict[str, Any]:
    return {
        "schema_version": 1,
        "enqueued_at": "2026-04-16T12:00:00Z",
        "critical": False,
        "response_capability": SUPPORTED_HOOK_RESPONSE_CAPABILITY,
        "hook_type": "session-start",
        "input_data": {},
        "source": "claude",
        "headers": {},
    }


@pytest.mark.parametrize("has_processed_marker", [False, True])
@pytest.mark.asyncio
async def test_grok_ack_pending_envelope_retains_then_settles_after_timeout(
    has_processed_marker: bool,
    tmp_path: Path,
    session_manager: SessionManager,
    sample_project: dict[str, Any],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    machine_id = "37e78430-9ce8-447b-8a68-0688cde4a884"
    LocalMachineManager(session_manager.db).upsert_seen(machine_id, TEST_USER_ID)
    monkeypatch.setattr(workspace_machine_scope, "require_machine_id", lambda: machine_id)
    session_id = session_manager.register_session(
        external_id="grok-inbox",
        machine_id=machine_id,
        source="grok",
        project_id=sample_project["id"],
    )
    component = {"id": "turn:retained", "text": "retained", "message_ids": []}
    variables = SessionVariableManager(session_manager.db)
    variables.merge_variables(
        session_id,
        {
            "grok_pending_delivery": {
                "envelope_id": "n-0000000000001-grok-ack",
                "components": [component],
            }
        },
    )
    inbox_dir = tmp_path / "hooks" / "inbox"
    inbox_dir.mkdir(parents=True)
    envelope_id = "n-0000000000001-grok-ack"
    envelope_path = inbox_dir / f"{envelope_id}.json"
    envelope = _valid_envelope()
    envelope["source"] = "grok"
    envelope["input_data"] = {"session_id": "grok-inbox"}
    envelope["headers"] = {"X-Gobby-Session-Id": session_id}
    envelope_path.write_text(json.dumps(envelope), encoding="utf-8")
    processed_dir = inbox_dir / "processed"
    if has_processed_marker:
        mark_envelope_processed(envelope_id, processed_dir=processed_dir)
    app = FastAPI()
    app.state.hook_manager = MagicMock(_session_manager=session_manager)

    with patch("gobby.hooks.inbox._post_envelope", new_callable=AsyncMock) as post:
        post.return_value.status_code = 500
        replayed = await drain_hook_inbox_once(app, inbox_dir=inbox_dir)

    assert replayed == 0
    assert envelope_path.exists()
    post.assert_not_awaited()

    expired = datetime.now(UTC).timestamp() - 3_601
    os.utime(envelope_path, (expired, expired))
    with patch("gobby.hooks.inbox._post_envelope", new_callable=AsyncMock) as post:
        post.return_value.status_code = 500
        replayed = await drain_hook_inbox_once(app, inbox_dir=inbox_dir)

    assert replayed == 0
    assert not envelope_path.exists()
    assert read_envelope_marker(envelope_id, processed_dir=processed_dir) is None
    stored = variables.get_variables(session_id)
    assert "grok_pending_delivery" not in stored
    assert stored["grok_pending_briefing"] == [component]
    post.assert_not_awaited()


class _VirtualClock:
    """Loop clock the test advances, so no wall-clock time decides a deadline."""

    def __init__(self, loop: asyncio.AbstractEventLoop) -> None:
        self._real_time = loop.time
        self.elapsed = 0.0

    def __call__(self) -> float:
        return self._real_time() + self.elapsed


def _gated_replay() -> tuple[AsyncMock, asyncio.Queue[asyncio.Event]]:
    """Return a replay POST that holds each envelope until the test releases it."""
    started: asyncio.Queue[asyncio.Event] = asyncio.Queue()

    async def post(*args: Any, **kwargs: Any) -> MagicMock:
        release = asyncio.Event()
        started.put_nowait(release)
        await release.wait()
        return MagicMock(status_code=200)

    return AsyncMock(side_effect=post), started


@pytest.mark.asyncio
async def test_barrier_waiting_on_lock_observes_other_replay_progress(tmp_path: Path) -> None:
    """A barrier queued behind a live replay waits while that replay keeps settling hooks.

    Mirrors the 0.5.0 cutover: the pass owning the drain lock settled residue
    steadily while each reclassify barrier waited a fixed 5 s for the lock and
    timed out. Here the holder settles one envelope per loop second for 12 s.
    """
    app = FastAPI()
    paths = [
        _write_inbox_envelope(tmp_path, f"residue-{index:02d}", _valid_envelope())
        for index in range(12)
    ]
    loop = asyncio.get_running_loop()
    clock = _VirtualClock(loop)
    post, started = _gated_replay()

    with (
        patch.object(loop, "time", clock),
        patch("gobby.hooks.inbox.read_local_api_token", return_value="test-token"),
        patch("gobby.hooks.inbox._post_envelope", new=post),
    ):
        holder = asyncio.create_task(drain_hook_inbox_once(app, tmp_path, include_fresh=True))
        barrier = asyncio.create_task(drain_hook_inbox_barrier(app, tmp_path, timeout_seconds=5.0))
        for _ in paths:
            release = await started.get()
            clock.elapsed += 1.0
            release.set()
        assert await holder == len(paths)
        result = await barrier

    assert result.timed_out is False
    assert result.replayed == 0
    assert result.unresolved_run_ids == ()
    assert post.await_count == len(paths)
    assert [path for path in paths if path.exists()] == []


@pytest.mark.asyncio
async def test_barrier_waiting_on_stalled_lock_holder_times_out(tmp_path: Path) -> None:
    """Holder progress moves a queued barrier's deadline; a stalled holder still times it out.

    The timed-out barrier leaves the holder's replay running with the lock: a
    cancelled replay would strand its envelope's processing lease (#22359).
    """
    app = FastAPI()
    paths = [
        _write_inbox_envelope(tmp_path, f"residue-{index}", _valid_envelope()) for index in range(2)
    ]
    lock = _get_hook_inbox_drain_lock(app)
    loop = asyncio.get_running_loop()
    clock = _VirtualClock(loop)
    post, started = _gated_replay()

    with (
        patch.object(loop, "time", clock),
        patch("gobby.hooks.inbox.read_local_api_token", return_value="test-token"),
        patch("gobby.hooks.inbox._post_envelope", new=post),
    ):
        holder = asyncio.create_task(drain_hook_inbox_once(app, tmp_path, include_fresh=True))
        barrier = asyncio.create_task(drain_hook_inbox_barrier(app, tmp_path, timeout_seconds=5.0))
        settling = await started.get()
        clock.elapsed = 1.0
        settling.set()
        stalled = await started.get()
        # Past the barrier's original deadline, but 4.25 s after the settle.
        clock.elapsed = 5.25
        done, _pending = await asyncio.wait((barrier,), timeout=0.1)
        assert done == set()
        # 5.5 s without a settled hook.
        clock.elapsed = 6.5
        result = await asyncio.wait_for(barrier, timeout=1.0)

        assert result.timed_out is True
        assert result.replayed == 0
        assert holder.done() is False
        assert lock.locked()
        assert paths[1].exists()
        stalled.set()
        assert await holder == len(paths)

    assert not lock.locked()
    assert post.await_count == len(paths)
    assert [path for path in paths if path.exists()] == []


@pytest.mark.asyncio
async def test_barrier_timeout_reports_unresolved_run_and_session(tmp_path: Path) -> None:
    envelope = _valid_envelope()
    envelope["input_data"] = {
        "terminal_context": {
            "gobby_agent_run_id": "run-1",
            "gobby_session_id": "session-from-context",
        }
    }
    envelope["headers"] = {"X-Gobby-Session-Id": "session-from-header"}
    (tmp_path / "pending.json").write_text(json.dumps(envelope), encoding="utf-8")

    with patch(
        "gobby.hooks.inbox._drain_hook_inbox_once_locked",
        new=AsyncMock(return_value=0),
    ) as drain:
        result = await drain_hook_inbox_barrier(
            FastAPI(),
            tmp_path,
            timeout_seconds=0,
        )

    assert result.replayed == 0
    assert result.timed_out is True
    assert result.unresolved_run_ids == ("run-1",)
    assert result.unresolved_session_ids == (
        "session-from-context",
        "session-from-header",
    )
    drain.assert_awaited_once()
    assert drain.await_args is not None
    assert drain.await_args.kwargs["include_fresh"] is True


@pytest.mark.asyncio
async def test_barrier_replays_fresh_envelope_end_to_end(tmp_path: Path) -> None:
    """The startup barrier replays envelopes still inside the freshness grace."""
    inbox_dir = tmp_path / "hooks" / "inbox"
    inbox_dir.mkdir(parents=True)
    timestamp_ms = int(datetime.now(UTC).timestamp() * 1000)
    envelope_id = f"n-{timestamp_ms}-abcd"
    envelope_path = inbox_dir / f"{envelope_id}.json"
    envelope_path.write_text(json.dumps(_valid_envelope()), encoding="utf-8")
    assert is_inbox_envelope_fresh(envelope_path)

    response = MagicMock(status_code=200)
    post = AsyncMock(return_value=response)
    with patch("gobby.hooks.inbox._post_envelope", new=post):
        result = await drain_hook_inbox_barrier(FastAPI(), inbox_dir, timeout_seconds=5.0)

    assert result.replayed == 1
    assert result.timed_out is False
    assert not envelope_path.exists()
    assert is_envelope_processed(envelope_id, processed_dir=inbox_dir / "processed")
    post.assert_awaited_once()
    assert post.await_args is not None
    assert set(post.await_args.kwargs) == {"envelope_id", "app"}
    assert post.await_args.kwargs["envelope_id"] == envelope_id


@pytest.mark.asyncio
@pytest.mark.parametrize("first_consumer", ["periodic", "barrier"])
async def test_periodic_and_barrier_drains_serialize_envelope_posts(
    tmp_path: Path,
    first_consumer: str,
) -> None:
    app = FastAPI()
    envelope_path = tmp_path / "pending.json"
    envelope_path.write_text(json.dumps(_valid_envelope()), encoding="utf-8")
    post_started = asyncio.Event()
    second_consumer_started = asyncio.Event()
    release_post = asyncio.Event()
    active_posts = 0
    posts_overlapped = False

    async def blocking_post(*args: Any, **kwargs: Any) -> MagicMock:
        nonlocal active_posts, posts_overlapped
        active_posts += 1
        posts_overlapped = posts_overlapped or active_posts > 1
        post_started.set()
        try:
            await asyncio.wait_for(release_post.wait(), timeout=1.0)
        finally:
            active_posts -= 1
        return MagicMock(status_code=200)

    post = AsyncMock(side_effect=blocking_post)

    async def run_waiting_periodic_drain() -> int:
        second_consumer_started.set()
        return await drain_hook_inbox_once(app, tmp_path)

    async def run_waiting_barrier_drain() -> HookInboxBarrierResult:
        second_consumer_started.set()
        return await drain_hook_inbox_barrier(app, tmp_path, timeout_seconds=1.0)

    periodic_task: asyncio.Task[int] | None = None
    barrier_task: asyncio.Task[HookInboxBarrierResult] | None = None
    with patch("gobby.hooks.inbox._post_envelope", new=post):
        async with asyncio.TaskGroup() as task_group:
            if first_consumer == "periodic":
                periodic_task = task_group.create_task(drain_hook_inbox_once(app, tmp_path))
            else:
                barrier_task = task_group.create_task(
                    drain_hook_inbox_barrier(app, tmp_path, timeout_seconds=1.0)
                )

            await asyncio.wait_for(post_started.wait(), timeout=1.0)
            if first_consumer == "periodic":
                barrier_task = task_group.create_task(run_waiting_barrier_drain())
            else:
                periodic_task = task_group.create_task(run_waiting_periodic_drain())

            await asyncio.wait_for(second_consumer_started.wait(), timeout=1.0)
            try:
                assert post.await_count == 1
                assert posts_overlapped is False
            finally:
                release_post.set()

    assert periodic_task is not None
    assert barrier_task is not None
    assert posts_overlapped is False
    assert post.await_count == 1
    assert envelope_path.exists() is False
    if first_consumer == "periodic":
        assert periodic_task.result() == 1
        assert barrier_task.result() == HookInboxBarrierResult(0, False, (), ())
    else:
        assert barrier_task.result() == HookInboxBarrierResult(1, False, (), ())
        assert periodic_task.result() == 0


@pytest.mark.asyncio
async def test_replayed_envelope_without_id_is_quarantined_and_barrier_settles(
    tmp_path: Path,
) -> None:
    """A 2xx replay with no envelope ID is quarantined instead of retained forever."""
    inbox_dir = tmp_path / "hooks" / "inbox"
    inbox_dir.mkdir(parents=True)
    envelope_path = inbox_dir / "n-0000000000001-abcd.json"
    envelope_path.write_text(json.dumps(_valid_envelope()), encoding="utf-8")

    response = MagicMock(status_code=200)
    with (
        patch("gobby.hooks.inbox._post_envelope", new=AsyncMock(return_value=response)),
        patch("gobby.hooks.inbox.envelope_id_from_inbox_path", return_value=None),
    ):
        replayed = await drain_hook_inbox_once(
            FastAPI(),
            inbox_dir=inbox_dir,
            include_fresh=True,
        )
        barrier = await drain_hook_inbox_barrier(FastAPI(), inbox_dir, timeout_seconds=5.0)

    assert replayed == 1
    assert not envelope_path.exists()
    assert (inbox_dir / "quarantine" / envelope_path.name).exists()
    meta = json.loads(
        (inbox_dir / "quarantine" / f"{envelope_path.name}.meta.json").read_text(encoding="utf-8")
    )
    assert meta["reason"] == "missing_envelope_id"
    assert barrier.replayed == 0
    assert barrier.timed_out is False


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("keys", "statuses", "expected_status", "expected_keys"),
    [
        (["old-key", "new-key"], [401, 200], 200, ["old-key", "new-key"]),
        (["old-key", "new-key"], [401, 401], 401, ["old-key", "new-key"]),
        (["old-key", "old-key"], [401], 401, ["old-key"]),
        ([None], [], 503, []),
        (["old-key", None], [401], 503, ["old-key"]),
    ],
)
async def test_replay_key_rotation_is_bounded_and_missing_key_is_retryable(
    monkeypatch: pytest.MonkeyPatch,
    keys: list[str | None],
    statuses: list[int],
    expected_status: int,
    expected_keys: list[str],
) -> None:
    requests: list[httpx.Request] = []
    responses = iter(statuses)

    def front_door(request: httpx.Request) -> httpx.Response:
        requests.append(request)
        return httpx.Response(next(responses, 401))

    real_client = httpx.AsyncClient

    def replay_client(**kwargs: Any) -> httpx.AsyncClient:
        kwargs["transport"] = httpx.MockTransport(front_door)
        return real_client(**kwargs)

    monkeypatch.setattr("gobby.hooks.inbox.httpx.AsyncClient", replay_client)
    with patch("gobby.hooks.inbox.read_local_api_token", side_effect=keys) as read_key:
        response = await _post_envelope(_valid_envelope())

    assert response.status_code == expected_status
    assert [request.headers["Authorization"] for request in requests] == [
        f"Bearer {key}" for key in expected_keys
    ]
    assert read_key.call_count == len(keys)


@pytest.mark.asyncio
async def test_replay_attaches_operator_token(monkeypatch: pytest.MonkeyPatch) -> None:
    """Inbox replay authenticates as the operator, never a run capability.

    The replay drains envelopes for every session, so an inherited
    GOBBY_AGENT_API_TOKEN must not scope it to one run.
    """
    monkeypatch.setenv("GOBBY_AGENT_API_TOKEN", "scoped-agent-token")
    envelope = _valid_envelope()
    envelope["headers"] = {
        "authorization": "Bearer persisted-stale-token",
        "X-Gobby-Project-Id": "project-123",
    }
    response = MagicMock(status_code=200)
    client = AsyncMock()
    client.post = AsyncMock(return_value=response)

    with (
        patch(
            "gobby.hooks.inbox.read_local_api_token",
            return_value="fresh-operator-token",
        ),
        patch("gobby.hooks.inbox.httpx.AsyncClient", return_value=client),
    ):
        client.__aenter__ = AsyncMock(return_value=client)
        client.__aexit__ = AsyncMock(return_value=False)
        replay_response = await _post_envelope(envelope)

    assert replay_response is response
    assert client.post.await_args.args == ("/api/hooks/execute",)
    assert client.post.await_args.kwargs["json"] is envelope
    headers = client.post.await_args.kwargs["headers"]
    assert headers == {
        "X-Gobby-Project-Id": "project-123",
        "X-Gobby-Hook-Replay": "1",
        "Authorization": "Bearer fresh-operator-token",
    }


def _owned_replay_database() -> SimpleNamespace:
    """Seed the replay caller as the owner of machine-1."""
    owned_machine = {"id": "machine-1", "owner_user_id": "user-1"}

    def fetchone(*_args: object) -> dict[str, str]:
        return owned_machine

    def fetchall(*_args: object) -> list[dict[str, str]]:
        return [owned_machine]

    def execute(*_args: object) -> None:
        return None

    return SimpleNamespace(
        execute=execute,
        fetchone=fetchone,
        fetchall=fetchall,
        transaction=lambda: None,
        transaction_immediate=lambda: None,
    )


@pytest.mark.asyncio
@pytest.mark.parametrize("spooled_during_downtime", [False, True])
async def test_replay_shared_key_passes_through_front_door_auth(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, spooled_during_downtime: bool
) -> None:
    """Direct ASGI replay bypasses the shared-key verifier and gets a 401."""
    auth_service = AuthService(
        MagicMock(side_effect=AssertionError("unexpected database access")),
        bootstrap_file=tmp_path / "bootstrap.yaml",
        break_glass_file=tmp_path / "absent-break-glass",
    )
    auth_service.bind_runtime(
        grant_service=None,
        local_machine_id="machine-1",
        clock=None,
        front_door_secret="test-front-door-secret",
    )

    async def run_db(function: Callable[..., Any], *args: Any) -> Any:
        return function(*args)

    server = cast(
        "HTTPServer",
        SimpleNamespace(
            auth_service=auth_service,
            run_db=run_db,
            services=SimpleNamespace(database=_owned_replay_database()),
        ),
    )
    app = FastAPI()
    app.add_middleware(AuthMiddleware, server=server)

    @app.post("/api/hooks/execute")
    async def execute() -> dict[str, bool]:
        return {"continue": True}

    backend = httpx.ASGITransport(app=app)
    front_door_requests: list[httpx.Request] = []
    daemon_ready = not spooled_during_downtime

    async def front_door(request: httpx.Request) -> httpx.Response:
        front_door_requests.append(request)
        if not daemon_ready:
            return httpx.Response(503, json={"status": "retry", "reason": "daemon_not_ready"})
        if request.headers.get("Authorization") != "Bearer test-operator-token":
            return httpx.Response(401, json={"code": "invalid_token"})
        request.headers.update(
            {
                "X-Gobby-Front-Door": "test-front-door-secret",
                "X-Gobby-User-Id": "user-1",
                "X-Gobby-Machine-Id": "machine-1",
                "X-Gobby-Key-Id": "key-1",
            }
        )
        return await backend.handle_async_request(request)

    real_client = httpx.AsyncClient

    def replay_client(**kwargs: Any) -> httpx.AsyncClient:
        kwargs.setdefault("transport", httpx.MockTransport(front_door))
        return real_client(**kwargs)

    monkeypatch.setattr("gobby.hooks.inbox.httpx.AsyncClient", replay_client)
    if spooled_during_downtime:
        inbox_dir = tmp_path / "inbox"
        inbox_dir.mkdir()
        paths = [inbox_dir / f"n-0000000000001-restart-{index}.json" for index in range(46)]
        for path in paths:
            path.write_text(json.dumps(_valid_envelope()))
        assert await drain_hook_inbox_once(app, inbox_dir, include_fresh=True) == 0
        assert all(path.exists() for path in paths)
        assert not (inbox_dir / "quarantine").exists()
        daemon_ready = True
        assert await drain_hook_inbox_once(app, inbox_dir, include_fresh=True) == 46
        assert await drain_hook_inbox_once(app, inbox_dir, include_fresh=True) == 0
        assert all(not path.exists() for path in paths)
        assert not (inbox_dir / "quarantine").exists()
        assert len(front_door_requests) == 92
        assert {request.headers[ENVELOPE_ID_HEADER] for request in front_door_requests} == {
            path.stem for path in paths
        }
    else:
        response = await _post_envelope(_valid_envelope(), envelope_id="replayed-hook")
        assert response.status_code == 200
        assert response.json() == {"continue": True}
        assert len(front_door_requests) == 1
        assert front_door_requests[0].headers[ENVELOPE_ID_HEADER] == "replayed-hook"
    assert all(request.url.host == "front-door.test" for request in front_door_requests)


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("status", "reason"), [(401, "replay_auth_rejected"), (403, "hook_machine_mismatch")]
)
async def test_replay_terminal_rejection_is_quarantined_once(
    tmp_path: Path, caplog: pytest.LogCaptureFixture, status: int, reason: str
) -> None:
    inbox_dir = tmp_path / "inbox"
    inbox_dir.mkdir()
    envelope = _valid_envelope()
    envelope["headers"] = {"Authorization": "Bearer persisted-secret"}
    envelope_path = _write_inbox_envelope(inbox_dir, "terminal-auth", envelope)
    post = AsyncMock(return_value=httpx.Response(status, text="response-secret"))
    settled = MagicMock()
    app = FastAPI()
    _get_hook_settle_listeners(app).add(settled)

    with (
        patch("gobby.hooks.inbox._post_envelope", new=post),
        caplog.at_level(logging.WARNING, logger="gobby.hooks.inbox"),
    ):
        first = await drain_hook_inbox_once(app, inbox_dir, include_fresh=True)
        later = await drain_hook_inbox_once(app, inbox_dir, include_fresh=True)

    assert first == 1
    assert later == 0
    post.assert_awaited_once()
    settled.assert_called_once_with()
    assert not envelope_path.exists()
    quarantine = get_hook_quarantine_dir(inbox_dir)
    assert (quarantine / envelope_path.name).read_bytes() == json.dumps(envelope).encode()
    metadata = json.loads((quarantine / f"{envelope_path.name}.meta.json").read_text())
    assert metadata["reason"] == reason
    assert metadata["detail"] == f"Hook replay returned HTTP {status}"
    warnings = [record for record in caplog.records if record.levelno >= logging.WARNING]
    assert len(warnings) == 1
    assert str(status) in warnings[0].getMessage()
    assert "persisted-secret" not in caplog.text
    assert "response-secret" not in caplog.text


@pytest.mark.asyncio
async def test_missing_required_token_warns_once_per_drain(
    tmp_path: Path, caplog: pytest.LogCaptureFixture
) -> None:
    inbox_dir = tmp_path / "hooks" / "inbox"
    inbox_dir.mkdir(parents=True)
    for envelope_id in ("n-0000000000001-abcd", "n-0000000000002-abcd"):
        (inbox_dir / f"{envelope_id}.json").write_text(json.dumps(_valid_envelope()))

    response = MagicMock(status_code=500)
    with (
        patch("gobby.hooks.inbox.read_local_api_token", return_value=None),
        patch("gobby.hooks.inbox._post_envelope", new=AsyncMock(return_value=response)),
        caplog.at_level(logging.WARNING, logger="gobby.hooks.inbox"),
    ):
        await drain_hook_inbox_once(FastAPI(), inbox_dir=inbox_dir)

    token_warnings = [
        record for record in caplog.records if "Daemon API key missing" in record.message
    ]
    assert len(token_warnings) == 1
    assert "api_key in bootstrap.yaml" in token_warnings[0].message


def test_malformed_nonempty_marker_logs_and_counts_processed(
    tmp_path: Path,
    caplog: pytest.LogCaptureFixture,
) -> None:
    processed_dir = tmp_path / "processed"
    mark_envelope_processed("n-0000000000001-abcd", processed_dir=processed_dir)
    marker = next(processed_dir.glob("*.json"))
    marker.write_text("{not json", encoding="utf-8")

    with caplog.at_level(logging.WARNING, logger="gobby.hooks.envelope_dedupe"):
        record = read_envelope_marker(
            "n-0000000000001-abcd",
            processed_dir=processed_dir,
        )

    assert record == {"envelope_id": "n-0000000000001-abcd", "status": "processed"}
    assert is_envelope_processed("n-0000000000001-abcd", processed_dir=processed_dir)
    assert "Malformed processed hook envelope marker" in caplog.text


def test_response_less_mark_preserves_existing_terminal_response(tmp_path: Path) -> None:
    processed_dir = tmp_path / "processed"
    response = {"continue": False, "decision": "block", "reason": "task open"}

    mark_envelope_processed(
        "n-0000000000001-abcd",
        response=response,
        processed_dir=processed_dir,
    )
    mark_envelope_processed("n-0000000000001-abcd", processed_dir=processed_dir)

    record = read_envelope_marker("n-0000000000001-abcd", processed_dir=processed_dir)
    assert record is not None
    assert record["response"] == response


@pytest.mark.asyncio
async def test_drain_hook_inbox_replays_full_envelope_with_promoted_headers(tmp_path: Path) -> None:
    inbox_dir = tmp_path / "hooks" / "inbox"
    inbox_dir.mkdir(parents=True)
    envelope: dict[str, Any] = {
        "schema_version": 1,
        "enqueued_at": "2026-04-16T12:00:00Z",
        "critical": False,
        "response_capability": SUPPORTED_HOOK_RESPONSE_CAPABILITY,
        "hook_type": "session-start",
        "input_data": {"session_id": "sess-123"},
        "source": "claude",
        "headers": {
            "X-Gobby-Project-Id": "proj-123",
            "X-Gobby-Session-Id": "sess-123",
        },
    }
    envelope_path = inbox_dir / "n-0000000000001-abcd.json"
    envelope_path.write_text(json.dumps(envelope))

    mock_response = MagicMock()
    mock_response.status_code = 200
    mock_client = AsyncMock()
    mock_client.post = AsyncMock(return_value=mock_response)
    mock_client.__aenter__ = AsyncMock(return_value=mock_client)
    mock_client.__aexit__ = AsyncMock(return_value=False)

    with (
        patch("gobby.hooks.inbox.httpx.AsyncClient", return_value=mock_client),
    ):
        replayed = await drain_hook_inbox_once(FastAPI(), inbox_dir=inbox_dir)

    assert replayed == 1
    assert not envelope_path.exists()
    assert is_envelope_processed(
        "n-0000000000001-abcd",
        processed_dir=inbox_dir / "processed",
    )
    # Session selector headers are dropped on replay: the operator-token replay
    # is a machine caller, and the envelope body names its session.
    # See tests/hooks/test_inbox_replay_selectors.py.
    mock_client.post.assert_awaited_once_with(
        "/api/hooks/execute",
        json=envelope,
        headers={
            "X-Gobby-Project-Id": "proj-123",
            ENVELOPE_ID_HEADER: "n-0000000000001-abcd",
            "X-Gobby-Hook-Replay": "1",
            "Authorization": "Bearer test-operator-token",
        },
    )


@pytest.mark.asyncio
async def test_drain_hook_inbox_skips_already_processed_envelope(
    tmp_path: Path, caplog: pytest.LogCaptureFixture
) -> None:
    inbox_dir = tmp_path / "hooks" / "inbox"
    inbox_dir.mkdir(parents=True)
    envelope: dict[str, Any] = {
        "schema_version": 1,
        "enqueued_at": "2026-04-16T12:00:00Z",
        "critical": False,
        "response_capability": SUPPORTED_HOOK_RESPONSE_CAPABILITY,
        "hook_type": "session-start",
        "input_data": {"session_id": "sess-123"},
        "source": "claude",
        "headers": {},
    }
    envelope_path = inbox_dir / "n-0000000000001-abcd.json"
    envelope_path.write_text(json.dumps(envelope))
    mark_envelope_processed(
        "n-0000000000001-abcd",
        processed_dir=inbox_dir / "processed",
    )

    mock_client = AsyncMock()
    mock_client.post = AsyncMock()
    mock_client.__aenter__ = AsyncMock(return_value=mock_client)
    mock_client.__aexit__ = AsyncMock(return_value=False)

    with (
        caplog.at_level(logging.DEBUG, logger="gobby.hooks.inbox"),
        patch("gobby.hooks.inbox.httpx.AsyncClient", return_value=mock_client),
    ):
        replayed = await drain_hook_inbox_once(FastAPI(), inbox_dir=inbox_dir)

    assert replayed == 0
    assert not envelope_path.exists()
    assert "Skipping already-processed hook inbox envelope" in caplog.text
    mock_client.post.assert_not_awaited()


@pytest.mark.asyncio
async def test_drain_hook_inbox_skips_fresh_envelope(tmp_path: Path) -> None:
    inbox_dir = tmp_path / "hooks" / "inbox"
    inbox_dir.mkdir(parents=True)
    timestamp_ms = int(datetime.now(UTC).timestamp() * 1000)
    envelope_path = inbox_dir / f"n-{timestamp_ms}-abcd.json"
    envelope_path.write_text(json.dumps(_valid_envelope()))

    mock_client = AsyncMock()
    mock_client.post = AsyncMock()
    mock_client.__aenter__ = AsyncMock(return_value=mock_client)
    mock_client.__aexit__ = AsyncMock(return_value=False)

    with patch("gobby.hooks.inbox.httpx.AsyncClient", return_value=mock_client):
        replayed = await drain_hook_inbox_once(FastAPI(), inbox_dir=inbox_dir)

    assert replayed == 0
    assert envelope_path.exists()
    mock_client.post.assert_not_awaited()


@pytest.mark.asyncio
async def test_drain_hook_inbox_skips_active_processing_marker(tmp_path: Path) -> None:
    inbox_dir = tmp_path / "hooks" / "inbox"
    inbox_dir.mkdir(parents=True)
    envelope_id = "n-0000000000001-abcd"
    envelope_path = inbox_dir / f"{envelope_id}.json"
    envelope_path.write_text(json.dumps(_valid_envelope()))
    claim_envelope_processing(envelope_id, processed_dir=inbox_dir / "processed")

    mock_client = AsyncMock()
    mock_client.post = AsyncMock()
    mock_client.__aenter__ = AsyncMock(return_value=mock_client)
    mock_client.__aexit__ = AsyncMock(return_value=False)

    with patch("gobby.hooks.inbox.httpx.AsyncClient", return_value=mock_client):
        replayed = await drain_hook_inbox_once(FastAPI(), inbox_dir=inbox_dir)

    assert replayed == 0
    assert envelope_path.exists()
    mock_client.post.assert_not_awaited()


@pytest.mark.asyncio
async def test_drain_hook_inbox_retains_live_owner_past_replay_grace(
    tmp_path: Path,
) -> None:
    inbox_dir = tmp_path / "hooks" / "inbox"
    inbox_dir.mkdir(parents=True)
    envelope_id = "n-0000000000001-abcd"
    envelope_path = inbox_dir / f"{envelope_id}.json"
    envelope_path.write_text(json.dumps(_valid_envelope()))
    processed_dir = inbox_dir / "processed"
    claim_envelope_processing(envelope_id, processed_dir=processed_dir)
    marker_path = next(processed_dir.glob("*.json"))
    marker = json.loads(marker_path.read_text(encoding="utf-8"))
    aged = (datetime.now(UTC) - timedelta(seconds=ENVELOPE_REPLAY_GRACE_SECONDS + 1)).isoformat()
    marker["claimed_at"] = aged
    marker["renewed_at"] = aged
    marker["lease_expires_at"] = aged
    marker_path.write_text(json.dumps(marker), encoding="utf-8")

    mock_response = MagicMock()
    mock_response.status_code = 200
    mock_client = AsyncMock()
    mock_client.post = AsyncMock(return_value=mock_response)
    mock_client.__aenter__ = AsyncMock(return_value=mock_client)
    mock_client.__aexit__ = AsyncMock(return_value=False)

    with patch("gobby.hooks.inbox.httpx.AsyncClient", return_value=mock_client):
        replayed = await drain_hook_inbox_once(FastAPI(), inbox_dir=inbox_dir)

    assert replayed == 0
    assert envelope_path.exists()
    mock_client.post.assert_not_awaited()


@pytest.mark.asyncio
async def test_drain_hook_inbox_clears_dead_owner_expired_lease_and_replays(
    tmp_path: Path,
) -> None:
    inbox_dir = tmp_path / "hooks" / "inbox"
    inbox_dir.mkdir(parents=True)
    envelope_id = "n-0000000000001-abcd"
    envelope_path = inbox_dir / f"{envelope_id}.json"
    envelope_path.write_text(json.dumps(_valid_envelope()))
    processed_dir = inbox_dir / "processed"
    claim_envelope_processing(envelope_id, processed_dir=processed_dir)
    marker_path = next(processed_dir.glob("*.json"))
    marker = json.loads(marker_path.read_text(encoding="utf-8"))
    aged = (datetime.now(UTC) - timedelta(seconds=ENVELOPE_REPLAY_GRACE_SECONDS + 1)).isoformat()
    marker["claimed_at"] = aged
    marker["renewed_at"] = aged
    marker["lease_expires_at"] = aged
    marker["owner_pid"] = 2_147_483_646
    marker["owner_create_time"] = 0.0
    marker_path.write_text(json.dumps(marker), encoding="utf-8")

    mock_response = MagicMock()
    mock_response.status_code = 200
    mock_client = AsyncMock()
    mock_client.post = AsyncMock(return_value=mock_response)
    mock_client.__aenter__ = AsyncMock(return_value=mock_client)
    mock_client.__aexit__ = AsyncMock(return_value=False)

    with patch("gobby.hooks.inbox.httpx.AsyncClient", return_value=mock_client):
        replayed = await drain_hook_inbox_once(FastAPI(), inbox_dir=inbox_dir)

    assert replayed == 1
    assert not envelope_path.exists()
    assert is_envelope_processed(envelope_id, processed_dir=processed_dir)
    mock_client.post.assert_awaited_once()


@pytest.mark.asyncio
@pytest.mark.parametrize("status_code", [500, 503])
async def test_drain_hook_inbox_keeps_failed_replay_files(
    tmp_path: Path,
    status_code: int,
) -> None:
    inbox_dir = tmp_path / "hooks" / "inbox"
    inbox_dir.mkdir(parents=True)
    envelope: dict[str, Any] = {
        "schema_version": 1,
        "enqueued_at": "2026-04-16T12:00:00Z",
        "critical": False,
        "response_capability": SUPPORTED_HOOK_RESPONSE_CAPABILITY,
        "hook_type": "session-start",
        "input_data": {},
        "source": "claude",
        "headers": {},
    }
    envelope_path = inbox_dir / "n-0000000000001-abcd.json"
    envelope_path.write_text(json.dumps(envelope))

    mock_response = MagicMock()
    mock_response.status_code = status_code
    mock_client = AsyncMock()
    mock_client.post = AsyncMock(return_value=mock_response)
    mock_client.__aenter__ = AsyncMock(return_value=mock_client)
    mock_client.__aexit__ = AsyncMock(return_value=False)

    with patch("gobby.hooks.inbox.httpx.AsyncClient", return_value=mock_client):
        replayed = await drain_hook_inbox_once(FastAPI(), inbox_dir=inbox_dir)

    assert replayed == 0
    assert envelope_path.exists()


@pytest.mark.asyncio
async def test_drain_hook_inbox_keeps_conflict_replay_files(tmp_path: Path) -> None:
    inbox_dir = tmp_path / "hooks" / "inbox"
    inbox_dir.mkdir(parents=True)
    envelope_path = inbox_dir / "n-0000000000001-abcd.json"
    envelope_path.write_text(json.dumps(_valid_envelope()))

    mock_response = MagicMock()
    mock_response.status_code = 409
    mock_client = AsyncMock()
    mock_client.post = AsyncMock(return_value=mock_response)
    mock_client.__aenter__ = AsyncMock(return_value=mock_client)
    mock_client.__aexit__ = AsyncMock(return_value=False)

    with patch("gobby.hooks.inbox.httpx.AsyncClient", return_value=mock_client):
        replayed = await drain_hook_inbox_once(FastAPI(), inbox_dir=inbox_dir)

    assert replayed == 0
    assert envelope_path.exists()
    mock_client.post.assert_awaited_once()


def test_load_envelope_skips_quarantine_failure_without_raising(
    tmp_path: Path, caplog: pytest.LogCaptureFixture
) -> None:
    inbox_dir = tmp_path / "hooks" / "inbox"
    inbox_dir.mkdir(parents=True)
    envelope_path = inbox_dir / "n-0000000000001-abcd.json"
    envelope_path.write_text("{invalid", encoding="utf-8")

    with caplog.at_level("WARNING"):
        with patch("gobby.hooks.inbox_envelopes.Path.write_text", side_effect=OSError("disk full")):
            envelope = _load_envelope(envelope_path)

    assert envelope is None
    assert envelope_path.exists()
    assert envelope_path.read_text(encoding="utf-8") == "{invalid"
    assert (inbox_dir / "quarantine" / envelope_path.name).exists()
    assert "Skipping hook inbox file" in caplog.text


def test_load_envelope_quarantines_non_utf8_files(tmp_path: Path) -> None:
    inbox_dir = tmp_path / "hooks" / "inbox"
    inbox_dir.mkdir(parents=True)
    envelope_path = inbox_dir / "n-0000000000001-abcd.json"
    envelope_path.write_bytes(b"\xff\xfe\x00bad-json")

    envelope = _load_envelope(envelope_path)

    assert envelope is None
    assert not envelope_path.exists()
    quarantined = inbox_dir / "quarantine" / envelope_path.name
    assert quarantined.read_bytes() == b"\xff\xfe\x00bad-json"
    meta = json.loads((inbox_dir / "quarantine" / f"{envelope_path.name}.meta.json").read_text())
    assert meta["reason"] == "invalid_json"


def test_quarantine_missing_file_is_handled_as_race(
    tmp_path: Path, caplog: pytest.LogCaptureFixture
) -> None:
    inbox_dir = tmp_path / "hooks" / "inbox"
    inbox_dir.mkdir(parents=True)
    envelope_path = inbox_dir / "n-0000000000001-abcd.json"

    with caplog.at_level(logging.WARNING, logger="gobby.hooks.inbox"):
        quarantined = _quarantine_file(envelope_path, reason="invalid_json", detail="missing")

    assert quarantined is True
    assert not [record for record in caplog.records if record.levelno >= logging.WARNING]


def test_compute_sleep_seconds_clamps_negative_jitter() -> None:
    with patch("gobby.hooks.inbox_maintenance._JITTER_RANDOM.uniform", return_value=-10.0):
        assert _compute_sleep_seconds(interval_seconds=5, jitter_seconds=10.0) == 0.0


@pytest.mark.asyncio
async def test_maintenance_replays_and_prunes_on_separate_cadences() -> None:
    now = 0.0

    async def advance(seconds: float) -> None:
        nonlocal now
        now += seconds

    sleep = AsyncMock(side_effect=advance)
    drain = AsyncMock(return_value=0)
    prune = AsyncMock(return_value=0)
    app = object()
    with (
        patch.object(inbox_maintenance, "drain_hook_inbox_once", drain),
        patch.object(inbox_maintenance, "prune_hook_inbox", prune),
        patch.object(inbox_maintenance, "time", SimpleNamespace(monotonic=lambda: now)),
        patch("gobby.hooks.inbox_maintenance.asyncio.sleep", sleep),
    ):
        await inbox_maintenance.drain_hook_inbox_loop(
            app,
            lambda: sleep.await_count >= 4,
            interval_seconds=5,
            jitter_seconds=0,
            prune_interval_seconds=10,
        )
    assert drain.await_count == 5
    assert all(call.args == (app,) for call in drain.await_args_list)
    assert sleep.await_count == 4
    assert all(call.args == (5.0,) for call in sleep.await_args_list)
    assert prune.await_count == 2


def test_release_envelope_processing_claim_allows_retry(tmp_path: Path) -> None:
    processed_dir = tmp_path / "processed"
    envelope_id = "n-0000000000001-retry"
    assert claim_envelope_processing(envelope_id, processed_dir=processed_dir) is not None

    assert release_envelope_processing_claim(envelope_id, processed_dir=processed_dir) is True
    assert read_envelope_marker(envelope_id, processed_dir=processed_dir) is None
    assert claim_envelope_processing(envelope_id, processed_dir=processed_dir) is not None


def test_release_envelope_processing_claim_preserves_finalized_or_absent_marker(
    tmp_path: Path,
) -> None:
    processed_dir = tmp_path / "processed"
    envelope_id = "n-0000000000001-finalized"
    assert claim_envelope_processing(envelope_id, processed_dir=processed_dir) is not None
    token = read_envelope_marker(envelope_id, processed_dir=processed_dir)
    assert token is not None
    owner_token = token.get("owner_token")
    assert isinstance(owner_token, str) and owner_token
    assert (
        finalize_envelope_processed(envelope_id, owner_token, processed_dir=processed_dir) is True
    )

    assert release_envelope_processing_claim(envelope_id, processed_dir=processed_dir) is False
    marker = read_envelope_marker(envelope_id, processed_dir=processed_dir)
    assert marker is not None
    assert marker["status"] == "processed"
    assert release_envelope_processing_claim("", processed_dir=processed_dir) is False


def _below_floor_envelope() -> dict[str, Any]:
    envelope = _valid_envelope()
    envelope.pop("response_capability", None)
    return envelope


def _write_inbox_envelope(inbox_dir: Path, envelope_id: str, envelope: dict[str, Any]) -> Path:
    inbox_dir.mkdir(parents=True, exist_ok=True)
    path = inbox_dir / f"{envelope_id}.json"
    path.write_text(json.dumps(envelope), encoding="utf-8")
    return path


@pytest.mark.asyncio
async def test_below_floor_enqueue_only_is_terminally_quarantined_without_post(
    tmp_path: Path,
) -> None:
    inbox_dir = tmp_path / "hooks" / "inbox"
    envelope_id = "n-0000000000001-below-floor"
    envelope_path = _write_inbox_envelope(inbox_dir, envelope_id, _below_floor_envelope())
    app = FastAPI()
    app.state.hook_manager = MagicMock()

    with patch("gobby.hooks.inbox._post_envelope", new_callable=AsyncMock) as post:
        post.return_value.status_code = 200
        replayed = await drain_hook_inbox_once(app, inbox_dir=inbox_dir, include_fresh=True)

    assert replayed == 1
    post.assert_not_awaited()
    assert not envelope_path.exists()
    quarantined = inbox_dir / "quarantine" / envelope_path.name
    assert quarantined.exists()
    meta = json.loads((inbox_dir / "quarantine" / f"{envelope_path.name}.meta.json").read_text())
    assert meta["reason"] == "below_floor_response_capability"
    assert "quarantined_at" in meta


@pytest.mark.asyncio
async def test_below_floor_quarantine_releases_lease_and_settles_barrier(
    tmp_path: Path,
) -> None:
    inbox_dir = tmp_path / "hooks" / "inbox"
    envelope_id = "n-0000000000001-below-lease"
    envelope_path = _write_inbox_envelope(inbox_dir, envelope_id, _below_floor_envelope())
    processed_dir = inbox_dir / "processed"
    assert claim_envelope_processing(envelope_id, processed_dir=processed_dir) is not None
    app = FastAPI()

    with patch("gobby.hooks.inbox._post_envelope", new_callable=AsyncMock) as post:
        post.return_value.status_code = 200
        barrier = await drain_hook_inbox_barrier(app, inbox_dir)

    post.assert_not_awaited()
    assert barrier.timed_out is False
    assert not envelope_path.exists()
    assert read_envelope_marker(envelope_id, processed_dir=processed_dir) is None


@pytest.mark.asyncio
async def test_repeated_drain_does_not_repost_quarantined_below_floor(tmp_path: Path) -> None:
    inbox_dir = tmp_path / "hooks" / "inbox"
    envelope_id = "n-0000000000001-below-repeat"
    _write_inbox_envelope(inbox_dir, envelope_id, _below_floor_envelope())
    app = FastAPI()

    with patch("gobby.hooks.inbox._post_envelope", new_callable=AsyncMock) as post:
        post.return_value.status_code = 200
        first = await drain_hook_inbox_once(app, inbox_dir=inbox_dir, include_fresh=True)
        second = await drain_hook_inbox_once(app, inbox_dir=inbox_dir, include_fresh=True)

    assert first == 1
    assert second == 0
    post.assert_not_awaited()


def test_quarantine_retention_window_is_a_fixed_positive_constant() -> None:
    import gobby.hooks.quarantine_retention as inbox

    window = getattr(inbox, "HOOK_QUARANTINE_RETENTION_WINDOW", None)
    assert isinstance(window, float)
    assert window > 0


def test_quarantine_prune_retains_inside_and_exact_boundary_deletes_outside(
    tmp_path: Path,
) -> None:
    import gobby.hooks.quarantine_retention as inbox

    prune = getattr(inbox, "prune_hook_quarantine", None)
    assert callable(prune)
    window = inbox.HOOK_QUARANTINE_RETENTION_WINDOW
    inbox_dir = tmp_path / "hooks" / "inbox"
    quarantine = get_hook_quarantine_dir(inbox_dir)
    quarantine.mkdir(parents=True)
    now = 1_700_000_000.0
    cases = {
        "inside.json": now - (window - 1.0),
        "exact.json": now - window,
        "outside.json": now - (window + 1.0),
    }
    for name, quarantined_at in cases.items():
        (quarantine / name).write_text("{}", encoding="utf-8")
        (quarantine / f"{name}.meta.json").write_text(
            json.dumps(
                {
                    "reason": "below_floor_response_capability",
                    "detail": name,
                    "quarantined_at": datetime.fromtimestamp(quarantined_at, tz=UTC).isoformat(),
                }
            ),
            encoding="utf-8",
        )

    result = prune(inbox_dir, now=now)
    assert (quarantine / "inside.json").exists()
    assert (quarantine / "inside.json.meta.json").exists()
    assert (quarantine / "exact.json").exists()
    assert (quarantine / "exact.json.meta.json").exists()
    assert not (quarantine / "outside.json").exists()
    assert not (quarantine / "outside.json.meta.json").exists()
    assert result.deleted >= 2


def test_quarantine_prune_recovers_orphan_payload_and_sidecar(tmp_path: Path) -> None:
    import gobby.hooks.quarantine_retention as inbox

    prune = getattr(inbox, "prune_hook_quarantine", None)
    assert callable(prune)
    window = inbox.HOOK_QUARANTINE_RETENTION_WINDOW
    inbox_dir = tmp_path / "hooks" / "inbox"
    quarantine = get_hook_quarantine_dir(inbox_dir)
    quarantine.mkdir(parents=True)
    now = 1_700_000_000.0
    stale = now - (window + 10.0)
    payload = quarantine / "orphan-payload.json"
    sidecar = quarantine / "orphan-sidecar.json.meta.json"
    payload.write_text("{}", encoding="utf-8")
    sidecar.write_text(
        json.dumps(
            {
                "reason": "below_floor_response_capability",
                "detail": "orphan",
                "quarantined_at": datetime.fromtimestamp(stale, tz=UTC).isoformat(),
            }
        ),
        encoding="utf-8",
    )
    os.utime(payload, (stale, stale))

    prune(inbox_dir, now=now)
    assert not payload.exists()
    assert not sidecar.exists()


class _ReceiptDb:
    """Hub stand-in for the receipt CAS: one owning session and a no-op ambient transaction."""

    def fetchone(self, sql: str, _params: tuple[Any, ...] = ()) -> dict[str, Any] | None:
        if "original_envelope_id" in sql:
            # A full receipt-row read finds no row: the stale or unknown path these tests take.
            return None
        return {"session_id": "recipient-session"}

    def transaction_immediate(self, _lock: object) -> nullcontext[None]:
        return nullcontext()


def _delivery_receipt_envelope() -> dict[str, Any]:
    return {
        "schema_version": 1,
        "kind": "delivery-receipt",
        "enqueued_at": "2026-04-16T12:00:00Z",
        "receipt_id": "11111111-1111-1111-1111-111111111111",
        "original_envelope_id": "n-0000000000001-abcd",
        "delivery_generation": 1,
    }


def _write_named_inbox_envelope(
    inbox_dir: Path,
    *,
    timestamp_ms: int,
    envelope: dict[str, Any],
    suffix: str = "abcd",
) -> Path:
    path = inbox_dir / f"n-{timestamp_ms}-{suffix}.json"
    path.write_text(json.dumps(envelope), encoding="utf-8")
    return path


@pytest.mark.asyncio
async def test_barrier_horizon_skips_live_hook_and_consumes_receipt(tmp_path: Path) -> None:
    inbox_dir = tmp_path / "hooks" / "inbox"
    inbox_dir.mkdir(parents=True)
    live_ts = 2_000
    live = _valid_envelope()
    live["headers"] = {"X-Gobby-Agent-Run-Id": "run-live"}
    live_path = _write_named_inbox_envelope(
        inbox_dir, timestamp_ms=live_ts, envelope=live, suffix="live"
    )
    receipt_path = _write_named_inbox_envelope(
        inbox_dir,
        timestamp_ms=live_ts + 1,
        envelope=_delivery_receipt_envelope(),
        suffix="ack",
    )
    post = AsyncMock(return_value=MagicMock(status_code=200))

    with patch("gobby.hooks.inbox._post_envelope", new=post):
        result = await drain_hook_inbox_barrier(
            FastAPI(),
            inbox_dir,
            restart_horizon_ms=1_500,
        )

    assert result.timed_out is False
    assert result.unresolved_run_ids == ()
    assert result.live_hook_count == 1
    assert result.receipt_count == 0
    assert result.residue_hook_count == 0
    assert live_path.exists()
    assert not receipt_path.exists()
    post.assert_not_awaited()


@pytest.mark.asyncio
async def test_barrier_horizon_times_out_on_pre_horizon_hook(tmp_path: Path) -> None:
    inbox_dir = tmp_path / "hooks" / "inbox"
    inbox_dir.mkdir(parents=True)
    residue = _valid_envelope()
    residue["input_data"] = {"terminal_context": {"gobby_agent_run_id": "run-stale"}}
    residue_path = _write_named_inbox_envelope(
        inbox_dir, timestamp_ms=1_000, envelope=residue, suffix="stale"
    )
    live = _valid_envelope()
    live["headers"] = {"X-Gobby-Agent-Run-Id": "run-live"}
    live_path = _write_named_inbox_envelope(
        inbox_dir, timestamp_ms=2_000, envelope=live, suffix="live"
    )

    with patch(
        "gobby.hooks.inbox._drain_hook_inbox_once_locked",
        new=AsyncMock(return_value=0),
    ):
        result = await drain_hook_inbox_barrier(
            FastAPI(),
            inbox_dir,
            timeout_seconds=0,
            restart_horizon_ms=1_500,
        )

    assert result.timed_out is True
    assert result.unresolved_run_ids == ("run-stale",)
    assert result.residue_hook_count == 1
    assert result.live_hook_count == 1
    assert residue_path.exists()
    assert live_path.exists()


@pytest.mark.asyncio
async def test_barrier_horizon_replays_pre_horizon_and_skips_live(tmp_path: Path) -> None:
    inbox_dir = tmp_path / "hooks" / "inbox"
    inbox_dir.mkdir(parents=True)
    residue = _valid_envelope()
    residue_path = _write_named_inbox_envelope(
        inbox_dir, timestamp_ms=1_000, envelope=residue, suffix="stale"
    )
    live = _valid_envelope()
    live["headers"] = {"X-Gobby-Agent-Run-Id": "run-live"}
    live_path = _write_named_inbox_envelope(
        inbox_dir, timestamp_ms=2_000, envelope=live, suffix="live"
    )
    post = AsyncMock(return_value=MagicMock(status_code=200))

    with patch("gobby.hooks.inbox._post_envelope", new=post):
        result = await drain_hook_inbox_barrier(
            FastAPI(),
            inbox_dir,
            timeout_seconds=1.0,
            restart_horizon_ms=1_500,
        )

    assert result.timed_out is False
    assert result.unresolved_run_ids == ()
    assert not residue_path.exists()
    assert live_path.exists()
    post.assert_awaited_once()
    assert post.await_args is not None
    assert set(post.await_args.kwargs) == {"envelope_id", "app"}
    assert post.await_args.kwargs["envelope_id"] == "n-1000-stale"


@pytest.mark.asyncio
async def test_barrier_extracts_agent_run_id_header_for_residue_only(
    tmp_path: Path,
) -> None:
    inbox_dir = tmp_path / "hooks" / "inbox"
    inbox_dir.mkdir(parents=True)
    residue = _valid_envelope()
    residue["headers"] = {"X-Gobby-Agent-Run-Id": "run-header"}
    _write_named_inbox_envelope(inbox_dir, timestamp_ms=1_000, envelope=residue, suffix="hdr")
    live = _valid_envelope()
    live["headers"] = {"X-Gobby-Agent-Run-Id": "run-live"}
    _write_named_inbox_envelope(inbox_dir, timestamp_ms=2_000, envelope=live, suffix="live")

    with patch(
        "gobby.hooks.inbox._drain_hook_inbox_once_locked",
        new=AsyncMock(return_value=0),
    ):
        result = await drain_hook_inbox_barrier(
            FastAPI(),
            inbox_dir,
            timeout_seconds=0,
            restart_horizon_ms=1_500,
        )

    assert result.timed_out is True
    assert result.unresolved_run_ids == ("run-header",)


def test_load_envelope_accepts_delivery_receipt_without_hook_type(tmp_path: Path) -> None:
    path = tmp_path / "ack.json"
    path.write_text(json.dumps(_delivery_receipt_envelope()), encoding="utf-8")
    loaded = _load_envelope(path)
    assert loaded is not None
    assert loaded["kind"] == "delivery-receipt"
    assert "hook_type" not in loaded


@pytest.mark.asyncio
async def test_drain_consumes_delivery_receipt_without_posting(tmp_path: Path) -> None:
    inbox_dir = tmp_path / "hooks" / "inbox"
    inbox_dir.mkdir(parents=True)
    envelope_path = inbox_dir / "n-0000000000001-abcd.json"
    envelope_path.write_text(json.dumps(_delivery_receipt_envelope()), encoding="utf-8")
    app = FastAPI()

    with patch("gobby.hooks.inbox._post_envelope", new_callable=AsyncMock) as post:
        post.return_value.status_code = 200
        replayed = await drain_hook_inbox_once(app, inbox_dir=inbox_dir, include_fresh=True)

    assert replayed == 1
    assert not envelope_path.exists()
    quarantine = inbox_dir / "quarantine"
    assert not (quarantine / envelope_path.name).exists()
    post.assert_not_awaited()


def test_sweep_consumes_only_well_formed_delivery_receipts(tmp_path: Path) -> None:
    from gobby.hooks.inbox import consume_pending_delivery_receipts

    inbox_dir = tmp_path / "hooks" / "inbox"
    inbox_dir.mkdir(parents=True)
    ack = inbox_dir / "n-0000000000001-ack1.json"
    ack.write_text(json.dumps(_delivery_receipt_envelope()), encoding="utf-8")
    hook_envelope = inbox_dir / "n-0000000000002-hook.json"
    hook_envelope.write_text(
        json.dumps({"schema_version": 1, "hook_type": "Stop", "source": "claude"}),
        encoding="utf-8",
    )
    malformed = inbox_dir / "n-0000000000003-bad.json"
    malformed.write_text("{not json", encoding="utf-8")
    zero_generation = dict(_delivery_receipt_envelope())
    zero_generation["delivery_generation"] = 0
    bad_ack = inbox_dir / "n-0000000000004-bad-ack.json"
    bad_ack.write_text(json.dumps(zero_generation), encoding="utf-8")
    app = FastAPI()
    app.state.database = _ReceiptDb()
    app.state.hook_manager = MagicMock()

    with patch(
        "gobby.storage.hook_receipts.acknowledge_receipt",
        return_value=None,
    ) as acknowledge:
        consumed = consume_pending_delivery_receipts(app, inbox_dir=inbox_dir)

    assert consumed == 1
    acknowledge.assert_called_once()
    assert acknowledge.call_args.kwargs["receipt_id"] == "11111111-1111-1111-1111-111111111111"
    assert acknowledge.call_args.kwargs["delivery_generation"] == 1
    assert not ack.exists()
    # Hook envelopes, malformed files, and invalid acks stay for the drain.
    assert hook_envelope.exists()
    assert malformed.exists()
    assert bad_ack.exists()
    assert not (inbox_dir / "quarantine").exists()


def test_sweep_decodes_a_retained_hook_envelope_once(tmp_path: Path) -> None:
    """A retained envelope is read once, not on every hook's sweep (#23359)."""
    import gobby.hooks.inbox as inbox_module
    from gobby.hooks.inbox import consume_pending_delivery_receipts

    inbox_dir = tmp_path / "hooks" / "inbox"
    inbox_dir.mkdir(parents=True)
    hook_envelope = inbox_dir / "n-0000000000001-hook.json"
    hook_envelope.write_text(
        json.dumps({"schema_version": 1, "hook_type": "Stop", "source": "claude"}),
        encoding="utf-8",
    )
    first_ack = inbox_dir / "n-0000000000002-ack1.json"
    first_ack.write_text(json.dumps(_delivery_receipt_envelope()), encoding="utf-8")
    app = FastAPI()
    app.state.database = _ReceiptDb()
    app.state.hook_manager = MagicMock()
    reads: list[Path] = []
    read_text = Path.read_text

    def counting_read_text(path: Path, *args: Any, **kwargs: Any) -> str:
        reads.append(path)
        return read_text(path, *args, **kwargs)

    with (
        patch("gobby.storage.hook_receipts.acknowledge_receipt", return_value=None),
        patch.object(Path, "read_text", counting_read_text),
    ):
        assert consume_pending_delivery_receipts(app, inbox_dir=inbox_dir) == 1
        second_ack = inbox_dir / "n-0000000000003-ack2.json"
        second_ack.write_text(json.dumps(_delivery_receipt_envelope()), encoding="utf-8")
        assert consume_pending_delivery_receipts(app, inbox_dir=inbox_dir) == 1

    assert [path for path in reads if path.parent == inbox_dir] == [
        hook_envelope,
        first_ack,
        second_ack,
    ]
    assert hook_envelope.exists()
    assert not first_ack.exists()
    assert not second_ack.exists()

    # Once the drain removes the envelope, its path leaves the memo.
    hook_envelope.unlink()
    assert consume_pending_delivery_receipts(app, inbox_dir=inbox_dir) == 0
    assert hook_envelope not in inbox_module._NON_RECEIPT_FILES


def test_sweep_consumes_a_receipt_that_replaced_a_decoded_envelope(tmp_path: Path) -> None:
    """ghook settles an envelope by replacing it with a receipt at the same path."""
    from gobby.hooks.inbox import consume_pending_delivery_receipts

    inbox_dir = tmp_path / "hooks" / "inbox"
    inbox_dir.mkdir(parents=True)
    envelope = inbox_dir / "n-0000000000001-hook.json"
    envelope.write_text(
        json.dumps({"schema_version": 1, "hook_type": "Stop", "source": "claude"}),
        encoding="utf-8",
    )
    app = FastAPI()
    app.state.database = _ReceiptDb()
    app.state.hook_manager = MagicMock()

    with patch("gobby.storage.hook_receipts.acknowledge_receipt", return_value=None):
        assert consume_pending_delivery_receipts(app, inbox_dir=inbox_dir) == 0
        # The same replacement ghook's atomic_write makes: write aside, rename over.
        staged = inbox_dir / "n-0000000000001-hook.json.tmp"
        staged.write_text(json.dumps(_delivery_receipt_envelope()), encoding="utf-8")
        os.replace(staged, envelope)
        assert consume_pending_delivery_receipts(app, inbox_dir=inbox_dir) == 1

    assert not envelope.exists()


def test_sweep_missing_inbox_dir_is_a_noop(tmp_path: Path) -> None:
    from gobby.hooks.inbox import consume_pending_delivery_receipts

    app = FastAPI()
    assert consume_pending_delivery_receipts(app, inbox_dir=tmp_path / "absent") == 0


def test_concurrent_sweeps_and_drain_acknowledge_one_ack_once(
    tmp_path: Path, caplog: pytest.LogCaptureFixture
) -> None:
    from gobby.hooks.inbox import consume_pending_delivery_receipts

    inbox_dir = tmp_path / "hooks" / "inbox"
    inbox_dir.mkdir(parents=True)
    ack = inbox_dir / "n-0000000000001-ack1.json"
    ack.write_text(json.dumps(_delivery_receipt_envelope()), encoding="utf-8")
    app = FastAPI()
    app.state.database = _ReceiptDb()
    app.state.hook_manager = MagicMock()
    # Two per-hook sweeps and the drain all read the ack before any of them
    # consumes it, as concurrent hook requests do in the daemon.
    readers = threading.Barrier(3, timeout=5)
    read_text = Path.read_text

    def read_then_wait(path: Path, *args: Any, **kwargs: Any) -> str:
        text = read_text(path, *args, **kwargs)
        if path == ack:
            readers.wait()
        return text

    def drain() -> int:
        return asyncio.run(drain_hook_inbox_once(app, inbox_dir=inbox_dir))

    with (
        patch.object(Path, "read_text", read_then_wait),
        patch("gobby.hooks.inbox.read_local_api_token", return_value="test-token"),
        # The real CAS commits the first acknowledgement and no-ops the rest.
        patch(
            "gobby.storage.hook_receipts.acknowledge_receipt",
            side_effect=[MagicMock(), None, None],
        ) as acknowledge,
        patch("gobby.hooks.receipt_effects.apply_acknowledged_receipt"),
        patch("gobby.hooks.inbox._mark_carrying_envelopes_processed"),
        caplog.at_level(logging.INFO, logger="gobby.hooks.inbox"),
        ThreadPoolExecutor(max_workers=3) as pool,
    ):
        sweeps = [pool.submit(consume_pending_delivery_receipts, app, inbox_dir) for _ in range(2)]
        drained = pool.submit(drain)
        consumed = [sweep.result() for sweep in sweeps] + [drained.result()]

    assert acknowledge.call_count == 1
    assert sum(consumed) == 1
    assert "stale or unknown" not in caplog.text
    assert [path.name for path in inbox_dir.iterdir() if path.is_file()] == []


async def test_drain_reads_and_acknowledges_receipts_off_the_event_loop(tmp_path: Path) -> None:
    inbox_dir = tmp_path / "hooks" / "inbox"
    inbox_dir.mkdir(parents=True)
    ack = inbox_dir / "n-0000000000001-ack1.json"
    ack.write_text(json.dumps(_delivery_receipt_envelope()), encoding="utf-8")
    app = FastAPI()
    app.state.database = _ReceiptDb()
    app.state.hook_manager = MagicMock()
    loop_thread = threading.get_ident()
    read_on: list[int] = []
    acknowledged_on: list[int] = []

    def load(path: Path) -> dict[str, Any] | None:
        read_on.append(threading.get_ident())
        return _load_envelope(path)

    def acknowledge(*_args: Any, **_kwargs: Any) -> None:
        acknowledged_on.append(threading.get_ident())

    with (
        patch("gobby.hooks.inbox.read_local_api_token", return_value="test-token"),
        patch("gobby.hooks.inbox_envelopes.load_envelope", side_effect=load),
        patch("gobby.storage.hook_receipts.acknowledge_receipt", side_effect=acknowledge),
    ):
        assert await drain_hook_inbox_once(app, inbox_dir=inbox_dir) == 1

    assert len(read_on) == 1
    assert read_on[0] != loop_thread
    assert len(acknowledged_on) == 1
    assert acknowledged_on[0] != loop_thread
    assert not ack.exists()


class _DaemonCrash(BaseException):
    """Stands in for the process dying between the claim rename and the hub CAS."""


@pytest.mark.parametrize("next_consumer", ["sweep", "drain"])
def test_claim_stranded_by_a_crash_is_acknowledged_by_the_next_daemon(
    tmp_path: Path, next_consumer: str
) -> None:
    from gobby.hooks.inbox import (
        consume_pending_delivery_receipts,
    )
    from gobby.hooks.inbox_maintenance import prune_orphaned_inbox_temp_files

    inbox_dir = tmp_path / "hooks" / "inbox"
    inbox_dir.mkdir(parents=True)
    ack = inbox_dir / "n-0000000000001-ack1.json"
    ack.write_text(json.dumps(_delivery_receipt_envelope()), encoding="utf-8")
    app = FastAPI()
    app.state.database = _ReceiptDb()
    app.state.hook_manager = MagicMock()

    with (
        patch("gobby.storage.hook_receipts.acknowledge_receipt", side_effect=_DaemonCrash),
        pytest.raises(_DaemonCrash),
    ):
        consume_pending_delivery_receipts(app, inbox_dir)

    [stranded] = [path for path in inbox_dir.iterdir() if path.is_file()]
    assert stranded.name.startswith(ack.name)
    assert stranded.name.endswith(".claimed.tmp")
    # The daemon stays down past the orphaned-temp retention; the prune must not
    # delete an ack nobody acknowledged.
    stale = datetime.now(UTC).timestamp() - 2 * 60 * 60
    os.utime(stranded, (stale, stale))
    prune_orphaned_inbox_temp_files(inbox_dir)
    assert stranded.exists()

    with (
        patch("gobby.hooks.inbox_envelopes.INBOX_CLAIM_OWNER", "next-daemon"),
        patch("gobby.hooks.inbox.read_local_api_token", return_value="test-token"),
        patch("gobby.storage.hook_receipts.acknowledge_receipt") as acknowledge,
        patch("gobby.hooks.receipt_effects.apply_acknowledged_receipt"),
        patch("gobby.hooks.inbox._mark_carrying_envelopes_processed"),
    ):
        if next_consumer == "sweep":
            consumed = consume_pending_delivery_receipts(app, inbox_dir)
        else:
            consumed = asyncio.run(drain_hook_inbox_once(app, inbox_dir=inbox_dir))

    assert consumed == 1
    acknowledge.assert_called_once_with(
        app.state.database,
        receipt_id="11111111-1111-1111-1111-111111111111",
        delivery_generation=1,
    )
    assert [path.name for path in inbox_dir.iterdir() if path.is_file()] == []


def test_consume_delivery_receipt_applies_pending_message_marks(tmp_path: Path) -> None:
    from gobby.hooks.inbox import _consume_inbox_delivery_receipt
    from gobby.storage.hook_receipts import HookReceipt

    path = tmp_path / "ack.json"
    path.write_text("{}", encoding="utf-8")
    signature = inbox_envelopes.file_signature(path)
    assert signature is not None
    processed_dir = tmp_path / "processed"
    processed_dir.mkdir()
    message_manager = MagicMock()
    app = FastAPI()
    app.state.database = _ReceiptDb()
    app.state.hook_manager = MagicMock()
    app.state.hook_manager._inter_session_msg_manager = message_manager
    receipt = HookReceipt(
        receipt_id="r1",
        original_envelope_id="env-1",
        current_envelope_id="env-1",
        session_id="recipient-session",
        delivery_generation=1,
        state="acknowledged",
        staged_payload={
            "pending_message_ids": ["msg-lossless"],
            "pending_message_session_id": "recipient-session",
        },
    )
    with patch(
        "gobby.storage.hook_receipts.acknowledge_receipt",
        return_value=receipt,
    ):
        _consume_inbox_delivery_receipt(
            app,
            _delivery_receipt_envelope(),
            path,
            "env-1",
            processed_dir=processed_dir,
            expected_signature=signature,
        )

    message_manager.mark_delivered_batch.assert_called_once_with(
        ["msg-lossless"],
        "recipient-session",
    )
    assert not path.exists()


def test_consume_delivery_receipt_restores_the_claim_when_its_ack_raises(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    from gobby.hooks.inbox import _consume_inbox_delivery_receipt
    from gobby.storage.hook_receipts import HookReceipt

    path = tmp_path / "ack.json"
    path.write_text("{}", encoding="utf-8")
    signature = inbox_envelopes.file_signature(path)
    assert signature is not None
    processed_dir = tmp_path / "processed"
    processed_dir.mkdir()
    message_manager = MagicMock()
    app = FastAPI()
    app.state.database = _ReceiptDb()
    app.state.hook_manager = MagicMock()
    app.state.hook_manager._inter_session_msg_manager = message_manager
    receipt = HookReceipt(
        receipt_id="r1",
        original_envelope_id="env-1",
        current_envelope_id="env-1",
        session_id="recipient-session",
        delivery_generation=1,
        state="acknowledged",
        staged_payload={
            "session_variables": {"delivered_once": True},
            "pending_message_ids": ["msg-lossless"],
            "pending_message_session_id": "recipient-session",
        },
    )

    def failing_merge(*_args: Any, **_kwargs: Any) -> bool:
        raise RuntimeError("queue write failed")

    monkeypatch.setattr(SessionVariableManager, "merge_variables", failing_merge)
    with patch("gobby.storage.hook_receipts.acknowledge_receipt", return_value=receipt):
        consumed = _consume_inbox_delivery_receipt(
            app,
            _delivery_receipt_envelope(),
            path,
            "env-1",
            processed_dir=processed_dir,
            expected_signature=signature,
        )

    assert consumed is False
    assert path.exists()
    assert list(processed_dir.iterdir()) == []
    message_manager.mark_delivered_batch.assert_not_called()


def test_consume_delivery_receipt_duplicate_ack_does_not_mark(tmp_path: Path) -> None:
    from gobby.hooks.inbox import _consume_inbox_delivery_receipt

    path = tmp_path / "ack.json"
    path.write_text("{}", encoding="utf-8")
    signature = inbox_envelopes.file_signature(path)
    assert signature is not None
    processed_dir = tmp_path / "processed"
    processed_dir.mkdir()
    message_manager = MagicMock()
    app = FastAPI()
    app.state.database = _ReceiptDb()
    app.state.hook_manager = MagicMock()
    app.state.hook_manager._inter_session_msg_manager = message_manager
    with patch(
        "gobby.storage.hook_receipts.acknowledge_receipt",
        return_value=None,
    ):
        _consume_inbox_delivery_receipt(
            app,
            _delivery_receipt_envelope(),
            path,
            "env-1",
            processed_dir=processed_dir,
            expected_signature=signature,
        )

    message_manager.mark_delivered_batch.assert_not_called()
    assert not path.exists()


def test_quarantine_prune_is_bounded(tmp_path: Path) -> None:
    import gobby.hooks.quarantine_retention as inbox

    prune = getattr(inbox, "prune_hook_quarantine", None)
    assert callable(prune)
    inbox_dir = tmp_path / "hooks" / "inbox"
    quarantine = get_hook_quarantine_dir(inbox_dir)
    quarantine.mkdir(parents=True)
    for index in range(4):
        (quarantine / f"{index}.json").write_text("{}", encoding="utf-8")
        (quarantine / f"{index}.json.meta.json").write_text(
            json.dumps({"reason": "below_floor_response_capability", "detail": str(index)}),
            encoding="utf-8",
        )

    result = prune(inbox_dir, now=1_700_000_000.0, max_entries=2)
    assert result.examined <= 2
    assert result.truncated is True


def _acknowledged_receipt(*, original_envelope_id: str, current_envelope_id: str) -> Any:
    from gobby.storage.hook_receipts import HookReceipt

    return HookReceipt(
        receipt_id="11111111-1111-1111-1111-111111111111",
        original_envelope_id=original_envelope_id,
        current_envelope_id=current_envelope_id,
        session_id="recipient-session",
        delivery_generation=1,
        state="acknowledged",
        staged_payload={},
    )


@pytest.mark.asyncio
async def test_drain_ack_before_original_terminalizes_the_original(tmp_path: Path) -> None:
    """An ack drained ahead of its retained original marks that original processed."""
    from gobby.hooks.envelope_dedupe import get_processed_envelope_dir

    inbox_dir = tmp_path / "hooks" / "inbox"
    inbox_dir.mkdir(parents=True)
    original_id = "n-0000000000002-orig"
    ack = _delivery_receipt_envelope()
    ack["original_envelope_id"] = original_id
    (inbox_dir / "n-0000000000001-ack0.json").write_text(json.dumps(ack), encoding="utf-8")
    original_path = inbox_dir / f"{original_id}.json"
    original_path.write_text(json.dumps(_valid_envelope()), encoding="utf-8")
    app = FastAPI()
    app.state.database = _ReceiptDb()

    with (
        patch(
            "gobby.storage.hook_receipts.acknowledge_receipt",
            return_value=_acknowledged_receipt(
                original_envelope_id=original_id, current_envelope_id=original_id
            ),
        ),
        patch("gobby.hooks.inbox._post_envelope", new_callable=AsyncMock) as post,
    ):
        first = await drain_hook_inbox_once(app, inbox_dir=inbox_dir, include_fresh=True)
        second = await drain_hook_inbox_once(app, inbox_dir=inbox_dir, include_fresh=True)

    post.assert_not_awaited()
    assert first == 1
    assert second == 0
    assert not original_path.exists()
    processed_dir = get_processed_envelope_dir(inbox_dir)
    assert is_envelope_processed(original_id, processed_dir=processed_dir)
    assert is_envelope_processed("n-0000000000001-ack0", processed_dir=processed_dir)


@pytest.mark.asyncio
async def test_drain_original_before_ack_never_replays_the_original(tmp_path: Path) -> None:
    """The original's route marker plus the ack keep the hook from re-executing."""
    from gobby.hooks.envelope_dedupe import get_processed_envelope_dir

    inbox_dir = tmp_path / "hooks" / "inbox"
    inbox_dir.mkdir(parents=True)
    processed_dir = get_processed_envelope_dir(inbox_dir)
    original_id = "n-0000000000001-orig"
    ack = _delivery_receipt_envelope()
    ack["original_envelope_id"] = original_id
    original_path = inbox_dir / f"{original_id}.json"
    original_path.write_text(json.dumps(_valid_envelope()), encoding="utf-8")
    (inbox_dir / "n-0000000000002-ack0.json").write_text(json.dumps(ack), encoding="utf-8")
    mark_envelope_processed(
        original_id,
        response={"continue": True},
        processed_dir=processed_dir,
    )
    app = FastAPI()
    app.state.database = _ReceiptDb()

    with (
        patch(
            "gobby.storage.hook_receipts.acknowledge_receipt",
            return_value=_acknowledged_receipt(
                original_envelope_id=original_id, current_envelope_id="n-0000000000003-next"
            ),
        ),
        patch("gobby.hooks.inbox._post_envelope", new_callable=AsyncMock) as post,
    ):
        replayed = await drain_hook_inbox_once(app, inbox_dir=inbox_dir, include_fresh=True)
        again = await drain_hook_inbox_once(app, inbox_dir=inbox_dir, include_fresh=True)

    post.assert_not_awaited()
    assert replayed == 1
    assert again == 0
    assert not original_path.exists()
    marker = read_envelope_marker(original_id, processed_dir=processed_dir)
    assert marker is not None
    assert marker["status"] == "processed"
    assert marker["response"] == {"continue": True}
    assert is_envelope_processed("n-0000000000003-next", processed_dir=processed_dir)


def test_consume_delivery_receipt_marks_original_and_current_envelopes(tmp_path: Path) -> None:
    from gobby.hooks.inbox import _consume_inbox_delivery_receipt

    path = tmp_path / "ack.json"
    path.write_text("{}", encoding="utf-8")
    signature = inbox_envelopes.file_signature(path)
    assert signature is not None
    processed_dir = tmp_path / "processed"
    processed_dir.mkdir()
    app = FastAPI()
    app.state.database = _ReceiptDb()
    assert claim_envelope_processing("env-processing", processed_dir=processed_dir)

    with patch(
        "gobby.storage.hook_receipts.acknowledge_receipt",
        return_value=_acknowledged_receipt(
            original_envelope_id="env-original", current_envelope_id="env-processing"
        ),
    ):
        _consume_inbox_delivery_receipt(
            app,
            _delivery_receipt_envelope(),
            path,
            "env-ack",
            processed_dir=processed_dir,
            expected_signature=signature,
        )

    assert is_envelope_processed("env-original", processed_dir=processed_dir)
    assert is_envelope_processed("env-ack", processed_dir=processed_dir)
    active = read_envelope_marker("env-processing", processed_dir=processed_dir)
    assert active is not None
    assert active["status"] == "processing"
    assert not path.exists()


def test_consume_delivery_receipt_duplicate_ack_marks_nothing_else(tmp_path: Path) -> None:
    from gobby.hooks.inbox import _consume_inbox_delivery_receipt

    path = tmp_path / "ack.json"
    path.write_text("{}", encoding="utf-8")
    signature = inbox_envelopes.file_signature(path)
    assert signature is not None
    processed_dir = tmp_path / "processed"
    processed_dir.mkdir()
    app = FastAPI()
    app.state.database = _ReceiptDb()
    envelope = _delivery_receipt_envelope()

    with patch("gobby.storage.hook_receipts.acknowledge_receipt", return_value=None):
        _consume_inbox_delivery_receipt(
            app,
            envelope,
            path,
            "env-dup-ack",
            processed_dir=processed_dir,
            expected_signature=signature,
        )

    assert not is_envelope_processed(envelope["original_envelope_id"], processed_dir=processed_dir)
    assert is_envelope_processed("env-dup-ack", processed_dir=processed_dir)


def test_receipt_read_by_six_consumers_is_acknowledged_and_logged_once(
    tmp_path: Path, caplog: pytest.LogCaptureFixture
) -> None:
    """#22866: a receipt that six consumers race for yields at most one line."""
    from gobby.hooks.inbox import consume_pending_delivery_receipts

    inbox_dir = tmp_path / "hooks" / "inbox"
    inbox_dir.mkdir(parents=True)
    ack = inbox_dir / "n-0000000000001-ack1.json"
    ack.write_text(json.dumps(_delivery_receipt_envelope()), encoding="utf-8")
    app = FastAPI()
    app.state.database = _ReceiptDb()
    app.state.hook_manager = MagicMock()
    readers = threading.Barrier(6, timeout=5)
    read_text = Path.read_text

    def read_then_wait(path: Path, *args: Any, **kwargs: Any) -> str:
        text = read_text(path, *args, **kwargs)
        if path == ack:
            readers.wait()
        return text

    with (
        patch.object(Path, "read_text", read_then_wait),
        # Every acknowledgement finds the receipt already stale.
        patch("gobby.storage.hook_receipts.acknowledge_receipt", return_value=None) as acknowledge,
        caplog.at_level(logging.DEBUG, logger="gobby.hooks.inbox"),
        ThreadPoolExecutor(max_workers=6) as pool,
    ):
        sweeps = [pool.submit(consume_pending_delivery_receipts, app, inbox_dir) for _ in range(6)]
        consumed = [sweep.result() for sweep in sweeps]

    stale = [r for r in caplog.records if "stale or unknown" in r.getMessage()]
    assert acknowledge.call_count == 1
    assert sum(consumed) == 1
    assert [r.levelno for r in stale] == [logging.DEBUG]


@pytest.mark.asyncio
async def test_drain_skips_session_after_adapter_timeout_and_replays_others(
    tmp_path: Path,
) -> None:
    """One wedged session costs a pass one adapter timeout, not one per envelope (#24505)."""
    inbox_dir = tmp_path / "hooks" / "inbox"
    paths: dict[str, Path] = {}
    for envelope_id, session_id in (
        ("n-0000000000001-wedged-first", "wedged-session"),
        ("n-0000000000002-wedged-second", "wedged-session"),
        ("n-0000000000003-healthy", "healthy-session"),
    ):
        envelope = _valid_envelope()
        envelope["headers"] = {"X-Gobby-Session-Id": session_id}
        paths[envelope_id] = _write_inbox_envelope(inbox_dir, envelope_id, envelope)
    posted: list[str | None] = []

    async def post(
        envelope: dict[str, Any], *, envelope_id: str | None = None, app: object = None
    ) -> httpx.Response:
        posted.append(envelope_id)
        if envelope["headers"]["X-Gobby-Session-Id"] == "wedged-session":
            return httpx.Response(503, json={"status": "retry", "retry_kind": "adapter_timeout"})
        return httpx.Response(200, json={"continue": True})

    with patch("gobby.hooks.inbox._post_envelope", new=post):
        replayed = await drain_hook_inbox_once(FastAPI(), inbox_dir=inbox_dir, include_fresh=True)

    assert posted == ["n-0000000000001-wedged-first", "n-0000000000003-healthy"]
    assert replayed == 1
    assert paths["n-0000000000001-wedged-first"].exists()
    assert paths["n-0000000000002-wedged-second"].exists()
    assert not paths["n-0000000000003-healthy"].exists()


@pytest.mark.asyncio
async def test_drain_keeps_replaying_session_after_other_503(tmp_path: Path) -> None:
    """Only an adapter timeout marks the session; other retryable 503s replay its next envelope."""
    inbox_dir = tmp_path / "hooks" / "inbox"
    for envelope_id in ("n-0000000000001-first", "n-0000000000002-second"):
        envelope = _valid_envelope()
        envelope["headers"] = {"X-Gobby-Session-Id": "busy-session"}
        _write_inbox_envelope(inbox_dir, envelope_id, envelope)
    posted: list[str | None] = []

    async def post(
        envelope: dict[str, Any], *, envelope_id: str | None = None, app: object = None
    ) -> httpx.Response:
        posted.append(envelope_id)
        return httpx.Response(503, json={"status": "retry", "retry_kind": "preflight_timeout"})

    with patch("gobby.hooks.inbox._post_envelope", new=post):
        replayed = await drain_hook_inbox_once(FastAPI(), inbox_dir=inbox_dir, include_fresh=True)

    assert posted == ["n-0000000000001-first", "n-0000000000002-second"]
    assert replayed == 0
