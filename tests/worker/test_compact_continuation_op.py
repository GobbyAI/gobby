"""Worker contract for Python-owned delivery after a confirmed compact."""

import asyncio
import json
from types import SimpleNamespace
from unittest.mock import Mock

import pytest

from gobby.sessions import compact_continuation
from gobby.utils import machine_id
from gobby.worker.facade import WorkerFacade
from gobby.worker.gate import phase_scope
from gobby.worker.ops import OPS
from gobby.worker.phase_ids import InitPhase
from gobby.worker.protocol import ErrorCode, Response

pytestmark = pytest.mark.unit

OP = "consume_and_schedule_handoff_compact_continuation"
SESSION = "32000000-0000-4000-8000-000000000001"
MACHINE = "32000000-0000-4000-8000-000000000002"
PROJECT = "32000000-0000-4000-8000-000000000003"
OTHER = "32000000-0000-4000-8000-000000000004"
GENERATION = 9
CREDENTIAL = "compact-worker-fixture"

type CompactWorker = tuple[SimpleNamespace, SimpleNamespace, Mock]


async def _invoke(owner: object, params: dict[str, object]) -> Response:
    async def create() -> object:
        for phase in InitPhase:
            async with phase_scope(phase, owner):
                pass
        return owner

    facade = WorkerFacade(credential=CREDENTIAL, ops=OPS, create=create)
    operation = 0

    async def send(command: str, body: object) -> Response:
        nonlocal operation
        operation += 1
        request = {
            "protocol_version": 1,
            "generation": GENERATION,
            "operation_id": f"{GENERATION}:{operation}",
            "command": command,
            "body": body,
        }
        return Response.model_validate_json(await facade.handle(json.dumps(request).encode()))

    handshake = await send("handshake", {"credential": CREDENTIAL})
    assert handshake.error is None, handshake
    for phase in InitPhase:
        initialized = await send("initialize", {"phase": phase.value})
        assert initialized.error is None, initialized
        assert isinstance(initialized.result, dict), initialized
        assert initialized.result.get("status") == "ready", initialized

    return await send("invoke", {"op": OP, "params": params})


@pytest.fixture
async def compact_worker(monkeypatch: pytest.MonkeyPatch) -> CompactWorker:
    row = SimpleNamespace(
        id=SESSION,
        machine_id=MACHINE,
        project_id=PROJECT,
        source="droid",
        external_id="settled-provider-id",
        session_type="terminal",
        status="active",
    )
    database = object()
    owner = SimpleNamespace(
        database=database,
        session_manager=SimpleNamespace(db=database, get=Mock(return_value=row)),
        main_loop=asyncio.get_running_loop(),
        terminal_manager=object(),
        terminal_runtime_registry=object(),
    )
    schedule = Mock()
    monkeypatch.setattr(machine_id, "get_machine_id", lambda: MACHINE)
    monkeypatch.setattr(
        compact_continuation, "consume_and_schedule_handoff_compact_continuation", schedule
    )
    return owner, row, schedule


def _params(source: str = "droid") -> dict[str, object]:
    return {
        "session_id": SESSION,
        "machine_id": MACHINE,
        "project_id": PROJECT,
        "source": source,
        "external_id": "settled-provider-id",
    }


@pytest.mark.parametrize(("source", "scheduled"), [("droid", True), ("grok", False)])
async def test_confirmed_compact_delegates_to_python(
    compact_worker: CompactWorker, source: str, scheduled: bool
) -> None:
    owner, row, schedule = compact_worker
    row.source = source
    schedule.return_value = scheduled

    response = await _invoke(owner, _params(source))

    assert response.error is None, response
    assert response.result == {"scheduled": scheduled}
    owner.session_manager.get.assert_called_once_with(SESSION)
    schedule.assert_called_once_with(
        owner.database,
        pending_session_id=SESSION,
        target_session=row,
        loop=owner.main_loop,
        terminal_manager=owner.terminal_manager,
        terminal_runtime_registry=owner.terminal_runtime_registry,
    )


@pytest.mark.parametrize(
    ("field", "value"),
    [
        ("machine_id", OTHER),
        ("project_id", OTHER),
        ("source", "claude"),
        ("external_id", "pre-compact-provider-id"),
        ("session_type", "web_chat"),
        ("status", "deleted"),
    ],
)
async def test_ineligible_compact_cannot_reach_marker_owner(
    compact_worker: CompactWorker, field: str, value: str
) -> None:
    owner, row, schedule = compact_worker
    setattr(row, field, value)

    response = await _invoke(owner, _params())

    assert response.error is not None
    assert response.error.code == ErrorCode.OP_FAILED
    schedule.assert_not_called()


@pytest.mark.parametrize("extra_field", [{"terminal_context": {}}, {"source": ["droid"]}])
async def test_compact_request_rejects_undeclared_or_untyped_inputs(
    compact_worker: CompactWorker, extra_field: dict[str, object]
) -> None:
    owner, _, schedule = compact_worker

    response = await _invoke(owner, _params() | extra_field)

    assert response.error is not None
    assert response.error.code == ErrorCode.INVALID_REQUEST
    owner.session_manager.get.assert_not_called()
    schedule.assert_not_called()


async def test_agreeing_foreign_row_and_request_are_refused(compact_worker: CompactWorker) -> None:
    owner, row, schedule = compact_worker
    row.machine_id = OTHER

    response = await _invoke(owner, _params() | {"machine_id": OTHER})

    assert response.error is not None
    assert response.error.code == ErrorCode.OP_FAILED
    schedule.assert_not_called()
