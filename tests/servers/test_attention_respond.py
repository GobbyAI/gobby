"""Acceptance tests for structured attention responses."""

from __future__ import annotations

from collections.abc import Awaitable, Callable
from types import SimpleNamespace
from typing import Any, Literal, cast
from unittest.mock import AsyncMock, MagicMock

import pytest
from fastapi import FastAPI
from fastapi.routing import APIRoute
from fastapi.testclient import TestClient

from gobby.agents.detection.registry import DetectionManifestRegistry
from gobby.agents.prompt_detector import PromptDetector
from gobby.app_context import ServiceContainer
from gobby.config.bootstrap import BootstrapConfig
from gobby.hub.caller_scope import bind_caller, reset_caller
from gobby.servers.http import HTTPServer
from gobby.servers.routes.attention import (
    AttentionAnswer,
    AttentionInjectionError,
    AttentionPane,
    _resolve_prompt_detector,
    create_attention_router,
)
from gobby.storage.attention import AttentionState, AttentionStateManager
from gobby.storage.hub.protocol import HubDatabase
from gobby.terminals.runtime import TerminalRuntime
from gobby.utils.machine_id import require_machine_id
from tests.agents.detection_test_support import BundledDetectionRegistry
from tests.terminals.fakes import MachineOwnerRows

DETECTION_REGISTRY = BundledDetectionRegistry()
pytestmark = pytest.mark.unit


async def test_session_attention_resolves_the_detector_from_its_child_run() -> None:
    state = AttentionState(
        entry_id="session:child",
        run_id=None,
        session_id="child",
        attention_id="handoff",
        state=None,
        reason=None,
        kind=None,
        fingerprint=None,
        payload={},
        since=None,
        seen_at=None,
        updated_at="2026-01-01T00:00:00Z",
    )
    row = SimpleNamespace(kind="run", source_id="run-id", session_id="child", provider="claude")
    services = SimpleNamespace(attention_manager=MagicMock(), run_db=AsyncMock(return_value=[row]))
    server = cast(HTTPServer, SimpleNamespace(services=services))

    detector = await _resolve_prompt_detector(server, state, PromptDetector(DETECTION_REGISTRY))

    assert detector is not None and detector.provider_id == "claude"


APPROVAL_PROMPT = (
    "Tool call needs your approval.\n1. Allow / 2. Cancel\nPress Enter to approve this command\n"
)
TEST_USER_ID = "20000000-0000-4000-8000-000000000001"
OTHER_USER_ID = "20000000-0000-4000-8000-000000000002"

AttentionInjector = Callable[[AttentionPane, AttentionAnswer], Awaitable[None]]


class _BindCaller:
    """ASGI wrapper that binds one caller around each request it serves."""

    def __init__(self, app: Any, user_id: str, database: Any) -> None:
        self.app = app
        self.user_id = user_id
        self.database = database

    async def __call__(self, scope: Any, receive: Any, send: Any) -> None:
        token = bind_caller(self.user_id, self.database)
        try:
            await self.app(scope, receive, send)
        finally:
            reset_caller(token)


def _manager(
    temp_db: HubDatabase,
    *,
    events: list[dict[str, object]] | None = None,
) -> AttentionStateManager:
    return AttentionStateManager(
        temp_db,
        event_publisher=events.append if events is not None else None,
        epoch="attention-test",
    )


def _open_prompt(
    manager: AttentionStateManager,
    *,
    entry_id: str = "run:run-1",
    prompt: str = APPROVAL_PROMPT,
) -> AttentionState:
    detector = PromptDetector(DETECTION_REGISTRY, "claude")
    detected = detector.detect_prompt(prompt)
    assert detected is not None
    result = manager.transition(
        entry_id,
        state="blocked",
        run_id="run-1",
        session_id="session-1",
        reason=detected.kind,
        kind="actionable",
        fingerprint=detected.fingerprint,
        payload=detected.to_payload(),
    )
    assert result.current is not None
    return result.current


def _client(
    manager: AttentionStateManager,
    *,
    capture: Callable[[], Awaitable[str | None]],
    injector: AttentionInjector,
) -> TestClient:
    async def run_db(function: Callable[..., Any], *args: Any, **kwargs: Any) -> Any:
        return function(*args, **kwargs)

    async def resolve_pane(_state: AttentionState) -> AttentionPane:
        return AttentionPane(target="%42", capture=capture)

    server = SimpleNamespace(
        services=SimpleNamespace(
            attention_manager=manager,
            agent_lifecycle_monitor=SimpleNamespace(
                prompt_detector=PromptDetector(DETECTION_REGISTRY, "claude")
            ),
            run_db=run_db,
        )
    )
    app = FastAPI()
    app.include_router(
        create_attention_router(
            cast(HTTPServer, server),
            pane_resolver=resolve_pane,
            injector=injector,
        )
    )
    return TestClient(app)


