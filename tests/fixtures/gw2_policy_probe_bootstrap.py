"""Record every policy op and every before-tool pass of the genuine runner, for the gateway tests.

The full-daemon harness runs this script in the backend argv in place of
``readiness_bootstrap.py``, which it then runs unchanged. Before the runner starts it wraps the
worker's policy run (``run_policy``, which both the ``mcp_tool_policy`` op and the private HTTP
policy pass reach), the proxy service's before-tool pass, the external dispatch
and the compatibility endpoint's dispatch project, and appends one JSON line per event to
``<home>/gw2-policy.jsonl``:

- ``{"event": "op", "phase", "resolve", "server_name", "tool_name"}`` when the op is invoked;
- ``{"event": "op_reply", "phase", "decision", "server_name", "tool_name",
  "effective_session_id", "dispatch_project_id", "ticketed"}`` when it answers;
- ``{"event": "pass", "in_op"}`` when a before-tool pass runs, with ``in_op`` true only for a
  pass the op itself runs, so any other pass (for example one Python's own ``/mcp`` or the
  compatibility endpoint runs) is visible as ``in_op`` false;
- ``{"event": "dispatch", "server_id", "tool_name"}`` when an external tool is called;
- ``{"event": "endpoint_project", "project_id"}`` when the compatibility endpoint derives the
  project a call dispatches in;
- ``{"event": "resolved_project", "project_id"}`` when Python's own dispatch looks an external
  server up, with the project it looks in;
- ``{"event": "context_request"}`` and ``{"event": "call_request"}`` when a caller-context
  request or a call reaches the compatibility endpoint's gate, before any check of it, so a
  refused one is recorded too. They hold nothing of the request.

What reaches Python at all goes to its own file, ``<home>/gw2-backend.jsonl``, so the policy log
holds policy events only:

- ``{"event": "request", "method", "path"}`` when the backend receives an HTTP request under
  ``/api/mcp/``;
- ``{"event": "internal_call", "server_name", "tool_name"}`` when an internal registry runs a
  tool;
- ``{"event": "dream_planner"}`` when the memory dream asks its model while a recorded answer
  exists.

It also gives the tests what they need to drive the backend directly and to observe it:

- the per-boot front-door secret, written to ``<home>/gw2-front-door-secret``;
- ``<home>/gw2-worker-attached``, written when the first ``periodic.*`` op reaches a ready
  worker. The daemon runs the worker's start list over the handshake link, then publishes the
  worker exchange, and only then does its periodic driver send ops on that exchange. So the
  file means a call's policy pass can be evaluated. The front door answers its readiness
  probe long before that, so the harness waits for this file instead;
- a synthetic internal registry, ``fixture-probes``, whose tools report the daemon-execution
  flag and the bound caller, and run the machine-ownership check;
- a synthetic repairer for the ``fixture-repaired`` server: Python's real schema repair
  against ``tests/fixtures/gw2_repair_spec.json``;
- a target replacement: a before op for ``echo_payload`` whose payload is
  :data:`REPLACE_PAYLOAD` removes the decided server and adds it again under the same name
  after the allow is issued and before it is answered;
- a held allow: a before op whose payload is :data:`HOLD_PAYLOAD` writes the worker's process
  id to ``<home>/gw2-op-held`` once the allow is decided, then waits before answering, so the
  test can replace the worker while it holds the decision;
- a recorded model for the memory dream: once ``<home>/gw2-dream-answer.json`` exists, the
  planner gets that answer after the test has written ``<home>/gw2-dream-release``.
"""

from __future__ import annotations

import asyncio
import contextvars
import functools
import json
import os
import sys
import threading
import time
from collections.abc import Callable
from dataclasses import replace
from pathlib import Path
from typing import Any
from unittest.mock import patch

REPO = Path(__file__).resolve().parents[2]
LOG = "gw2-policy.jsonl"
BACKEND_LOG = "gw2-backend.jsonl"
PROOF_FILE = "gw2-front-door-secret"
PROBES = "fixture-probes"
REPAIRED = "fixture-repaired"
REPAIR_SPEC = REPO / "tests" / "fixtures" / "gw2_repair_spec.json"
REPLACE_PAYLOAD = "replace the target after the allow"
HOLD_PAYLOAD = "hold the op until the worker is replaced"
HELD = "gw2-op-held"
ATTACHED = "gw2-worker-attached"
DREAM_ANSWER = "gw2-dream-answer.json"
DREAM_RELEASE = "gw2-dream-release"
# Shorter than the gateway's preflight deadline, longer than a worker replacement takes.
HOLD_SECONDS = 20

_IN_OP: contextvars.ContextVar[bool] = contextvars.ContextVar("gw2_in_op", default=False)


