"""Acceptance tests for the attention roster and ordering cursor."""

from __future__ import annotations

import asyncio
import logging
import threading
from collections.abc import Callable, Iterable
from concurrent.futures import ThreadPoolExecutor
from datetime import UTC, datetime
from functools import partial
from itertools import count
from time import perf_counter
from types import SimpleNamespace
from typing import Any, cast

import pytest
from fastapi import FastAPI
from fastapi.testclient import TestClient
from httpx import ASGITransport, AsyncClient

from gobby.agents.prompt_detector import PromptDetector
from gobby.servers.http import HTTPServer
from gobby.servers.routes.attention import AttentionAnswer, AttentionPane, create_attention_router
from gobby.servers.websocket.broadcast import BroadcastMixin
from gobby.sessions.processor import SessionMessageProcessor
from gobby.sessions.transcripts.base import ParsedMessage
from gobby.sessions.turn_lifecycle import TurnEvidence, TurnLifecycleReducer
from gobby.storage.agents import LocalAgentRunManager
from gobby.storage.attention import (
    AttentionOrderingCoordinator,
    AttentionRosterRow,
    AttentionRosterTerminal,
    AttentionState,
    AttentionStateManager,
)
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.sessions import SessionManager
from gobby.storage.sessions._constants import LIVE_SESSION_STATUS_ORDER
from gobby.storage.tasks import LocalTaskManager
from gobby.storage.tasks._transitions import release_task_claim_if_owned
from gobby.storage.terminals import TerminalManager
from gobby.utils.machine_id import require_machine_id
from gobby.workflows.assistant_response_matching import assistant_response_text
from gobby.workflows.state_manager import SessionVariableManager
from tests.agents.detection_test_support import BundledDetectionRegistry

DETECTION_REGISTRY = BundledDetectionRegistry()
pytestmark = pytest.mark.unit
QUESTION_PROMPT = "Would you like to continue?\n❯ 1. Yes\n  2. No\n"


async def _run_db(function: Callable[..., Any], *args: Any, **kwargs: Any) -> Any:
    return function(*args, **kwargs)


def _open(
    manager: AttentionStateManager,
    entry_id: str = "run:run-1",
    run_id: str | None = "run-1",
    session_id: str = "session-1",
) -> AttentionState:
    prompt = PromptDetector(DETECTION_REGISTRY, "claude").detect_prompt(QUESTION_PROMPT)
    assert prompt is not None
    result = manager.transition(
        entry_id,
        state="blocked",
        run_id=run_id,
        session_id=session_id,
        reason=prompt.kind,
        kind="actionable",
        fingerprint=prompt.fingerprint,
        payload=prompt.to_payload(),
    )
    assert result.current is not None
    return result.current


def _server(
    temp_db: HubDatabase,
    manager: AttentionStateManager,
    sessions: list[Any] | None = None,
    capability_resolver: Any | None = None,
) -> SimpleNamespace:
    live_sessions = sessions or []
    config = SimpleNamespace()
    return SimpleNamespace(
        services=SimpleNamespace(
            attention_manager=manager,
            terminal_manager=TerminalManager(temp_db),
            provider_capability_resolver=capability_resolver,
            agent_lifecycle_monitor=SimpleNamespace(
                prompt_detector=PromptDetector(DETECTION_REGISTRY, "claude")
            ),
            session_manager=SimpleNamespace(
                list=lambda **_kwargs: list(live_sessions),
                get=lambda session_id: next(
                    (item for item in live_sessions if item.id == session_id), None
                ),
            ),
            task_manager=SimpleNamespace(get_task=lambda _task_id: None),
            agent_runner=None,
            database=temp_db,
            config=config,
            config_runtime=SimpleNamespace(snapshot=SimpleNamespace(active=config)),
            run_db=_run_db,
        )
    )


def _client(server: SimpleNamespace, **kwargs: Any) -> TestClient:
    app = FastAPI()
    app.include_router(create_attention_router(cast(HTTPServer, server), **kwargs))
    return TestClient(app)


def _roster_run(
    run: Any,
    *,
    terminal: AttentionRosterTerminal | None = None,
    task_ref: str | None = None,
) -> AttentionRosterRow:
    return AttentionRosterRow(
        kind="run",
        source_id=run.id,
        session_id=run.child_session_id,
        lifecycle_status=run.status,
        task_id=run.task_id,
        task_ref=task_ref,
        provider=run.provider,
        model=run.model,
        pid=run.pid,
        updated_at=run.updated_at,
        terminal_context={},
        terminal_id=run.terminal_id,
        terminal=terminal,
    )


def _roster_session(session: Any) -> AttentionRosterRow:
    return AttentionRosterRow(
        kind="session",
        source_id=session.id,
        session_id=session.id,
        lifecycle_status=session.status,
        task_id=None,
        task_ref=None,
        provider=session.source,
        model=session.model,
        pid=None,
        updated_at=session.updated_at,
        terminal_context=session.terminal_context,
        terminal_id=None,
        terminal=AttentionRosterTerminal(
            id=f"terminal-{session.id}",
            backend="native",
            state="live",
            machine_id=require_machine_id(),
            host_epoch="roster-epoch",
            locator={"host_terminal_id": f"host-{session.id}"},
        ),
    )


