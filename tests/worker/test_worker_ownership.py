"""Worker-side replay of the startup ownership wire baseline."""

import asyncio
import json
from pathlib import Path
from types import SimpleNamespace

import pytest
from pydantic import ValidationError

from gobby.servers import uvicorn_shutdown
from gobby.worker import services
from gobby.worker.facade import WorkerFacade
from gobby.worker.gate import _ACTIVE, owner_scope
from gobby.worker.phase_ids import InitPhase
from gobby.worker.protocol import InitializeBody
from tests.worker.test_worker_facade import (
    CREDENTIAL,
    GENERATION,
    Trace,
    bind,
    envelope,
    error_code,
    initialize_through,
    make_create,
    send,
)

TRACE = Path(__file__).resolve().parents[1] / "contracts" / "worker_owner_trace.json"


class BoundServer:
    """Expose a listener bind without opening a socket."""

    def __init__(self) -> None:
        self.started = False
        self.release = asyncio.Event()

    async def serve(self) -> None:
        self.started = True
        await self.release.wait()


@pytest.mark.asyncio
async def test_worker_owner_wire_baseline(monkeypatch: pytest.MonkeyPatch) -> None:
    requests = json.loads(TRACE.read_text(encoding="utf-8"))
    for request in requests:
        if request["command"] == "initialize":
            wire_body = request["body"]
            body = InitializeBody.model_validate(wire_body)
            assert body.model_dump(exclude_unset=True) == wire_body
            assert body.check_bundled_content is True
            assert body.sync_bundled is True
            assert body.import_landed is True
    with pytest.raises(ValidationError, match="extra_forbidden"):
        InitializeBody.model_validate({"phase": "runtime_services", "unexpected": True})

    http_start = next(
        request["body"]
        for request in requests
        if request["body"].get("op") == "services.start.http_serve"
    )
    lifespan = tuple(http_start["params"]["lifespan"])
    server = BoundServer()
    worker_services = SimpleNamespace(worker_start_list=None, shutdown_in_progress=False)
    runner = SimpleNamespace(
        _shutdown_requested=False,
        http_server=SimpleNamespace(services=worker_services),
    )
    monkeypatch.setattr(services, "build_worker_server", lambda _runner: server)
    monkeypatch.setattr(
        uvicorn_shutdown, "install_uvicorn_shutdown_filter", lambda _predicate: None
    )
    try:
        with owner_scope(runner):
            result = await services.start_http_serve(lifespan=lifespan)
        assert result == {"entry": "http_serve", "ran": True, "result": {"bound": True}}
        assert worker_services.worker_start_list == frozenset(lifespan)
    finally:
        runner._shutdown_requested = True
        server.release.set()
        if hasattr(runner, "worker_http_task"):
            await runner.worker_http_task


async def _cron_facade() -> tuple[WorkerFacade, list[frozenset[str]]]:
    installed: list[frozenset[str]] = []

    async def runtime_services() -> None:
        gate = _ACTIVE.get()
        assert gate is not None
        installed.append(gate.native_cron_handlers)

    facade = WorkerFacade(
        credential=CREDENTIAL,
        create=make_create(Trace(), steps={InitPhase.RUNTIME_SERVICES: runtime_services}),
    )
    await bind(facade)
    return facade, installed


async def _assert_cron_install(facade: WorkerFacade, installed: list[frozenset[str]]) -> None:
    member = "synthetic-cron-owner"
    body = {"phase": "runtime_services", "native_cron_handlers": [member]}
    reply = await send(facade, envelope("initialize", body))
    if "error" in reply:
        # Settle the parked synthetic create task even when the red rejects the new body.
        await initialize_through(facade, ("runtime_services",))
    assert (reply.get("result", {}).get("status"), installed) == ("ready", [frozenset({member})])


async def _initialize_before_cron(facade: WorkerFacade) -> None:
    await initialize_through(facade, tuple(InitPhase)[:-1])


@pytest.mark.asyncio
async def test_runtime_services_consumes_cron_exclusions_before_registration() -> None:
    facade, installed = await _cron_facade()
    await _initialize_before_cron(facade)
    await _assert_cron_install(facade, installed)


@pytest.mark.asyncio
async def test_malformed_cron_exclusions_refuse_before_permit() -> None:
    facade, installed = await _cron_facade()
    wrong_phase = {"phase": "storage_and_config", "native_cron_handlers": ["synthetic-owner"]}
    assert error_code(await send(facade, envelope("initialize", wrong_phase))) == "invalid_request"
    await _initialize_before_cron(facade)
    for malformed in (None, "synthetic-owner", [7], [""], ["same", "same"]):
        body = {"phase": "runtime_services", "native_cron_handlers": malformed}
        assert error_code(await send(facade, envelope("initialize", body))) == "invalid_request"
        assert installed == []
    await _assert_cron_install(facade, installed)


@pytest.mark.asyncio
async def test_stale_cron_exclusions_refuse_before_permit() -> None:
    facade, installed = await _cron_facade()
    await _initialize_before_cron(facade)
    body = {"phase": "runtime_services", "native_cron_handlers": ["synthetic-owner"]}
    stale = envelope("initialize", body, generation=GENERATION + 1)
    assert error_code(await send(facade, stale)) == "stale_generation"
    assert installed == []
    await _assert_cron_install(facade, installed)