def _request(state: AttentionState, answer: dict[str, object]) -> dict[str, object]:
    assert state.fingerprint is not None
    return {
        "attention_id": state.attention_id,
        "fingerprint": state.fingerprint,
        "answer": answer,
    }


def test_respond_cas_and_recurrence(temp_db: HubDatabase) -> None:
    manager = _manager(temp_db)
    state = _open_prompt(manager)
    pane_output = APPROVAL_PROMPT
    injected: list[AttentionAnswer] = []

    async def capture() -> str:
        return pane_output

    async def inject(_pane: AttentionPane, answer: AttentionAnswer) -> None:
        injected.append(answer)

    with _client(manager, capture=capture, injector=inject) as client:
        stale = client.post(
            f"/api/attention/{state.entry_id}/respond",
            json={**_request(state, {"option": 1}), "attention_id": "retired"},
        )
        assert stale.status_code == 409
        assert stale.json()["detail"] == {
            "code": "stale_episode",
            "attention_id": state.attention_id,
            "fingerprint": state.fingerprint,
        }

        invalid_option = client.post(
            f"/api/attention/{state.entry_id}/respond",
            json=_request(state, {"option": 9}),
        )
        assert invalid_option.status_code == 422

        pane_output = APPROVAL_PROMPT.replace("Allow", "Always allow")
        changed = client.post(
            f"/api/attention/{state.entry_id}/respond",
            json=_request(state, {"option": 1}),
        )
        assert changed.status_code == 409
        assert changed.json()["detail"]["code"] == "prompt_changed"
        assert injected == []

        moved = manager.get(state.entry_id)
        assert moved is not None
        accepted = client.post(
            f"/api/attention/{state.entry_id}/respond",
            json=_request(moved, {"option": 1}),
        )
        assert accepted.status_code == 200
        assert accepted.json() == {"status": "accepted", "entry_id": state.entry_id}
        assert injected[-1].option == 1
        accepted_state = manager.get(state.entry_id)
        assert accepted_state is not None
        assert accepted_state.state is None
        retired = client.post(
            f"/api/attention/{state.entry_id}/respond",
            json=_request(state, {"option": 1}),
        )
        assert retired.status_code == 409
        assert retired.json()["detail"]["code"] == "stale_episode"

        pane_output = APPROVAL_PROMPT
        recurring = _open_prompt(manager)
        assert recurring.attention_id != state.attention_id
        text_response = client.post(
            f"/api/attention/{recurring.entry_id}/respond",
            json=_request(recurring, {"text": "approve literally"}),
        )
        assert text_response.status_code == 200
        assert injected[-1].text == "approve literally"

        invalid_variants = client.post(
            f"/api/attention/{recurring.entry_id}/respond",
            json=_request(recurring, {"text": "yes", "key": "enter"}),
        )
        assert invalid_variants.status_code == 422


def test_prompt_changed_moves_the_episode_to_the_current_pane(temp_db: HubDatabase) -> None:
    # The stored fingerprint is refreshed only by the lifecycle scan (30s), so
    # a 409 that names the stale identity makes every retry fail until then.
    manager = _manager(temp_db)
    state = _open_prompt(manager)
    pane_output = APPROVAL_PROMPT.replace("Allow", "Always allow")
    injected: list[AttentionAnswer] = []

    async def capture() -> str:
        return pane_output

    async def inject(_pane: AttentionPane, answer: AttentionAnswer) -> None:
        injected.append(answer)

    with _client(manager, capture=capture, injector=inject) as client:
        changed = client.post(
            f"/api/attention/{state.entry_id}/respond",
            json=_request(state, {"option": 1}),
        )
        assert changed.status_code == 409
        detail = changed.json()["detail"]
        current = manager.get(state.entry_id)
        assert current is not None
        assert current.state == "blocked"
        assert current.fingerprint == PromptDetector(DETECTION_REGISTRY, "claude").pane_fingerprint(
            pane_output
        )
        assert current.attention_id != state.attention_id
        assert detail == {
            "code": "prompt_changed",
            "attention_id": current.attention_id,
            "fingerprint": current.fingerprint,
        }
        assert injected == []

        retried = client.post(
            f"/api/attention/{state.entry_id}/respond",
            json=_request(current, {"option": 1}),
        )
        assert retried.status_code == 200
        assert injected[-1].option == 1

        reopened = _open_prompt(manager)
        pane_output = "Done.\n"
        gone = client.post(
            f"/api/attention/{reopened.entry_id}/respond",
            json=_request(reopened, {"option": 1}),
        )
        assert gone.status_code == 409
        assert gone.json()["detail"]["code"] == "prompt_changed"
        retired = manager.get(reopened.entry_id)
        assert retired is not None
        assert retired.state is None