def _append(home: Path, record: dict[str, Any], name: str = LOG) -> None:
    with (home / name).open("a", encoding="utf-8") as log:
        log.write(json.dumps(record) + "\n")


def _caller() -> dict[str, Any]:
    from gobby.hub.caller_scope import current_caller
    from gobby.utils.session_context import is_daemon_execution

    scope = current_caller()
    return {
        "daemon_execution": is_daemon_execution(),
        "caller_bound": scope is not None,
        "caller_user": None if scope is None else scope.user_id,
    }


def _ownership_probe(home: Path, server: str, tool: str) -> Callable[[], dict[str, Any]]:
    def invoke() -> dict[str, Any]:
        _append(home, {"event": "ownership_probe", "server_name": server, "tool_name": tool})
        return _caller()

    return invoke


def _probe_registry(home: Path) -> Any:
    from gobby.hub.caller_scope import require_machine_owned
    from gobby.hub.node_client import NodeCommandError
    from gobby.mcp_proxy.tools.internal import InternalToolRegistry

    registry = InternalToolRegistry(PROBES, "Synthetic probes for the gateway harness")

    def machine_owned_probe(machine_id: str) -> dict[str, Any]:
        seen = _caller()
        try:
            require_machine_owned(machine_id)
        except NodeCommandError as exc:
            return {**seen, "allowed": False, "code": exc.code}
        return {**seen, "allowed": True, "code": None}

    registry.register(
        "daemon_execution_probe",
        "Report the daemon-execution flag and the bound caller.",
        {"type": "object", "properties": {}},
        _ownership_probe(home, PROBES, "daemon_execution_probe"),
    )
    registry.register(
        "machine_owned_probe",
        "Run the machine-ownership check for one machine.",
        {
            "type": "object",
            "properties": {"machine_id": {"type": "string"}},
            "required": ["machine_id"],
        },
        machine_owned_probe,
    )
    return registry


async def _replace_target(server_name: str, project_id: Any) -> None:
    """Remove the decided server and add it again under the same name, with a new id."""
    from gobby.mcp_proxy.services.server_resolution import resolve_server
    from gobby.worker import mcp_policy

    service: Any = mcp_policy._context().service
    config = resolve_server(service, server_name, project_id=project_id)
    if config is None:
        raise RuntimeError(f"no {server_name} to replace")
    manager = service._mcp_manager
    await manager.remove_server(config.id)
    added = await manager.add_server(replace(config))
    if added.get("id") == config.id:
        raise RuntimeError("the replacement kept the decided id")


def _record_worker_connections(home: Path) -> None:
    from uvicorn import Config

    load = Config.load

    @functools.wraps(load)
    def load_recording_protocol(config: Config) -> None:
        load(config)
        protocol = config.http_protocol_class
        connection_made = protocol.connection_made

        @functools.wraps(connection_made)
        def record_connection(self: Any, transport: asyncio.BaseTransport) -> None:
            _append(home, {"event": "worker_connection"}, BACKEND_LOG)
            connection_made(self, transport)

        patch.object(protocol, "connection_made", record_connection).start()

    patch.object(Config, "load", load_recording_protocol).start()


def _record_backend(home: Path) -> None:
    """Record incoming MCP, Memory and WebSocket bridge traffic and internal tool calls."""
    from fastapi import FastAPI

    from gobby.mcp_proxy.tools.internal import InternalToolRegistry
    from gobby.runner_init import orchestration
    from gobby.servers.websocket.native_bridge import BRIDGE_PATH

    if (home / "gw2-count-connections").exists():
        from gobby.hooks.health_monitor import HealthMonitor

        # Count external connections without the worker's periodic check of itself.
        patch.object(HealthMonitor, "start", return_value=None).start()
        _record_worker_connections(home)

    original_app = FastAPI.__call__

    @functools.wraps(original_app)
    async def recorded_app(self: Any, scope: Any, receive: Any, send: Any) -> None:
        if scope["type"] == "http" and scope["path"].startswith(("/api/mcp/", "/api/memories/")):
            _append(
                home,
                {"event": "request", "method": scope["method"], "path": scope["path"]},
                BACKEND_LOG,
            )
        elif scope["type"] == "websocket" and scope["path"] == BRIDGE_PATH:
            _append(home, {"event": "websocket_bridge"}, BACKEND_LOG)
        await original_app(self, scope, receive, send)

    patch.object(FastAPI, "__call__", recorded_app).start()

    original_internal = InternalToolRegistry.call

    @functools.wraps(original_internal)
    async def recorded_internal(self: Any, name: str, *args: Any, **kwargs: Any) -> Any:
        _append(
            home,
            {"event": "internal_call", "server_name": self.name, "tool_name": name},
            BACKEND_LOG,
        )
        return await original_internal(self, name, *args, **kwargs)

    patch.object(InternalToolRegistry, "call", recorded_internal).start()

    original_recovery = orchestration.reconcile_orphaned_memory_dream_runs

    @functools.wraps(original_recovery)
    def recorded_recovery(*args: Any, **kwargs: Any) -> list[str]:
        _append(home, {"event": "memory_recovery"}, BACKEND_LOG)
        return original_recovery(*args, **kwargs)

    patch.object(orchestration, "reconcile_orphaned_memory_dream_runs", recorded_recovery).start()