def test_ordering_coordinator_no_regression(temp_db: HubDatabase) -> None:
    events: list[dict[str, object]] = []
    errors: list[BaseException] = []
    enqueue_entered = threading.Event()
    release_enqueue = threading.Event()
    tracker_lock = threading.Lock()
    active_critical_sections = 0
    max_active_critical_sections = 0

    def enter_critical_section() -> None:
        nonlocal active_critical_sections, max_active_critical_sections
        with tracker_lock:
            active_critical_sections += 1
            max_active_critical_sections = max(
                max_active_critical_sections,
                active_critical_sections,
            )

    def exit_critical_section() -> None:
        nonlocal active_critical_sections
        with tracker_lock:
            active_critical_sections -= 1

    def run_worker(worker: Callable[[], object]) -> None:
        try:
            worker()
        except BaseException as exc:
            errors.append(exc)

    def publish(event: dict[str, object]) -> None:
        enter_critical_section()
        try:
            if event["entry_id"] == "run:first":
                enqueue_entered.set()
                assert release_enqueue.wait(timeout=2)
            events.append(event)
        finally:
            exit_critical_section()

    manager = AttentionStateManager(temp_db, event_publisher=publish, epoch="epoch-a")
    assert isinstance(manager.ordering.lock, asyncio.Lock)
    first = threading.Thread(
        target=lambda: run_worker(lambda: _open(manager, "run:first", "first"))
    )

    def second_transition() -> None:
        _open(manager, "run:second", "second")

    first.start()
    assert enqueue_entered.wait(timeout=2)
    second = threading.Thread(target=lambda: run_worker(second_transition))
    second.start()
    release_enqueue.set()
    first.join(timeout=2)
    second.join(timeout=2)
    assert not first.is_alive()
    assert not second.is_alive()
    assert errors == []
    assert [event["entry_id"] for event in events] == ["run:first", "run:second"]
    assert [event["seq"] for event in events] == [1, 2]

    metadata = {"run:first": {"text": "older"}}
    snapshot_entered = threading.Event()
    release_snapshot = threading.Event()

    def snapshot_metadata() -> dict[str, dict[str, str]]:
        enter_critical_section()
        try:
            snapshot_entered.set()
            assert release_snapshot.wait(timeout=2)
            return {key: dict(value) for key, value in metadata.items()}
        finally:
            exit_critical_section()

    snapshots: list[Any] = []
    roster_thread = threading.Thread(
        target=lambda: run_worker(
            lambda: snapshots.append(manager.snapshot(metadata_snapshot=snapshot_metadata))
        )
    )

    def transition_during_snapshot() -> None:
        cleared = manager.transition("run:first", state=None)
        assert cleared.applied is True
        _open(manager, "run:during-snapshot", "during-snapshot")

    def update_metadata() -> None:
        for text in ("newer", "newest"):
            with manager.ordering.synchronized():
                enter_critical_section()
                try:
                    metadata["run:first"] = {"text": text}
                    manager.ordering.next_seq()
                finally:
                    exit_critical_section()

    roster_thread.start()
    assert snapshot_entered.wait(timeout=2)
    transition_thread = threading.Thread(target=lambda: run_worker(transition_during_snapshot))
    metadata_thread = threading.Thread(target=lambda: run_worker(update_metadata))
    transition_thread.start()
    metadata_thread.start()
    release_snapshot.set()
    roster_thread.join(timeout=2)
    transition_thread.join(timeout=2)
    metadata_thread.join(timeout=2)
    assert not roster_thread.is_alive()
    assert not transition_thread.is_alive()
    assert not metadata_thread.is_alive()
    assert errors == []
    assert max_active_critical_sections == 1
    assert snapshots[0].seq == 2
    assert "run:first" in {state.entry_id for state in snapshots[0].states}
    assert "run:during-snapshot" not in {state.entry_id for state in snapshots[0].states}
    assert snapshots[0].metadata["run:first"] == {"text": "older"}
    cleared = manager.get("run:first")
    assert cleared is not None and cleared.state is None
    assert any(event["entry_id"] == "run:first" and event["state"] is None for event in events)
    assert manager.ordering.seq == 6
    assert metadata["run:first"] == {"text": "newest"}
    assert AttentionStateManager(temp_db, epoch="epoch-b").epoch != manager.epoch