def test_respond_routes_through_coordinator_with_cas(
    temp_db: HubDatabase,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    from gobby.terminals.leases import TerminalLeaseRegistry
    from gobby.terminals.write_coordinator import WriteCoordinator, WriteRequest
    from tests.terminals.fakes import (
        FakeRuntime,
        MemoryTerminalStore,
        make_memory_terminal,
        runtime_registry,
    )

    manager = _manager(temp_db)
    state = _open_prompt(manager)
    terminal = make_memory_terminal(backend="native")
    terminal.session_id = "session-1"
    store = MemoryTerminalStore(terminal)
    runtime = FakeRuntime(backend="native", snapshot_text=APPROVAL_PROMPT)
    coordinator = WriteCoordinator(
        store,
        runtime_registry(runtime),
        lease_registry=TerminalLeaseRegistry(daemon_epoch="test-epoch"),
    )
    coordinator_write = AsyncMock(wraps=coordinator.write)

    async def run_db(function: Callable[..., Any], *args: Any, **kwargs: Any) -> Any:
        return function(*args, **kwargs)

    server = SimpleNamespace(
        services=SimpleNamespace(
            attention_manager=manager,
            agent_lifecycle_monitor=SimpleNamespace(
                prompt_detector=PromptDetector(DETECTION_REGISTRY, "claude")
            ),
            session_manager=MagicMock(),
            agent_runner=None,
            config=None,
            run_db=run_db,
            terminal_manager=store,
            terminal_runtime_registry=runtime_registry(runtime),
            write_coordinator=SimpleNamespace(write=coordinator_write),
        )
    )
    app = FastAPI()
    app.include_router(create_attention_router(cast(HTTPServer, server)))

    with TestClient(app) as client:
        accepted = client.post(
            f"/api/attention/{state.entry_id}/respond",
            json=_request(state, {"option": 1}),
        )
        assert accepted.status_code == 200

        assert coordinator_write.await_args is not None
        request = coordinator_write.await_args.args[0]
        assert isinstance(request, WriteRequest)
        assert request.origin == "attention"
        assert runtime.write_log == [("text", "1\n")]

        stale = _open_prompt(manager)
        original_transition_async = manager.transition_async
        replacement: list[AttentionState] = []

        async def change_before_cas(
            database_runner: Callable[..., Awaitable[Any]],
            entry_id: str,
            **kwargs: Any,
        ) -> Any:
            if (
                not replacement
                and kwargs.get("state") is None
                and kwargs.get("expected_attention_id") == stale.attention_id
            ):
                manager.transition(
                    entry_id,
                    state=None,
                    expected_attention_id=stale.attention_id,
                    expected_fingerprint=stale.fingerprint,
                )
                replacement.append(_open_prompt(manager))
            return await original_transition_async(database_runner, entry_id, **kwargs)

        monkeypatch.setattr(manager, "transition_async", change_before_cas)
        refused = client.post(
            f"/api/attention/{stale.entry_id}/respond",
            json=_request(stale, {"option": 1}),
        )

    assert refused.status_code == 409
    assert refused.json()["detail"] == {
        "code": "stale_episode",
        "attention_id": replacement[0].attention_id,
        "fingerprint": replacement[0].fingerprint,
    }
    assert coordinator_write.await_count == 1
    assert runtime.write_log == [("text", "1\n")]

    owned = replacement[0]
    before = manager.get(owned.entry_id)
    assert before is not None
    transitions: list[dict[str, Any]] = []
    previous_transition_async = manager.transition_async

    async def record_transition(
        database_runner: Callable[..., Awaitable[Any]],
        entry_id: str,
        **kwargs: Any,
    ) -> Any:
        transitions.append(kwargs)
        return await previous_transition_async(database_runner, entry_id, **kwargs)

    monkeypatch.setattr(manager, "transition_async", record_transition)
    machines = MachineOwnerRows({require_machine_id(): TEST_USER_ID})
    with TestClient(_BindCaller(app, OTHER_USER_ID, machines)) as other_client:
        denied = other_client.post(
            f"/api/attention/{owned.entry_id}/respond",
            json=_request(owned, {"option": 1}),
        )

    after = manager.get(owned.entry_id)
    assert after is not None
    assert denied.status_code == 403
    assert denied.json()["detail"] == {"code": "machine_not_owned"}
    assert (after.attention_id, after.state, after.payload, after.seen_at) == (
        before.attention_id,
        before.state,
        before.payload,
        before.seen_at,
    )
    assert transitions == []
    assert coordinator_write.await_count == 1
    assert runtime.write_log == [("text", "1\n")]


def test_composer_block_cannot_be_answered_or_retired(temp_db: HubDatabase) -> None:
    manager = _manager(temp_db)
    blocked = manager.transition(
        "session:session-1",
        state="blocked",
        session_id="session-1",
        reason="composer_blocked",
        kind="actionable",
        fingerprint=PromptDetector(DETECTION_REGISTRY, "claude").pane_fingerprint(
            "composer blocked"
        ),
        payload={"message": "release_composer"},
    ).current
    assert blocked is not None
    capture_calls = 0
    injection_calls = 0

    async def capture() -> str:
        nonlocal capture_calls
        capture_calls += 1
        return APPROVAL_PROMPT

    async def inject(_pane: AttentionPane, _answer: AttentionAnswer) -> None:
        nonlocal injection_calls
        injection_calls += 1

    with _client(manager, capture=capture, injector=inject) as client:
        rejected = client.post(
            f"/api/attention/{blocked.entry_id}/respond",
            json=_request(blocked, {"key": "escape"}),
        )
    assert rejected.status_code == 409
    assert rejected.json()["detail"]["code"] == "not_actionable"
    assert capture_calls == 0
    assert injection_calls == 0
    retained = manager.get(blocked.entry_id)
    assert retained is not None
    assert retained.state == "blocked"
    assert retained.attention_id == blocked.attention_id


def test_partial_injection_and_stall_paths(temp_db: HubDatabase) -> None:
    manager = _manager(temp_db)
    detector = PromptDetector(DETECTION_REGISTRY, "claude")
    fingerprint = detector.pane_fingerprint("provider still unavailable")
    stalled = manager.transition(
        "run:run-1",
        state="blocked",
        run_id="run-1",
        session_id="session-1",
        reason="stall",
        kind="non_actionable",
        fingerprint=fingerprint,
        payload=detector.prompt_payload("provider still unavailable", kind="stall").to_payload(),
    ).current
    assert stalled is not None
    failure_stage: Literal["none", "partial"] | None = None
    injection_calls = 0

    async def capture() -> str:
        return APPROVAL_PROMPT

    async def inject(_pane: AttentionPane, _answer: AttentionAnswer) -> None:
        nonlocal injection_calls
        injection_calls += 1
        if failure_stage is not None:
            raise AttentionInjectionError(stage=failure_stage)

    with _client(manager, capture=capture, injector=inject) as client:
        rejected = client.post(
            f"/api/attention/{stalled.entry_id}/respond",
            json=_request(stalled, {"key": "escape"}),
        )
        assert rejected.status_code == 409
        assert rejected.json()["detail"]["code"] == "not_actionable"
        assert injection_calls == 0

        manager.transition(
            stalled.entry_id,
            state=None,
            expected_attention_id=stalled.attention_id,
            expected_fingerprint=stalled.fingerprint,
        )
        actionable = _open_prompt(manager)

        failure_stage = "none"
        failed = client.post(
            f"/api/attention/{actionable.entry_id}/respond",
            json=_request(actionable, {"option": 1}),
        )
        assert failed.status_code == 502
        assert failed.json()["detail"] == {"code": "injection_failed", "stage": "none"}
        retained = manager.get(actionable.entry_id)
        assert retained is not None
        assert retained.attention_id == actionable.attention_id

        failure_stage = "partial"
        partial = client.post(
            f"/api/attention/{actionable.entry_id}/respond",
            json=_request(actionable, {"option": 1}),
        )
        assert partial.status_code == 502
        assert partial.json()["detail"] == {
            "code": "injection_indeterminate",
            "stage": "partial",
        }
        refreshed = manager.get(actionable.entry_id)
        assert refreshed is not None
        assert refreshed.state == "blocked"
        assert refreshed.attention_id != actionable.attention_id


def test_event_driven_option_response(temp_db: HubDatabase) -> None:
    events: list[dict[str, object]] = []
    manager = _manager(temp_db, events=events)
    state = _open_prompt(manager)
    injected: list[AttentionAnswer] = []

    async def capture() -> str:
        return APPROVAL_PROMPT

    async def inject(_pane: AttentionPane, answer: AttentionAnswer) -> None:
        injected.append(answer)

    event = events[-1]
    payload = event["payload"]
    assert isinstance(payload, dict)
    options = payload["options"]
    assert isinstance(options, list)
    selected = options[0]
    assert isinstance(selected, dict)

    with _client(manager, capture=capture, injector=inject) as client:
        response = client.post(
            f"/api/attention/{event['entry_id']}/respond",
            json={
                "attention_id": event["attention_id"],
                "fingerprint": event["fingerprint"],
                "answer": {"option": selected["option"]},
            },
        )

    assert response.status_code == 200
    assert injected[-1].option == selected["option"]
    selected_state = manager.get(state.entry_id)
    assert selected_state is not None
    assert selected_state.state is None


@pytest.mark.parametrize(
    "answer",
    [
        {},
        {"option": 1, "text": "yes"},
        {"option": True},
        {"key": "space"},
        {"text": "contains\ttab"},
        {"text": "é" * 1025},
    ],
)
def test_respond_rejects_invalid_answer_contract(
    temp_db: HubDatabase,
    answer: dict[str, object],
) -> None:
    manager = _manager(temp_db)
    state = _open_prompt(manager)
    injected: list[AttentionAnswer] = []

    async def capture() -> str:
        return APPROVAL_PROMPT

    async def inject(_pane: AttentionPane, resolved: AttentionAnswer) -> None:
        injected.append(resolved)

    with _client(manager, capture=capture, injector=inject) as client:
        response = client.post(
            f"/api/attention/{state.entry_id}/respond",
            json=_request(state, answer),
        )

    assert response.status_code == 422
    assert injected == []


def test_respond_returns_404_for_unknown_entry(temp_db: HubDatabase) -> None:
    manager = _manager(temp_db)
    state = _open_prompt(manager)

    async def capture() -> str:
        return APPROVAL_PROMPT

    async def inject(_pane: AttentionPane, _answer: AttentionAnswer) -> None:
        raise AssertionError("unknown entries must not inject")

    with _client(manager, capture=capture, injector=inject) as client:
        response = client.post(
            "/api/attention/run:missing/respond",
            json=_request(state, {"option": 1}),
        )

    assert response.status_code == 404
    assert response.json()["detail"]["code"] == "attention_not_found"


def test_attention_router_is_registered_in_real_app(temp_db: HubDatabase) -> None:
    services = ServiceContainer(
        database=temp_db,
        session_manager=None,
        task_manager=MagicMock(),
        attention_manager=_manager(temp_db),
        detection_registry=cast(DetectionManifestRegistry, DETECTION_REGISTRY),
    )
    server = HTTPServer(services=services, test_mode=True, bootstrap_config=BootstrapConfig())

    paths = {route.path for route in server.app.routes if isinstance(route, APIRoute)}

    assert "/api/attention/{entry_id}/respond" in paths


def test_attention_router_composes_session_pane_dependencies(
    temp_db: HubDatabase,
) -> None:
    from gobby.terminals import TerminalRuntimeRegistry
    from tests.terminals.fakes import FakeRuntime, MemoryTerminalStore, make_memory_terminal

    manager = _manager(temp_db)
    state = _open_prompt(manager)
    row = make_memory_terminal()
    row.session_id = "session-1"
    store = MemoryTerminalStore(row)
    runtime = FakeRuntime(snapshot_text=APPROVAL_PROMPT)
    registry = TerminalRuntimeRegistry()
    registry.register(cast(TerminalRuntime, runtime))
    injected: list[AttentionAnswer] = []

    async def run_db(function: Callable[..., Any], *args: Any, **kwargs: Any) -> Any:
        return function(*args, **kwargs)

    async def inject(_pane: AttentionPane, answer: AttentionAnswer) -> None:
        injected.append(answer)

    server = SimpleNamespace(
        services=SimpleNamespace(
            attention_manager=manager,
            agent_lifecycle_monitor=SimpleNamespace(
                prompt_detector=PromptDetector(DETECTION_REGISTRY, "claude")
            ),
            session_manager=MagicMock(),
            agent_runner=None,
            config=None,
            run_db=run_db,
            terminal_manager=store,
            terminal_runtime_registry=registry,
        )
    )
    app = FastAPI()
    app.include_router(create_attention_router(cast(HTTPServer, server), injector=inject))

    with TestClient(app) as client:
        response = client.post(
            f"/api/attention/{state.entry_id}/respond",
            json=_request(state, {"option": 1}),
        )

    assert response.status_code == 200
    assert injected[-1].option == 1
