"""Worker-side replay of the startup ownership wire baseline."""

import asyncio
import json
from pathlib import Path
from types import SimpleNamespace

import pytest
from pydantic import ValidationError

from gobby.servers import uvicorn_shutdown
from gobby.worker import services
from gobby.worker.gate import owner_scope
from gobby.worker.protocol import InitializeBody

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