def test_snapshot_filters_null_rows_and_sweeps_legacy_empty_rows(
    temp_db: HubDatabase,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    clock = [1000.0]
    monkeypatch.setattr("gobby.storage.attention.monotonic", lambda: clock[0])
    manager = AttentionStateManager(temp_db, epoch="prune-snapshot")
    manager.transition(
        "session:lifecycle",
        state=None,
        session_id="lifecycle",
        payload={"turn_lifecycle": {"generation": 3}},
    )
    for entry_id in ("run:z", "run:a"):
        _open(manager, entry_id, "approval")
    recent = _open(manager, "run:recent", "recent")
    manager.transition(
        recent.entry_id,
        state=None,
        expected_attention_id=recent.attention_id,
    )
    with temp_db.transaction() as transaction:
        transaction.execute(
            """
            INSERT INTO attention_states (entry_id, attention_id, updated_at)
            SELECT 'run:legacy-' || n, 'legacy-' || n, now() - interval '2 hours'
            FROM generate_series(1, 257) AS n
            """
        )

    clock[0] += 61.0
    first = manager.snapshot()
    remaining = temp_db.fetchone(
        "SELECT COUNT(*) AS count FROM attention_states WHERE state IS NULL AND payload = '{}'::jsonb AND updated_at < now() - interval '1 hour'"
    )
    assert [state.entry_id for state in first.states] == ["run:a", "run:z"]
    assert first.seq == 5
    assert remaining is not None and remaining["count"] == 1
    assert manager.get("session:lifecycle") is not None
    assert manager.get("run:recent") is not None

    second = manager.snapshot()
    remaining = temp_db.fetchone(
        "SELECT COUNT(*) AS count FROM attention_states WHERE state IS NULL AND payload = '{}'::jsonb AND updated_at < now() - interval '1 hour'"
    )
    assert [state.entry_id for state in second.states] == ["run:a", "run:z"]
    assert second.seq == first.seq
    assert remaining is not None and remaining["count"] == 0
    assert manager.get("run:recent") is not None


def test_empty_row_sweep_rechecks_after_quiet_period(
    temp_db: HubDatabase,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    clock = [1000.0]
    monkeypatch.setattr("gobby.storage.attention.monotonic", lambda: clock[0])
    manager = AttentionStateManager(temp_db)
    manager.snapshot()
    with temp_db.transaction() as transaction:
        transaction.execute(
            """
            INSERT INTO attention_states (entry_id, attention_id, updated_at)
            VALUES ('run:old', 'old', now() - interval '2 hours')
            """
        )

    manager.snapshot()
    assert manager.get("run:old") is not None
    clock[0] += 61.0
    manager.snapshot()
    assert manager.get("run:old") is None


def test_mark_seen_episode(temp_db: HubDatabase) -> None:
    events: list[dict[str, object]] = []
    manager = AttentionStateManager(temp_db, event_publisher=events.append, epoch="seen")
    state = _open(manager)
    with _client(_server(temp_db, manager)) as client:
        seen = client.post(
            f"/api/attention/{state.entry_id}/seen", json={"attention_id": state.attention_id}
        )
        stale = client.post(
            f"/api/attention/{state.entry_id}/seen", json={"attention_id": "retired"}
        )
    assert seen.status_code == 200
    current = manager.get(state.entry_id)
    assert current is not None and current.seen_at is not None
    assert events[-1]["seen_at"] == current.seen_at
    assert stale.status_code == 409


def test_interactive_entry_end_to_end(
    temp_db: HubDatabase,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    manager = AttentionStateManager(temp_db, epoch="interactive")
    session_id = "interactive-1"
    state = _open(manager, f"session:{session_id}", None, session_id)
    session = SimpleNamespace(
        id=session_id,
        status="active",
        source="codex",
        model="gpt-5",
        terminal_context={
            "gobby_terminal_id": "21000000-0000-4000-8000-000000000001",
        },
        updated_at=datetime(2026, 7, 21, tzinfo=UTC),
    )

    run = SimpleNamespace(
        id="run-2",
        child_session_id="agent-session-2",
        status="running",
        task_id="task-2",
        provider="claude",
        model="sonnet",
        terminal_id="term-run-2",
        pid=4343,
        updated_at=datetime(2026, 7, 21, 1, tzinfo=UTC),
    )

    injected: list[AttentionAnswer] = []

    async def pane(_state: AttentionState) -> AttentionPane:
        async def capture() -> str:
            return QUESTION_PROMPT

        return AttentionPane(target="interactive-pane", capture=capture)

    async def inject(_pane: AttentionPane, answer: AttentionAnswer) -> None:
        injected.append(answer)

    server = _server(temp_db, manager, [session])
    terminal = AttentionRosterTerminal(
        id="term-run-2",
        backend="native",
        state="orphaned",
        machine_id=require_machine_id(),
        host_epoch=None,
        locator={"host_terminal_id": "host-run-2"},
    )
    monkeypatch.setattr(
        manager,
        "load_roster_rows",
        lambda *_args, **_kwargs: [
            _roster_run(
                run,
                terminal=terminal,
                task_ref="#42",
            ),
            _roster_session(session),
        ],
    )
    server.services.terminal_manager = SimpleNamespace()
    with _client(server, pane_resolver=pane, injector=inject) as client:
        roster = client.get("/api/attention/roster")
        seen = client.post(
            f"/api/attention/{state.entry_id}/seen", json={"attention_id": state.attention_id}
        )
        responded = client.post(
            f"/api/attention/{state.entry_id}/respond",
            json={
                "attention_id": state.attention_id,
                "fingerprint": state.fingerprint,
                "answer": {"option": 1},
            },
        )
    assert roster.status_code == 200
    roster_payload = roster.json()
    entries = {entry["entry_id"]: entry for entry in roster_payload["entries"]}
    entry = entries[state.entry_id]
    run_entry = entries["run:run-2"]
    assert roster_payload["seq"] == 1
    assert entry["attention"]["attention_id"] == state.attention_id
    assert entry["terminal"]["backend"] == "native"
    assert run_entry["terminal"]["terminal_id"] == "term-run-2"
    assert run_entry["terminal"]["state"] == "orphaned"
    assert seen.status_code == 200 and responded.status_code == 200
    assert injected[-1].option == 1


def test_roster_spells_the_model_as_its_provider_prints_it(
    temp_db: HubDatabase,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    manager = AttentionStateManager(temp_db, epoch="model-names")
    session = SimpleNamespace(
        id="session-named",
        status="active",
        source="codex",
        model="gpt-5",
        terminal_context={"gobby_pane_id": "pane-7"},
        updated_at=datetime(2026, 7, 21, tzinfo=UTC),
    )
    run = SimpleNamespace(
        id="run-named",
        child_session_id="agent-session-named",
        status="running",
        task_id=None,
        provider="claude",
        model="sonnet",
        terminal_id=None,
        pid=None,
        updated_at=datetime(2026, 7, 21, 1, tzinfo=UTC),
    )

    monkeypatch.setattr(
        manager,
        "load_roster_rows",
        lambda *_args, **_kwargs: [_roster_run(run), _roster_session(session)],
    )
    catalog = {("codex", "gpt-5"): "GPT-5", ("claude", "sonnet"): "Claude Sonnet 4.5"}
    resolver = SimpleNamespace(
        find_models=lambda provider, models: {
            model: None
            if (provider, model) not in catalog
            else SimpleNamespace(display_name=catalog[(provider, model)])
            for model in models
        }
    )

    with _client(_server(temp_db, manager, [session], resolver)) as client:
        named = client.get("/api/attention/roster")
    with _client(_server(temp_db, manager, [session])) as client:
        unnamed = client.get("/api/attention/roster")

    assert (named.status_code, unnamed.status_code) == (200, 200)
    spelled = {entry["entry_id"]: entry["model_display_name"] for entry in named.json()["entries"]}
    assert spelled == {"session:session-named": "GPT-5", "run:run-named": "Claude Sonnet 4.5"}
    # Without a capability catalog the roster carries the raw model and no display name.
    bare = {entry["entry_id"]: entry for entry in unnamed.json()["entries"]}
    assert bare["session:session-named"]["model"] == "gpt-5"
    assert {entry["model_display_name"] for entry in bare.values()} == {None}


def test_roster_resolves_each_model_name_once_off_the_event_loop(
    temp_db: HubDatabase,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    manager = AttentionStateManager(temp_db, epoch="model-names-off-loop")
    runs = [
        SimpleNamespace(
            id=f"run-{index}",
            child_session_id=f"agent-session-{index}",
            status="running",
            task_id=None,
            provider="claude",
            model=model,
            terminal_id=None,
            pid=None,
            updated_at=datetime(2026, 9, 23, tzinfo=UTC),
        )
        for index, model in enumerate(("sonnet", "opus", "sonnet"))
    ]
    monkeypatch.setattr(
        manager,
        "load_roster_rows",
        lambda *_args, **_kwargs: [_roster_run(run) for run in runs],
    )
    lookups: list[tuple[str, list[str], bool]] = []

    def find_models(provider: str, models: Iterable[str]) -> dict[str, SimpleNamespace]:
        # The live catalog lookup loads the provider's whole snapshot per call.
        try:
            asyncio.get_running_loop()
            on_event_loop = True
        except RuntimeError:
            on_event_loop = False
        requested = sorted(models)
        lookups.append((provider, requested, on_event_loop))
        return {model: SimpleNamespace(display_name=f"Claude {model}") for model in requested}

    server = _server(temp_db, manager, capability_resolver=SimpleNamespace(find_models=find_models))
    server.services.run_db = asyncio.to_thread

    with _client(server) as client:
        response = client.get("/api/attention/roster")

    assert response.status_code == 200
    names = {entry["model_display_name"] for entry in response.json()["entries"]}
    assert names == {"Claude sonnet", "Claude opus"}
    assert lookups == [("claude", ["opus", "sonnet"], False)]


def test_roster_terminal_block(temp_db: HubDatabase) -> None:
    manager = AttentionStateManager(temp_db, epoch="terminal-block")
    server = _server(temp_db, manager)
    with _client(server) as client:
        roster = client.get("/api/attention/roster")
    assert roster.status_code == 200
    for entry in roster.json()["entries"]:
        assert "terminal" in entry


def test_roster_cold_path_is_bounded_and_cursor_invalidates_cache(
    temp_db: HubDatabase,
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
) -> None:
    manager = AttentionStateManager(temp_db, epoch="bounded-cache")
    runs = [
        SimpleNamespace(
            id=f"run-{index}",
            child_session_id=f"session-{index}",
            status="running",
            task_id=f"task-{index}",
            provider="codex",
            model="gpt-5",
            terminal_id=None,
            pid=None,
            updated_at=datetime(2026, 9, 21, tzinfo=UTC),
        )
        for index in range(50)
    ]
    rows = [_roster_run(run, task_ref=f"#{index}") for index, run in enumerate(runs)]
    monkeypatch.setattr(manager, "load_roster_rows", lambda *_args, **_kwargs: rows)
    db_jobs = 0

    async def counted_run_db(function: Callable[..., Any], *args: Any, **kwargs: Any) -> Any:
        nonlocal db_jobs
        db_jobs += 1
        return function(*args, **kwargs)

    server = _server(temp_db, manager)
    server.services.run_db = counted_run_db
    ticks = count()
    monkeypatch.setattr(
        "gobby.servers.routes.attention.perf_counter",
        lambda: next(ticks) / 1000,
    )
    caplog.set_level(logging.DEBUG, logger="gobby.servers.routes.attention")

    with _client(server) as client:
        cold = client.get("/api/attention/roster")
        warm = client.get("/api/attention/roster")
        state = _open(manager)
        invalidated = client.get("/api/attention/roster")
        manager.ordering.epoch = "bounded-cache-next"
        epoch_invalidated = client.get("/api/attention/roster")

    assert (
        cold.status_code
        == warm.status_code
        == invalidated.status_code
        == epoch_invalidated.status_code
        == 200
    )
    assert len(cold.json()["entries"]) == 50
    assert db_jobs == 6
    assert epoch_invalidated.json()["epoch"] == "bounded-cache-next"
    invalidated_entries = {entry["entry_id"]: entry for entry in invalidated.json()["entries"]}
    assert invalidated_entries["run:run-1"]["attention"]["attention_id"] == state.attention_id
    profiles = [
        record.getMessage()
        for record in caplog.records
        if record.getMessage().startswith("Attention roster profile ")
    ]
    assert profiles[0] == (
        "Attention roster profile cache_hit=False entries=50 executor_wait_ms=4.000 "
        "query_ms=2.000 assembly_ms=1.000 total_ms=13.000"
    )
    assert profiles[1] == (
        "Attention roster profile cache_hit=True entries=50 executor_wait_ms=0.000 "
        "query_ms=0.000 assembly_ms=0.000 total_ms=2.000"
    )


@pytest.mark.asyncio
async def test_warm_roster_cache_check_uses_attention_ordering_lock(
    temp_db: HubDatabase,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    class TrackingLock:
        def __init__(self) -> None:
            self.delegate = asyncio.Lock()
            self.entries = 0

        async def __aenter__(self) -> None:
            await self.delegate.acquire()
            self.entries += 1

        async def __aexit__(self, *_args: object) -> None:
            self.delegate.release()

    manager = AttentionStateManager(temp_db, epoch="ordered-cache")
    monkeypatch.setattr(manager, "load_roster_rows", lambda *_args, **_kwargs: [])
    tracking_lock = TrackingLock()
    monkeypatch.setattr(manager.ordering, "_lock", tracking_lock)
    server = _server(temp_db, manager)
    app = FastAPI()
    app.include_router(create_attention_router(cast(HTTPServer, server)))

    async with AsyncClient(transport=ASGITransport(app=app), base_url="http://test") as client:
        cold = await client.get("/api/attention/roster")
        tracking_lock.entries = 0
        warm = await client.get("/api/attention/roster")

    assert cold.status_code == warm.status_code == 200
    assert tracking_lock.entries == 1


@pytest.mark.asyncio
async def test_warm_roster_cache_return_is_ordered_with_worker_thread_mutation(
    temp_db: HubDatabase,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    manager = AttentionStateManager(temp_db, epoch="ordered-cache")
    monkeypatch.setattr(manager, "load_roster_rows", lambda *_args, **_kwargs: [])
    server = _server(temp_db, manager)
    app = FastAPI()
    app.include_router(create_attention_router(cast(HTTPServer, server)))
    cache_checked = threading.Event()
    mutation_entered = threading.Event()
    allow_mutation = threading.Event()
    mutation_done = threading.Event()
    errors: list[BaseException] = []
    mutation_entered_before_return = False

    def mutate_from_worker() -> None:
        try:
            assert cache_checked.wait(timeout=2)
            with manager.ordering.synchronized():
                mutation_entered.set()
                assert allow_mutation.wait(timeout=2)
                _open(manager)
        except BaseException as exc:
            errors.append(exc)
        finally:
            mutation_done.set()

    def pause_after_warm_cache_check(
        _profile: object,
        *,
        cache_hit: bool,
        **_kwargs: object,
    ) -> None:
        nonlocal mutation_entered_before_return
        if not cache_hit:
            return
        cache_checked.set()
        mutation_entered_before_return = mutation_entered.wait(timeout=0.25)
        allow_mutation.set()
        if mutation_entered_before_return:
            assert mutation_done.wait(timeout=2)

    async with AsyncClient(transport=ASGITransport(app=app), base_url="http://test") as client:
        cold = await client.get("/api/attention/roster")
        monkeypatch.setattr(
            "gobby.servers.routes.attention._log_roster_profile",
            pause_after_warm_cache_check,
        )
        worker = threading.Thread(target=mutate_from_worker)
        worker.start()
        warm = await client.get("/api/attention/roster")
        worker.join(timeout=2)
        fresh = await client.get("/api/attention/roster")

    assert not worker.is_alive()
    assert errors == []
    assert not mutation_entered_before_return
    assert cold.status_code == warm.status_code == fresh.status_code == 200
    assert warm.json()["seq"] == cold.json()["seq"] == 0
    assert fresh.json()["seq"] == manager.seq == 1


def test_bounded_roster_query_joins_task_payload(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    session_manager: Any,
) -> None:
    session = session_manager.register(
        external_id="attention-roster-query-parent",
        machine_id=require_machine_id(),
        source="codex",
        project_id=sample_project["id"],
    )
    task = LocalTaskManager(temp_db).create_task(
        project_id=sample_project["id"],
        title="Roster query task",
        validation_criteria="The joined roster query returns this task payload.",
    )
    run = LocalAgentRunManager(temp_db).create(
        parent_session_id=session.id,
        provider="codex",
        model="gpt-5",
        prompt="test",
        task_id=task.id,
    )

    rows = AttentionStateManager(temp_db).load_roster_rows(live_session_statuses=())

    row = next(item for item in rows if item.source_id == run.id)
    assert row.task_id == task.id
    assert row.task_ref == f"#{task.seq_num}"


def test_roster_row_decodes_the_hub_serialized_terminal_json() -> None:
    # The hub row boundary hands JSONB columns over as serialized JSON text.
    row = AttentionRosterRow.from_row(
        {
            "roster_kind": "session",
            "source_id": "session-1",
            "session_id": "session-1",
            "lifecycle_status": "active",
            "provider": "codex",
            "terminal_context": '{"gobby_pane_id":"pane-7"}',
            "terminal_id": "terminal-1",
            "terminal_backend": "native",
            "terminal_state": "live",
            "terminal_machine_id": "machine-1",
            "terminal_host_epoch": "epoch-1",
            "terminal_locator": '{"host_terminal_id":"host-terminal-1"}',
        }
    )

    assert row.terminal_context == {"gobby_pane_id": "pane-7"}
    assert row.terminal is not None
    assert row.terminal.locator == {"host_terminal_id": "host-terminal-1"}


def _live_roster_entry(temp_db: HubDatabase, entry_id: str) -> dict[str, Any]:
    with _client(_server(temp_db, AttentionStateManager(temp_db))) as client:
        response = client.get("/api/attention/roster")
    assert response.status_code == 200
    entries = {entry["entry_id"]: entry for entry in response.json()["entries"]}
    return cast(dict[str, Any], entries[entry_id])


@pytest.mark.parametrize(
    "status",
    ["active", "paused", "awaiting_input", "awaiting_approval", "awaiting_handoff", "interrupted"],
)
def test_running_roster_projects_child_lifecycle_and_definition(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    session_manager: SessionManager,
    status: str,
) -> None:
    child = session_manager.register(
        external_id=f"roster-child-{status}",
        machine_id=require_machine_id(),
        source="codex",
        project_id=sample_project["id"],
    )
    SessionVariableManager(temp_db).set_variable(child.id, "_agent_type", "fixture-worker")
    roster = AttentionStateManager(temp_db)
    rows = roster.load_roster_rows(live_session_statuses=(child.status,))
    session_row = next(row for row in rows if row.kind == "session" and row.session_id == child.id)
    assert session_row.definition == "fixture-worker"

    manager = LocalAgentRunManager(temp_db)
    run = manager.create(
        parent_session_id=child.id,
        child_session_id=child.id,
        provider="codex",
        prompt="test",
        agent_name="fixture-worker",
    )
    manager.start(run.id)
    session_manager.update_session_status(child.id, status)

    entry = _live_roster_entry(temp_db, f"run:{run.id}")
    rows = roster.load_roster_rows(live_session_statuses=(status,))

    assert entry["lifecycle_status"] == status
    assert entry["definition"] == "fixture-worker"
    assert [row.kind for row in rows if row.session_id == child.id] == ["run"]
    stored_run = manager.get(run.id)
    assert stored_run is not None
    assert stored_run.status == "running"


def test_roster_without_child_falls_back_to_run_lifecycle_and_definition(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    session_manager: SessionManager,
) -> None:
    parent = session_manager.register(
        external_id="roster-uninitialized-parent",
        machine_id=require_machine_id(),
        source="codex",
        project_id=sample_project["id"],
    )
    run = LocalAgentRunManager(temp_db).create(
        parent_session_id=parent.id, provider="codex", prompt="test", agent_name="fixture-worker"
    )

    entry = _live_roster_entry(temp_db, f"run:{run.id}")

    assert entry["lifecycle_status"] == run.status
    assert entry["definition"] == "fixture-worker"


def test_roster_names_the_definition_without_placement_titles(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    session_manager: SessionManager,
) -> None:
    child = session_manager.register(
        external_id="roster-legacy-seat",
        machine_id=require_machine_id(),
        source="codex",
        project_id=sample_project["id"],
    )
    SessionVariableManager(temp_db).set_variable(child.id, "_agent_type", "fixture-worker")
    roster = AttentionStateManager(temp_db)
    rows = roster.load_roster_rows(live_session_statuses=(child.status,))
    session_row = next(row for row in rows if row.kind == "session" and row.session_id == child.id)
    assert session_row.definition == "fixture-worker"

    run = LocalAgentRunManager(temp_db).create(
        parent_session_id=child.id,
        child_session_id=child.id,
        provider="codex",
        prompt="test",
        agent_name="fixture-worker",
        resume_metadata_json={"placement": {"title": "Lane 1 Architect"}},
    )

    entry = _live_roster_entry(temp_db, f"run:{run.id}")
    rows = roster.load_roster_rows(live_session_statuses=(child.status,))

    assert entry["definition"] == "fixture-worker"
    assert [row.kind for row in rows if row.session_id == child.id] == ["run"]


def test_roster_run_entries_carry_the_task_title(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    session_manager: Any,
) -> None:
    session = session_manager.register(
        external_id="attention-roster-run-title",
        machine_id=require_machine_id(),
        source="codex",
        project_id=sample_project["id"],
    )
    task = LocalTaskManager(temp_db).create_task(
        project_id=sample_project["id"],
        title="Roster run task",
        validation_criteria="The run entry carries this task title.",
    )
    run = LocalAgentRunManager(temp_db).create(
        parent_session_id=session.id,
        provider="codex",
        model="gpt-5",
        prompt="test",
        task_id=task.id,
    )

    entry = _live_roster_entry(temp_db, f"run:{run.id}")

    assert entry["task"] == {
        "id": task.id,
        "ref": f"#{task.seq_num}",
        "title": "Roster run task",
        "claim_holder": False,
    }


def test_roster_marks_the_claim_holder_among_seats_sharing_a_task(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    session_manager: Any,
) -> None:
    parent = session_manager.register(
        external_id="roster-holder-parent",
        machine_id=require_machine_id(),
        source="codex",
        project_id=sample_project["id"],
    )
    engineer = session_manager.register(
        external_id="roster-holder-engineer",
        machine_id=require_machine_id(),
        source="codex",
        project_id=sample_project["id"],
    )
    reviewer = session_manager.register(
        external_id="roster-holder-reviewer",
        machine_id=require_machine_id(),
        source="codex",
        project_id=sample_project["id"],
    )
    tasks = LocalTaskManager(temp_db)
    task = tasks.create_task(
        project_id=sample_project["id"],
        title="Shared seat task",
        validation_criteria="The roster marks only the claim holder.",
    )
    tasks.claim_task(task.id, engineer.id)
    runs = LocalAgentRunManager(temp_db)
    engineer_run = runs.create(
        parent_session_id=parent.id,
        child_session_id=engineer.id,
        provider="codex",
        model="gpt-5",
        prompt="test",
        task_id=task.id,
    )
    reviewer_run = runs.create(
        parent_session_id=parent.id,
        child_session_id=reviewer.id,
        provider="codex",
        model="gpt-5",
        prompt="test",
        task_id=task.id,
    )

    engineer_entry = _live_roster_entry(temp_db, f"run:{engineer_run.id}")
    reviewer_entry = _live_roster_entry(temp_db, f"run:{reviewer_run.id}")

    assert engineer_entry["task"]["id"] == task.id
    assert engineer_entry["task"]["claim_holder"] is True
    assert reviewer_entry["task"]["id"] == task.id
    assert reviewer_entry["task"]["claim_holder"] is False


def test_roster_session_entries_carry_the_open_claimed_task(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    session_manager: Any,
) -> None:
    session = session_manager.register(
        external_id="attention-roster-claimed-task",
        machine_id=require_machine_id(),
        source="codex",
        project_id=sample_project["id"],
        terminal_context={"gobby_pane_id": "pane-7"},
    )
    terminals = TerminalManager(temp_db)
    pending = terminals.create_pending(
        terminal_id="41000000-0000-4000-8000-000000000004",
        project_id=sample_project["id"],
        backend="native",
        ownership="gobby",
        spawn_key="roster-claimed-task",
        machine_id=require_machine_id(),
        session_id=session.id,
    )
    assert (
        terminals.promote_to_live(
            pending.id,
            locator={"host_terminal_id": "roster-task-host"},
            locator_key="native:roster-epoch:roster-task-host",
            host_epoch="roster-epoch",
        )
        is not None
    )
    tasks = LocalTaskManager(temp_db)
    task = tasks.create_task(
        project_id=sample_project["id"],
        title="Claimed roster task",
        validation_criteria="The session entry carries this task while it is open.",
    )
    tasks.claim_task(task.id, session.id)
    entry_id = f"session:{session.id}"

    assert _live_roster_entry(temp_db, entry_id)["task"] == {
        "id": task.id,
        "ref": f"#{task.seq_num}",
        "title": "Claimed roster task",
        "claim_holder": True,
    }

    tasks.close_task(task.id, closed_in_session_id=session.id)

    assert _live_roster_entry(temp_db, entry_id)["task"] is None


@pytest.mark.parametrize("spawn_task", [False, True])
def test_seat_roster_prefers_live_claim_to_spawn_task(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    session_manager: SessionManager,
    spawn_task: bool,
) -> None:
    session = session_manager.register(
        external_id="roster-seat-claim",
        machine_id=require_machine_id(),
        source="codex",
        project_id=sample_project["id"],
    )
    tasks = LocalTaskManager(temp_db)
    original = tasks.create_task(
        project_id=sample_project["id"],
        title="Spawn-time task",
        validation_criteria="Spawn-time binding remains a fallback for the roster.",
    )
    current = tasks.create_task(
        project_id=sample_project["id"],
        title="Seat's live task",
        validation_criteria="The roster displays this live claim ahead of the spawn binding.",
    )
    run = LocalAgentRunManager(temp_db).create(
        parent_session_id=session.id,
        child_session_id=session.id,
        provider="codex",
        prompt="test",
        task_id=original.id if spawn_task else None,
    )
    tasks.claim_task(current.id, session.id)

    assert _live_roster_entry(temp_db, f"run:{run.id}")["task"] == {
        "id": current.id,
        "ref": f"#{current.seq_num}",
        "title": current.title,
        "claim_holder": True,
    }


@pytest.mark.parametrize("kind", ["run", "session"])
def test_roster_follows_second_claim_even_when_previous_task_is_updated(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    session_manager: SessionManager,
    kind: str,
) -> None:
    session = session_manager.register(
        external_id="roster-seat-second-claim",
        machine_id=require_machine_id(),
        source="codex",
        project_id=sample_project["id"],
        terminal_context={"gobby_pane_id": "pane-7"},
    )
    tasks = LocalTaskManager(temp_db)
    first = tasks.create_task(
        project_id=sample_project["id"],
        title="First claim",
        validation_criteria="The roster initially displays this claim.",
    )
    second = tasks.create_task(
        project_id=sample_project["id"],
        title="Second claim",
        validation_criteria="The roster follows this claim despite updates to the previous task.",
    )
    entry_id = f"session:{session.id}"
    if kind == "run":
        run = LocalAgentRunManager(temp_db).create(
            parent_session_id=session.id,
            child_session_id=session.id,
            provider="codex",
            prompt="test",
            task_id=first.id,
        )
        entry_id = f"run:{run.id}"
    tasks.claim_task(first.id, session.id)
    assert _live_roster_entry(temp_db, entry_id)["task"]["id"] == first.id

    tasks.claim_task(second.id, session.id)
    tasks.update_task(first.id, title="First claim updated later")

    assert _live_roster_entry(temp_db, entry_id)["task"] == {
        "id": second.id,
        "ref": f"#{second.seq_num}",
        "title": second.title,
        "claim_holder": True,
    }


@pytest.mark.asyncio
async def test_roster_p95_stays_below_deadline_with_shared_executor_load(
    temp_db: HubDatabase,
) -> None:
    manager = AttentionStateManager(temp_db, epoch="loaded-roster")
    server = _server(temp_db, manager)
    executor = ThreadPoolExecutor(max_workers=4)
    release = threading.Event()
    entered = [threading.Event() for _ in range(3)]

    def concurrent_db_work(ready: threading.Event) -> None:
        ready.set()
        while not release.is_set():
            temp_db.fetchone("SELECT 1")

    async def executor_run_db(function: Callable[..., Any], *args: Any, **kwargs: Any) -> Any:
        loop = asyncio.get_running_loop()
        return await loop.run_in_executor(executor, partial(function, *args, **kwargs))

    server.services.run_db = executor_run_db
    app = FastAPI()
    app.include_router(create_attention_router(cast(HTTPServer, server)))
    loop = asyncio.get_running_loop()
    blockers = [loop.run_in_executor(executor, concurrent_db_work, ready) for ready in entered]

    try:
        assert await asyncio.to_thread(lambda: all(ready.wait(2) for ready in entered))
        async with AsyncClient(transport=ASGITransport(app=app), base_url="http://test") as client:

            async def fetch() -> float:
                started_at = perf_counter()
                response = await client.get("/api/attention/roster")
                assert response.status_code == 200
                return perf_counter() - started_at

            async with asyncio.timeout(5.0):
                latencies = await asyncio.gather(*(fetch() for _ in range(20)))
    finally:
        release.set()
        await asyncio.gather(*blockers)
        executor.shutdown(wait=True)

    p95 = sorted(latencies)[18]
    assert p95 < 1.0, f"roster p95 {p95:.3f}s exceeded the 1s loaded-test budget"


def test_roster_exposes_provider_error_before_attention_blocks(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    sessions = SessionManager(temp_db)
    session = sessions.register(
        external_id="provider-error-roster",
        machine_id=None,
        source="claude",
        project_id=sample_project["id"],
    )
    session.terminal_context = {"gobby_pane_id": "pane-1"}
    attention = AttentionStateManager(temp_db)
    lifecycle = TurnLifecycleReducer(sessions, attention)
    evidence = TurnEvidence(source="claude", provider_turn_key="provider-turn-1")
    lifecycle.begin_turn(session.id, evidence)
    lifecycle.record_provider_failure(
        session.id,
        error_type="api_error",
        message="API Error: 500 Internal server error",
        retryable=True,
        max_resumes=3,
        evidence=evidence,
    )
    monkeypatch.setattr(
        attention,
        "load_roster_rows",
        lambda *_args, **_kwargs: [_roster_session(session)],
    )
    server = _server(temp_db, attention, [session])
    with _client(server) as client:
        response = client.get("/api/attention/roster")
    assert response.status_code == 200
    entry = response.json()["entries"][0]
    assert entry["attention"] is None
    assert entry["provider_error"]["error_type"] == "api_error"
    assert entry["provider_error"]["message"] == "API Error: 500 Internal server error"
    assert entry["provider_error"]["attempts"] == 1

    for turn in range(2, 5):
        next_evidence = TurnEvidence(source="claude", provider_turn_key=f"provider-turn-{turn}")
        lifecycle.begin_turn(session.id, next_evidence)
        lifecycle.record_provider_failure(
            session.id,
            error_type="api_error",
            message="API Error: 500 Internal server error",
            retryable=True,
            max_resumes=3,
            evidence=next_evidence,
        )
    run = SimpleNamespace(
        id="provider-error-run",
        child_session_id=session.id,
        status="running",
        task_id=None,
        provider="claude",
        model=None,
        terminal_id=None,
        pid=None,
        updated_at=session.updated_at,
    )
    monkeypatch.setattr(
        attention,
        "load_roster_rows",
        lambda *_args, **_kwargs: [_roster_run(run), _roster_session(session)],
    )
    with _client(server) as client:
        run_response = client.get("/api/attention/roster")

    assert run_response.status_code == 200
    run_entries = run_response.json()["entries"]
    assert len(run_entries) == 1
    assert run_entries[0]["entry_id"] == "run:provider-error-run"
    assert run_entries[0]["attention"]["reason"] == "provider_error"
    assert run_entries[0]["provider_error"]["attempts"] == 4


def _roster_by_id(temp_db: HubDatabase) -> dict[str, dict[str, Any]]:
    with _client(_server(temp_db, AttentionStateManager(temp_db))) as client:
        response = client.get("/api/attention/roster")
    assert response.status_code == 200
    return {entry["entry_id"]: entry for entry in response.json()["entries"]}


def _claim_open_task(temp_db: HubDatabase, project_id: str, session_id: str) -> Any:
    tasks = LocalTaskManager(temp_db)
    task = tasks.create_task(
        project_id=project_id,
        title="Assigned to a team member",
        validation_criteria="The assignment stays on the roster while the task is open.",
    )
    tasks.claim_task(task.id, session_id)
    return task


def test_ended_session_holding_an_open_claim_leaves_the_roster(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    session_manager: SessionManager,
) -> None:
    # Josh, 2026-11-09: ended agents must not linger in the sidebar as rows he cannot open.
    session = session_manager.register(
        external_id="roster-ended-claimed-session",
        machine_id=require_machine_id(),
        source="codex",
        project_id=sample_project["id"],
    )
    SessionVariableManager(temp_db).set_variable(session.id, "_agent_type", "fixture-seat")
    _claim_open_task(temp_db, sample_project["id"], session.id)
    session_manager.update_session_status(session.id, "completed")

    roster = _roster_by_id(temp_db)

    assert f"session:{session.id}" not in roster
    assert all(entry["lifecycle_status"] != "dead" for entry in roster.values())


def test_ended_session_without_an_open_claim_leaves_the_roster(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    session_manager: SessionManager,
) -> None:
    session = session_manager.register(
        external_id="roster-ended-unclaimed-session",
        machine_id=require_machine_id(),
        source="codex",
        project_id=sample_project["id"],
    )
    session_manager.update_session_status(session.id, "completed")

    assert f"session:{session.id}" not in _roster_by_id(temp_db)


def test_ended_session_whose_claimed_task_closed_leaves_the_roster(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    session_manager: SessionManager,
) -> None:
    session = session_manager.register(
        external_id="roster-ended-closed-claim-session",
        machine_id=require_machine_id(),
        source="codex",
        project_id=sample_project["id"],
    )
    task = _claim_open_task(temp_db, sample_project["id"], session.id)
    LocalTaskManager(temp_db).close_task(task.id, closed_in_session_id=session.id)
    session_manager.update_session_status(session.id, "completed")

    assert f"session:{session.id}" not in _roster_by_id(temp_db)


def test_ended_run_whose_child_still_holds_a_claim_leaves_the_roster(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    session_manager: SessionManager,
) -> None:
    child = session_manager.register(
        external_id="roster-ended-run-child",
        machine_id=require_machine_id(),
        source="codex",
        project_id=sample_project["id"],
    )
    SessionVariableManager(temp_db).set_variable(child.id, "_agent_type", "fixture-seat")
    _claim_open_task(temp_db, sample_project["id"], child.id)
    manager = LocalAgentRunManager(temp_db)
    run = manager.create(
        parent_session_id=child.id,
        child_session_id=child.id,
        provider="codex",
        prompt="test",
        agent_name="fixture-worker",
    )
    manager.start(run.id)
    manager.complete(run.id)
    session_manager.update_session_status(child.id, "completed")

    roster = _roster_by_id(temp_db)

    assert f"run:{run.id}" not in roster
    assert f"session:{child.id}" not in roster


@pytest.mark.parametrize("ended", [False, True], ids=["running", "ended"])
def test_task_linked_run_without_child_is_listed_only_while_live(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    session_manager: SessionManager,
    ended: bool,
) -> None:
    parent = session_manager.register(
        external_id="roster-run-without-child",
        machine_id=require_machine_id(),
        source="codex",
        project_id=sample_project["id"],
    )
    task = LocalTaskManager(temp_db).create_task(
        project_id=sample_project["id"],
        title="Assigned run without a child session",
        validation_criteria="The run stays visible while its assigned task is open.",
    )
    manager = LocalAgentRunManager(temp_db)
    run = manager.create(
        parent_session_id=parent.id,
        provider="codex",
        prompt="test",
        task_id=task.id,
    )
    manager.start(run.id)
    if ended:
        manager.complete(run.id)

    roster = _roster_by_id(temp_db)

    if ended:
        assert f"run:{run.id}" not in roster
        return
    entry = roster[f"run:{run.id}"]
    assert entry["session_id"] is None
    assert entry["task"]["id"] == task.id
    assert entry["lifecycle_status"] == "running"


def test_ended_run_with_released_claim_leaves_the_roster_while_its_task_is_open(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    session_manager: SessionManager,
) -> None:
    child = session_manager.register(
        external_id="roster-ended-run-released-claim",
        machine_id=require_machine_id(),
        source="codex",
        project_id=sample_project["id"],
    )
    task = _claim_open_task(temp_db, sample_project["id"], child.id)
    manager = LocalAgentRunManager(temp_db)
    run = manager.create(
        parent_session_id=child.id,
        child_session_id=child.id,
        provider="codex",
        prompt="test",
        agent_name="fixture-worker",
        task_id=task.id,
    )
    manager.start(run.id)
    manager.complete(run.id)
    session_manager.update_session_status(child.id, "completed")
    released = release_task_claim_if_owned(temp_db, task.id, expected_owner=child.id)
    assert released is not None
    assert released.claimed_by_session_id is None

    roster = _roster_by_id(temp_db)
    assert f"run:{run.id}" not in roster
    assert f"session:{child.id}" not in roster


def test_ended_run_under_a_live_child_is_not_a_second_row(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    session_manager: SessionManager,
) -> None:
    child = session_manager.register(
        external_id="roster-ended-run-live-child",
        machine_id=require_machine_id(),
        source="codex",
        project_id=sample_project["id"],
    )
    _claim_open_task(temp_db, sample_project["id"], child.id)
    manager = LocalAgentRunManager(temp_db)
    run = manager.create(
        parent_session_id=child.id,
        child_session_id=child.id,
        provider="codex",
        prompt="test",
        agent_name="fixture-worker",
    )
    manager.start(run.id)
    manager.complete(run.id)
    session_manager.update_session_status(child.id, "active")

    roster = _roster_by_id(temp_db)

    assert f"run:{run.id}" not in roster
    assert roster[f"session:{child.id}"]["lifecycle_status"] == "active"


def test_roster_names_the_definition_identity_not_a_stale_display_title(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    session_manager: SessionManager,
) -> None:
    session = session_manager.register(
        external_id="roster-definition-identity",
        machine_id=require_machine_id(),
        source="codex",
        project_id=sample_project["id"],
    )
    variables = SessionVariableManager(temp_db)
    variables.set_variable(session.id, "_agent_type", "fixture-seat")
    # A leftover title variable from before titles were removed names nothing.
    variables.set_variable(session.id, "_definition_title", "default")
    _claim_open_task(temp_db, sample_project["id"], session.id)

    entry = _live_roster_entry(temp_db, f"session:{session.id}")

    assert entry["definition"] == "fixture-seat"
    assert "definition_title" not in entry
    assert "definition_name" not in entry


def test_roster_run_entries_carry_the_status_line_of_their_session(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    session_manager: SessionManager,
) -> None:
    child = session_manager.register(
        external_id="roster-status-line-run",
        machine_id=require_machine_id(),
        source="codex",
        project_id=sample_project["id"],
    )
    session_manager.set_status_line(child.id, "Reviewing the ticker")
    manager = LocalAgentRunManager(temp_db)
    run = manager.create(
        parent_session_id=child.id,
        child_session_id=child.id,
        provider="codex",
        prompt="test",
        agent_name="fixture-worker",
    )
    manager.start(run.id)

    entry = _live_roster_entry(temp_db, f"run:{run.id}")

    assert entry["status_line"] == "Reviewing the ticker"


def test_roster_session_rows_carry_the_status_line_or_null(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    session_manager: SessionManager,
) -> None:
    with_line = session_manager.register(
        external_id="roster-status-line-session",
        machine_id=require_machine_id(),
        source="codex",
        project_id=sample_project["id"],
    )
    bare = session_manager.register(
        external_id="roster-status-line-bare",
        machine_id=require_machine_id(),
        source="codex",
        project_id=sample_project["id"],
    )
    session_manager.set_status_line(with_line.id, "Idle until review lands")

    rows = AttentionStateManager(temp_db).load_roster_rows(
        live_session_statuses=LIVE_SESSION_STATUS_ORDER
    )
    lines = {row.session_id: row.status_line for row in rows if row.kind == "session"}

    assert lines[with_line.id] == "Idle until review lands"
    assert lines[bare.id] is None


def test_roster_rows_without_an_override_carry_the_whole_last_message(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    session_manager: SessionManager,
) -> None:
    talking = session_manager.register(
        external_id="roster-activity-talking",
        machine_id=require_machine_id(),
        source="codex",
        project_id=sample_project["id"],
    )
    stated = session_manager.register(
        external_id="roster-activity-stated",
        machine_id=require_machine_id(),
        source="codex",
        project_id=sample_project["id"],
    )
    message = "Reading the roster query.\n\n  Running the focused tests now."
    session_manager.update_stats(talking.id, last_assistant_content=message)
    session_manager.update_stats(stated.id, last_assistant_content=message)
    session_manager.set_status_line(stated.id, "Waiting on review")
    worker = session_manager.register(
        external_id="roster-activity-worker",
        machine_id=require_machine_id(),
        source="codex",
        project_id=sample_project["id"],
    )
    session_manager.update_stats(worker.id, last_assistant_content=message)
    manager = LocalAgentRunManager(temp_db)
    run = manager.create(
        parent_session_id=worker.id,
        child_session_id=worker.id,
        provider="codex",
        prompt="test",
        agent_name="fixture-worker",
    )
    manager.start(run.id)

    rows = AttentionStateManager(temp_db).load_roster_rows(
        live_session_statuses=LIVE_SESSION_STATUS_ORDER
    )
    lines = {row.session_id: row.status_line for row in rows if row.kind == "session"}

    assert lines[talking.id] == message
    assert lines[stated.id] == "Waiting on review"
    assert [row.kind for row in rows if row.session_id == worker.id] == ["run"]
    assert _live_roster_entry(temp_db, f"run:{run.id}")["status_line"] == message


@pytest.mark.asyncio
async def test_activity_line_event_invalidates_the_roster(monkeypatch: pytest.MonkeyPatch) -> None:
    publisher = BroadcastMixin()
    publisher.clients = {object(): {}}
    publisher.configure_attention_ordering(AttentionOrderingCoordinator(epoch="fixture-epoch"))
    messages: list[dict[str, object]] = []
    published = asyncio.Event()

    async def capture(message: dict[str, object]) -> None:
        messages.append(message)
        published.set()

    monkeypatch.setattr(publisher, "broadcast", capture)

    await publisher.broadcast_session_event("session_activity_line_changed", "session-a")
    await publisher.broadcast_session_event("session_activity_line_changed", "session-b")
    assert not messages
    await asyncio.wait_for(published.wait(), timeout=3.0)

    assert messages == [
        {
            "type": "agent_event",
            "event": "attention_metadata_changed",
            "epoch": "fixture-epoch",
            "seq": 1,
        }
    ]


@pytest.mark.asyncio
async def test_roster_tracks_new_assistant_text_and_expires_overrides(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    session_manager: SessionManager,
    record_property: Callable[[str, object], None],
) -> None:
    session = session_manager.register(
        external_id="roster-transcript",
        machine_id=require_machine_id(),
        source="codex",
        project_id=sample_project["id"],
    )
    processor = SessionMessageProcessor(temp_db, session_manager=session_manager)
    roster = AttentionStateManager(temp_db)
    changes: list[tuple[str, str]] = []
    session_manager.register_session_change_listener(
        lambda event, sid: changes.append((event, sid))
    )
    full_text = "Working on the roster.\n\n" + "é" * 8192 + "\nFinished the latest check."

    def status() -> str | None:
        rows = roster.load_roster_rows(live_session_statuses=LIVE_SESSION_STATUS_ORDER)
        return next(row.status_line for row in rows if row.session_id == session.id)

    def text(index: int, role: str, content: str) -> ParsedMessage:
        return ParsedMessage(
            index=index,
            role=role,
            content=content,
            content_type="text",
            tool_name=None,
            tool_input=None,
            tool_result=None,
            timestamp=datetime.now(UTC),
            raw_json={},
            source="codex",
        )

    assert status() is None
    stats = await processor._process_parsed_batch(
        session.id, [text(0, "assistant", "A preceding block."), text(1, "assistant", full_text)]
    )
    assert status() == full_text
    assert changes.count(("session_activity_line_changed", session.id)) == 1
    assert stats["last_assistant_content"] == full_text[-500:]
    current = session_manager.get(session.id)
    assert current is not None
    assert current.last_assistant_content == full_text
    projected = current.to_dict()
    assert projected["last_assistant_content"] == full_text[-500:]
    assert assistant_response_text(projected, {}) == full_text[-500:]
    runs = LocalAgentRunManager(temp_db)
    run = runs.create(
        parent_session_id=session.id,
        child_session_id=session.id,
        provider="codex",
        prompt="test",
        agent_name="fixture-worker",
    )
    runs.start(run.id)
    with _client(_server(temp_db, roster)) as client:
        response = client.get("/api/attention/roster")
    assert response.status_code == 200
    [entry] = response.json()["entries"]
    assert entry["status_line"] == full_text
    record_property("roster_response_bytes", len(response.content))

    session_manager.set_status_line(session.id, "Waiting on review")
    session_manager.update_stats(session.id, last_assistant_content="Replayed history.")
    await processor._process_parsed_batch(session.id, [text(2, "user", "Continue.")])
    assert status() == "Waiting on review"
    assert changes.count(("session_activity_line_changed", session.id)) == 1
    await processor._process_parsed_batch(session.id, [text(3, "assistant", full_text)])
    assert status() == full_text
    await processor._process_parsed_batch(session.id, [text(4, "assistant", "Review finished.")])
    assert status() == "Review finished."


def test_roster_rows_carry_the_spawning_session(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    session_manager: SessionManager,
) -> None:
    """Every descendant names its spawner, however old its run is among the project's runs."""
    spawner = session_manager.register(
        external_id="roster-parent-spawner",
        machine_id=require_machine_id(),
        source="claude",
        project_id=sample_project["id"],
    )
    seat = session_manager.register(
        external_id="roster-parent-seat",
        machine_id=require_machine_id(),
        source="codex",
        project_id=sample_project["id"],
        parent_session_id=spawner.id,
    )
    worker = session_manager.register(
        external_id="roster-parent-worker",
        machine_id=require_machine_id(),
        source="codex",
        project_id=sample_project["id"],
    )
    manager = LocalAgentRunManager(temp_db)
    run = manager.create(
        parent_session_id=seat.id,
        child_session_id=worker.id,
        provider="codex",
        prompt="test",
        agent_name="fixture-worker",
    )
    manager.start(run.id)

    rows = AttentionStateManager(temp_db).load_roster_rows(
        live_session_statuses=LIVE_SESSION_STATUS_ORDER
    )
    parents = {(row.kind, row.session_id): row.parent_session_id for row in rows}

    assert parents[("session", spawner.id)] is None
    assert parents[("session", seat.id)] == spawner.id
    assert parents[("run", worker.id)] == seat.id
    assert _live_roster_entry(temp_db, f"run:{run.id}")["parent_session_id"] == seat.id
