"""The attention router's roster and respond endpoints for the attention vectors.

One router is built per case (and again after a ``restart_manager`` step), because the roster
cache and the per-entry respond locks live in its closure. Its endpoint coroutines are called
directly, each on a fresh event loop, never through an HTTP client, so a stubbed production
path reaches the replay unwrapped. The router's services are doubles around the case's real
stores:

- ``run_db`` runs each database call inline;
- the prompt detector has no provider manifest, so a numbered menu with a selection marker
  is the only prompt it detects;
- the write coordinator logs each write request (``terminal_writes``) and answers from the
  respond step's ``write`` script, or, for a remote pane, sends the write through the hub's
  remote terminal path to the frame-recording node double (``node_double``);
- the pane resolver answers from the respond step's ``pane`` (or the case's), logging each
  capture (``pane_captures``);
- a case's ``catalog`` stands in for the provider capability catalog (``capability_catalog``).

A ``bind_caller`` step binds the request caller around each later respond call. The local
machine id the attach locator compares against is the case's own machine.
"""

from __future__ import annotations

import contextlib
import copy
from collections.abc import Callable, Iterator, Mapping
from types import SimpleNamespace
from typing import TYPE_CHECKING, Any, cast

from fastapi.routing import APIRoute

from gobby.hub import remote_terminal
from gobby.hub.caller_scope import bind_caller, reset_caller
from gobby.servers.routes import attention as attention_routes
from gobby.servers.routes.attention import (
    AttentionPane,
    AttentionRespondRequest,
    create_attention_router,
)
from gobby.storage import terminal_locators
from gobby.storage.attention import AttentionState
from gobby.terminals.runtime import (
    Delivered,
    IndeterminateWrite,
    Suppressed,
    TerminalWriteError,
    WriteOutcome,
)
from gobby.terminals.write_coordinator import WriteRequest
from tests.contracts.node_double import NodeDouble
from tests.contracts.turn_attention_vectors import detector, entry_id, run_async

if TYPE_CHECKING:
    from gobby.servers.http import HTTPServer
    from tests.contracts.turn_attention_vectors import AttentionRun

UNKNOWN_MACHINE_ID = "30000000-0000-4000-8000-0000000000f3"
PANE_TARGET = "synthetic-pane"


@contextlib.contextmanager
def _patched(target: object, name: str, value: object) -> Iterator[None]:
    original = getattr(target, name)
    setattr(target, name, value)
    try:
        yield
    finally:
        setattr(target, name, original)


@contextlib.contextmanager
def route_patches(run: AttentionRun) -> Iterator[None]:
    """Freeze the router's cache clock, pin the local machine and install the node double."""
    run.normalizer.alias(UNKNOWN_MACHINE_ID, "unknown-machine")
    node = NodeDouble(connected=[run.remote_machine_id])
    for answer in run.case.get("node", []):
        node.script("terminal.write", answer.get("result"), **_node_code(answer))
    run.node = node
    with contextlib.ExitStack() as stack:
        stack.enter_context(_patched(attention_routes, "perf_counter", run.clock.monotonic))
        stack.enter_context(
            _patched(terminal_locators, "require_machine_id", lambda: run.machine_id)
        )
        stack.enter_context(node.installed())
        yield


def _node_code(answer: Mapping[str, Any]) -> dict[str, Any]:
    if "code" not in answer:
        return {}
    return {"code": answer["code"], "stage": answer.get("stage")}


class _Coordinator:
    """Logs each write request, then answers from the step's script or the node."""

    def __init__(self, run: AttentionRun) -> None:
        self._run = run
        self.script: object = "delivered"
        self.pane: AttentionPane | None = None

    async def write(self, request: WriteRequest) -> WriteOutcome:
        self._run.log.recorder("terminal_writes", "write")(
            {
                "terminal_id": request.terminal_id,
                "action_key": request.action_key,
                "origin": request.origin,
                "kind": request.kind,
                "payload": request.payload,
                "submit": request.submit,
            }
        )
        pane = self.pane
        if pane is None or not pane.remote:
            return _scripted(self.script, request)
        terminal = SimpleNamespace(id=request.terminal_id, machine_id=pane.machine_id)
        node = self._run.node
        sent = len(node.frame_log())
        try:
            return await remote_terminal.write(cast(Any, terminal), request)
        finally:
            for frame in node.frame_log()[sent:]:
                self._run.log.record("node_frames", "send", (frame,))


def _scripted(script: object, request: WriteRequest) -> WriteOutcome:
    if script == "delivered":
        return Delivered()
    if script == "indeterminate":
        return IndeterminateWrite("synthetic lost reply")
    if script == "suppressed":
        return Suppressed(action_key=request.action_key)
    if script == "unknown_terminal":
        raise KeyError(request.terminal_id)
    if isinstance(script, Mapping) and script.get("stage") in {"none", "partial"}:
        raise TerminalWriteError(stage=script["stage"])
    raise ValueError(f"unknown write script {script!r}")