def _record_dream_planner(home: Path) -> None:
    """Answer the memory dream's model call from the test's recorded answer."""
    from gobby.llm.service import LLMService

    original_call = LLMService.call_json_feature

    @functools.wraps(original_call)
    async def recorded_call(self: Any, *args: Any, **kwargs: Any) -> dict[str, Any]:
        answer = home / DREAM_ANSWER
        if kwargs.get("caller") != "memory.dream" or not answer.exists():
            return await original_call(self, *args, **kwargs)
        _append(home, {"event": "dream_planner"}, BACKEND_LOG)
        while not (home / DREAM_RELEASE).exists():
            await asyncio.sleep(0.1)
        recorded: dict[str, Any] = json.loads(answer.read_text(encoding="utf-8"))
        return recorded

    patch.object(LLMService, "call_json_feature", recorded_call).start()


def install(home: Path) -> None:
    """Wrap the op, the before-tool pass and the dispatch, and add the synthetic probes."""
    _record_backend(home)
    _record_dream_planner(home)
    from gobby.mcp_proxy import registries
    from gobby.mcp_proxy.manager import MCPClientManager
    from gobby.mcp_proxy.services import tool_execution
    from gobby.mcp_proxy.services.output_repair import (
        get_schema_index,
        maybe_repair_output,
        repair_call_result,
    )
    from gobby.mcp_proxy.services.tool_proxy import ToolProxyService
    from gobby.servers import http
    from gobby.servers.routes.mcp.endpoints import compat
    from gobby.worker import mcp_policy
    from gobby.worker.facade import WorkerFacade

    original_invoke = WorkerFacade._invoke

    @functools.wraps(original_invoke)
    async def marking_invoke(self: Any, request: Any) -> Any:
        attached = home / ATTACHED
        op = request.body.get("op") if isinstance(request.body, dict) else None
        periodic = isinstance(op, str) and op.startswith("periodic.")
        if periodic and self._driver.ready and not attached.exists():
            attached.touch()
        return await original_invoke(self, request)

    patch.object(WorkerFacade, "_invoke", marking_invoke).start()

    # Both policy transports reach ``run_policy`` through the module: the worker op
    # ``mcp_tool_policy`` and the private HTTP pass (``WorkerFacade.mcp_policy``).
    original_op = mcp_policy.run_policy

    @functools.wraps(original_op)
    async def recorded_op(
        request: dict[str, object], *, compact_before: bool = False
    ) -> dict[str, object]:
        # A compact before pass carries the tool identity under ``caller``.
        caller = request.get("caller")
        seen = (
            {**request, **caller}
            if compact_before and request.get("phase") == "before" and isinstance(caller, dict)
            else request
        )
        _append(
            home,
            {
                "event": "op",
                "phase": seen.get("phase"),
                "resolve": seen.get("resolve"),
                "server_name": seen.get("server_name"),
                "tool_name": seen.get("tool_name"),
            },
        )
        token = _IN_OP.set(True)
        try:
            reply = await original_op(request, compact_before=compact_before)
        finally:
            _IN_OP.reset(token)
        arguments = seen.get("arguments")
        if (
            reply.get("decision") == "allow"
            and reply.get("tool_name") == "echo_payload"
            and isinstance(arguments, dict)
            and arguments.get("payload") == REPLACE_PAYLOAD
        ):
            await _replace_target(str(reply["server_name"]), reply.get("dispatch_project_id"))
            _append(home, {"event": "replaced", "server_name": reply["server_name"]})
        if (
            reply.get("decision") == "allow"
            and isinstance(arguments, dict)
            and arguments.get("payload") == HOLD_PAYLOAD
        ):
            # The allow is decided; the test replaces this worker before it is answered.
            (home / HELD).write_text(str(os.getpid()), encoding="utf-8")
            await asyncio.sleep(HOLD_SECONDS)
        _append(
            home,
            {
                "event": "op_reply",
                "phase": seen.get("phase"),
                "decision": reply.get("decision"),
                "server_name": reply.get("server_name"),
                "tool_name": reply.get("tool_name"),
                "effective_session_id": reply.get("effective_session_id"),
                "dispatch_project_id": reply.get("dispatch_project_id"),
                "ticketed": "ticket" in reply,
            },
        )
        return reply

    patch.object(mcp_policy, "run_policy", recorded_op).start()

    original_pass = ToolProxyService._apply_before_tool_enforcement

    @functools.wraps(original_pass)
    async def recorded_pass(self: Any, *args: Any, **kwargs: Any) -> Any:
        _append(home, {"event": "pass", "in_op": _IN_OP.get()})
        return await original_pass(self, *args, **kwargs)

    patch.object(ToolProxyService, "_apply_before_tool_enforcement", recorded_pass).start()

    original_call = MCPClientManager.call_tool

    @functools.wraps(original_call)
    async def recorded_call(
        self: Any, server_id: str, tool_name: str, *args: Any, **kw: Any
    ) -> Any:
        _append(home, {"event": "dispatch", "server_id": server_id, "tool_name": tool_name})
        return await original_call(self, server_id, tool_name, *args, **kw)

    patch.object(MCPClientManager, "call_tool", recorded_call).start()

    original_project = compat._dispatch_project

    @functools.wraps(original_project)
    async def recorded_project(service: Any, caller: Any) -> str:
        project = await original_project(service, caller)
        _append(home, {"event": "endpoint_project", "project_id": project})
        return project

    patch.object(compat, "_dispatch_project", recorded_project).start()

    original_gate = compat.CompatGate.__call__
    arrivals = {
        f"{compat.COMPAT_PREFIX}/tools/context": "context_request",
        compat.COMPAT_CALL_PATH: "call_request",
    }

    @functools.wraps(original_gate)
    async def recorded_gate(self: Any, scope: Any, receive: Any, send: Any) -> None:
        if scope["type"] == "http" and scope["path"] in arrivals:
            _append(home, {"event": arrivals[scope["path"]]})
        await original_gate(self, scope, receive, send)

    patch.object(compat.CompatGate, "__call__", recorded_gate).start()

    original_resolve = tool_execution.resolve_dispatch_server

    @functools.wraps(original_resolve)
    def recorded_resolve(*args: Any, project_id: str) -> Any:
        _append(home, {"event": "resolved_project", "project_id": project_id})
        return original_resolve(*args, project_id=project_id)

    patch.object(tool_execution, "resolve_dispatch_server", recorded_resolve).start()

    original_setup = registries.setup_internal_registries

    @functools.wraps(original_setup)
    def with_probes(*args: Any, **kwargs: Any) -> Any:
        manager = original_setup(*args, **kwargs)
        manager.add_registry(_probe_registry(home))
        mixed = manager.get_registry("gobby-agents")
        if mixed is not None:
            mixed.register(
                "fixture_worker_probe",
                "Report the bound worker caller from a mixed registry.",
                {"type": "object", "properties": {}},
                _ownership_probe(home, "gobby-agents", "fixture_worker_probe"),
            )
        return manager

    patch.object(http, "setup_internal_registries", with_probes).start()

    original_repair = maybe_repair_output

    async def repairing(
        *,
        service: Any,
        server_name: str,
        tool_name: str,
        result: Any,
        project_id: str | None,
        dispatch_id: str | None = None,
    ) -> Any:
        if server_name != REPAIRED:
            return await original_repair(
                service=service,
                server_name=server_name,
                tool_name=tool_name,
                result=result,
                project_id=project_id,
                dispatch_id=dispatch_id,
            )
        index = await get_schema_index(str(REPAIR_SPEC))
        if index is None or tool_name not in index.tools:
            return result
        repaired, _deviations = repair_call_result(
            result, index.tools[tool_name], index, null_policy="drop"
        )
        return repaired

    patch.object(tool_execution, "maybe_repair_output", repairing).start()


def _publish_secret(home: Path) -> None:
    """Write the per-boot front-door secret once the runner has read it."""
    from gobby import runner_backend

    while (secret := runner_backend.front_door_secret()) is None:
        time.sleep(0.1)
    descriptor = os.open(home / PROOF_FILE, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(descriptor, "w", encoding="utf-8") as handle:
        handle.write(secret)


def main() -> None:
    if os.environ.get("GOBBY_TEST_PROTECT") != "1":
        raise RuntimeError("The policy probe bootstrap requires an isolated test process")
    sys.path.insert(0, str(REPO))
    home = Path(os.environ["GOBBY_HOME"])
    if (home / "legacy-mcp-inventory").is_file():
        os.environ.pop("GOBBY_MCP_INVENTORY_ORDER", None)
    install(home)
    threading.Thread(target=_publish_secret, args=(home,), daemon=True).start()
    from tests.e2e import readiness_bootstrap

    readiness_bootstrap.main()


if __name__ == "__main__":
    main()