class _Catalog:
    """The case's provider capability catalog, logging each provider read."""

    def __init__(self, run: AttentionRun, catalog: Mapping[str, Mapping[str, str]]) -> None:
        self._run = run
        self._catalog = catalog

    def find_models(self, provider: str, models: object) -> dict[str, SimpleNamespace | None]:
        requested = sorted(cast(Any, models))
        self._run.log.recorder("capability_catalog", "find_models")(provider, requested)
        names = self._catalog.get(provider, {})
        return {
            model: SimpleNamespace(display_name=names[model]) if model in names else None
            for model in requested
        }


class _Routes:
    """One router over the case's current stores and the doubles its services name."""

    def __init__(self, run: AttentionRun) -> None:
        self.coordinator = _Coordinator(run)
        self.pane_spec: object = None
        catalog = run.case.get("catalog")

        async def run_db(function: Callable[..., Any], *args: Any, **kwargs: Any) -> Any:
            return function(*args, **kwargs)

        services = SimpleNamespace(
            attention_manager=run.manager,
            attention_metadata_store=run.metadata,
            agent_lifecycle_monitor=SimpleNamespace(prompt_detector=detector()),
            detection_registry=None,
            run_db=run_db,
            write_coordinator=self.coordinator,
            provider_capability_resolver=_Catalog(run, catalog) if catalog else None,
            terminal_manager=SimpleNamespace() if run.case.get("terminal_manager", True) else None,
            agent_runner=None,
        )
        router = create_attention_router(
            cast("HTTPServer", SimpleNamespace(services=services)),
            pane_resolver=lambda state: self._resolve(run, state),
        )
        self.endpoints = {
            route.path: route.endpoint for route in router.routes if isinstance(route, APIRoute)
        }

    async def _resolve(self, run: AttentionRun, state: AttentionState) -> AttentionPane | None:
        del state
        spec = self.pane_spec
        if not isinstance(spec, Mapping):
            return None
        machine = spec.get("machine", "local")
        machine_id = {
            "local": run.machine_id,
            "remote": run.remote_machine_id,
            "unknown": UNKNOWN_MACHINE_ID,
        }[str(machine)]
        target = spec.get("target", PANE_TARGET)
        target_id = run.ids.get(str(target), str(target))
        captures: list[str | None] = [
            None if text is None else str(text) for text in spec.get("captures", [])
        ]
        remote = machine == "remote"

        async def capture() -> str | None:
            run.log.recorder("pane_captures", "capture")(target_id)
            if remote or not captures:
                return None
            return captures.pop(0) if len(captures) > 1 else captures[0]

        pane = AttentionPane(
            target=target_id, capture=capture, machine_id=machine_id, remote=remote
        )
        self.coordinator.pane = pane
        return pane


def _routes(run: AttentionRun) -> _Routes:
    if run.routes is None:
        run.routes = _Routes(run)
    return cast(_Routes, run.routes)


def _identity(run: AttentionRun, step: Mapping[str, Any], key: str) -> str:
    value = step[key]
    if value != "current":
        return str(value)
    row = run.db.fetchone(
        "SELECT attention_id, fingerprint FROM attention_states WHERE entry_id = %s",
        (entry_id(run, step["entry"]),),
    )
    if row is None or row[key] is None:
        raise ValueError(f"respond step names the current {key} of an entry that has none")
    return str(row[key])


async def _respond(run: AttentionRun, routes: _Routes, step: Mapping[str, Any]) -> object:
    request = AttentionRespondRequest(
        attention_id=_identity(run, step, "attention_id"),
        fingerprint=_identity(run, step, "fingerprint"),
        answer=step["answer"],
    )
    token = bind_caller(run.caller, run.db) if run.caller_bound else None
    try:
        endpoint = routes.endpoints["/api/attention/{entry_id}/respond"]
        return await endpoint(entry_id=entry_id(run, step["entry"]), request=request)
    finally:
        reset_caller(token)


async def _roster(routes: _Routes) -> object:
    endpoint = routes.endpoints["/api/attention/roster"]
    return copy.deepcopy(await endpoint(request=SimpleNamespace(cookies={})))


def call_route(run: AttentionRun, step: Mapping[str, Any]) -> object:
    """Call the roster or respond endpoint a step names and return its answer."""
    routes = _routes(run)
    if step["op"] == "read_roster":
        return run_async(_roster(routes))
    if step["op"] != "respond":
        raise ValueError(f"unknown attention op {step['op']!r}")
    routes.pane_spec = step.get("pane", run.case.get("pane"))
    routes.coordinator.script = step.get("write", "delivered")
    routes.coordinator.pane = None
    return run_async(_respond(run, routes, step))
