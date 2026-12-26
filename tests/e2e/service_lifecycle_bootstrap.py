"""Observe and steer the worker start list of the genuine runner for the service lifecycle tests.

The full-daemon harness runs this script in the backend argv. It installs its own directives,
then hands over to ``recovery_park_bootstrap.main()``, which appends the worker to
``<home>/recovery-boots.jsonl``, applies ``<home>/recovery-park.json`` and runs the runner
through ``readiness_bootstrap.py``. It reads ``<home>/service-lifecycle.json``:

- every start op of ``gobby.worker.services`` and the inbound-open op append
  ``{"pid", "op", "started_ms", "ms", "result"}`` (or ``"error"``) to
  ``<home>/service-ops.jsonl`` when they return, and ``services.startup_ready`` is recorded with the startup-ready op;
- every pass of the two lifespan monitors appends ``{"pid", "monitor"}`` to
  ``<home>/service-monitor-passes.jsonl``;
- ``degraded_mark: <name>`` marks ``<name>`` degraded on the runner through
  ``mark_service_degraded`` when the first start op runs;
- ``hold: [{"step": <recovery step>, "boots": [<n>, ...]}, ...]`` (or one such object) holds
  each step once in the n-th worker the supervisor spawned (counted from 1, by
  ``recovery-boots.jsonl``; default ``[1]``): it writes ``<home>/service-held-<n>-<step>`` and
  waits for ``<home>/service-release-<n>-<step>``; every other call runs at once. A hold with
  ``"armed": <name>`` and no ``boots`` applies instead to every worker that starts once
  ``<home>/<name>`` exists. A held session reconciliation first writes the
  ``{"excluded_session_ids", "recovery_safe"}`` it received to
  ``<home>/service-held-session-input-<n>.json``;
- every hook envelope the worker marks processed appends ``{"pid", "envelope_id", "executed",
  "ms"}`` to ``<home>/service-dispatches.jsonl``: ``executed`` is true when the hook route marks
  the envelope it ran, with its response, and false for the inbox replay's own mark after that
  route answered, so one execution is one ``executed`` record; every live wake attempt appends
  ``{"pid", "session_id", "delivered", "method", "skipped", "error_code", "error_message", "ms"}``
  to ``<home>/service-wakes.jsonl``, every managed-terminal wake send appends ``{"pid",
  "session_id", "delivered", "ms"}`` to ``<home>/service-terminal-wakes.jsonl``, and every SDK wake dispatch appends ``{"pid", "session_id",
  "routed", "ms"}`` to ``<home>/service-sdk-wakes.jsonl``, ``routed`` telling whether it found an
  SDK resume route;
- every inbox drain pass appends ``{"pid", "started_ms", "ms", "replayed"}`` to
  ``<home>/service-drain-passes.jsonl`` when it returns;
- ``fail_entry: <entry>`` makes that start op raise once, writing ``<home>/service-entry-failed``;
- ``drop_listener: true`` lets the test end the first worker's bound listener: once
  ``<home>/service-drop-listener`` exists, the worker's uvicorn server is told to exit, with no
  shutdown requested, and ``<home>/service-listener-dropped`` is written;
- ``census: true`` records every task and thread the boot starts to
  ``<home>/logs/task-census.jsonl`` with the task-census recorder;
- ``inbound: {"channel_type": <synthetic type>}`` registers a test-only polling adapter for that
  type. Its ``poll`` appends ``{"pid", "ms"}`` to ``<home>/service-inbound-fetches.jsonl`` and
  returns one message the first time any worker fetches it, recorded in
  ``<home>/service-inbound-sent``; every communications event the worker fans out appends
  ``{"pid", "event", "message_id", "ms"}`` to ``<home>/service-inbound-events.jsonl``.
"""

from __future__ import annotations

import asyncio
import functools
import inspect
import json
import os
import sys
import time
import uuid
from collections.abc import Callable
from contextlib import ExitStack
from datetime import UTC, datetime
from pathlib import Path
from typing import Any

REPO = Path(__file__).resolve().parents[2]
DIRECTIVES = "service-lifecycle.json"
OPS = "service-ops.jsonl"
MONITOR_PASSES = "service-monitor-passes.jsonl"
HELD = "service-held"
RELEASE = "service-release"
SESSION_STEP = "restart_session_reconciliation"
ENTRY_FAILED = "service-entry-failed"
DROP_LISTENER = "service-drop-listener"
LISTENER_DROPPED = "service-listener-dropped"
INBOUND_FETCHES = "service-inbound-fetches.jsonl"
INBOUND_SENT = "service-inbound-sent"
DISPATCHES = "service-dispatches.jsonl"
WAKES = "service-wakes.jsonl"
SDK_WAKES = "service-sdk-wakes.jsonl"
TERMINAL_WAKES = "service-terminal-wakes.jsonl"
DRAIN_PASSES = "service-drain-passes.jsonl"
INBOUND_EVENTS = "service-inbound-events.jsonl"
SDK_WAKE_TARGET = ("gobby.events.wake_sdk", "dispatch_sdk_wake")
TERMINAL_WAKE_TARGET = ("gobby.events.wake", "WakeDispatcher._send_managed_terminal_wake")
DRAIN_TARGET = ("gobby.hooks.inbox", "drain_hook_inbox_once")
BROADCAST_TARGET = ("gobby.runner_broadcasting", "setup_communications_event_broadcasting")
BOOTS = "recovery-boots.jsonl"
DISPATCH_TARGETS = ("finalize_envelope_processed", "mark_envelope_processed")
WAKE_TARGET = ("gobby.events.wake", "WakeDispatcher._dispatch_live_wake_unlocked")
SERVICES = "gobby.worker.services"
OP_NAMES = (
    "start_message_processor",
    "start_owner_loop_bindings",
    "start_coordination_waits",
    "start_http_serve",
    "start_web_chat_runtime",
    "start_generation_endpoint_health",
    "start_terminal_host",
    "start_websocket_server",
    "start_mcp_connections",
    "start_code_index_bm25",
    "start_embedding_check",
    "start_expansion_cleanup",
    "start_vector_store",
    "start_code_index_tasks",
    "start_ui_development_server",
    "start_startup_ready",
    "communications_inbound_open",
)
MONITORS = (
    ("gobby.agents.interactive_attention_monitor", "InteractiveAttentionMonitor._check_attention"),
    ("gobby.sessions.liveness_monitor", "SessionLivenessMonitor._check_sessions"),
)
POLL_SECONDS = 0.1


def _now_ms() -> int:
    return int(time.time() * 1000)


def _append(home: Path, name: str, record: dict[str, Any]) -> None:
    with (home / name).open("a", encoding="utf-8") as log:
        log.write(json.dumps(record, default=str) + "\n")


def _claim(home: Path, name: str) -> bool:
    """Create ``name`` once across every worker of the run; True for the one creator."""
    try:
        with (home / name).open("x", encoding="utf-8") as marker:
            marker.write(str(os.getpid()))
    except FileExistsError:
        return False
    return True


def _runner() -> Any:
    from gobby.worker.gate import current_owner

    return current_owner()


def _recorded_op(home: Path, directives: dict[str, Any], op: str) -> Callable[[Any], Any]:
    entry = op.removeprefix("start_")
    fail = directives.get("fail_entry") == entry
    mark = directives.get("degraded_mark")
    drop_listener = entry == "http_serve" and directives.get("drop_listener") is True

    def wrap(original: Any) -> Any:
        is_async = inspect.iscoroutinefunction(original)

        def before() -> None:
            if mark and entry == "message_processor":
                from gobby.runner_init.services import mark_service_degraded

                mark_service_degraded(_runner(), str(mark))
            if fail and _claim(home, ENTRY_FAILED):
                _append(home, OPS, {"pid": os.getpid(), "op": op, "ms": _now_ms(), "raised": True})
                raise RuntimeError(f"service lifecycle fault at {entry}")
            if drop_listener:

                async def probe() -> dict[str, int]:
                    return {"worker_pid": os.getpid()}

                _runner().http_server.app.add_api_route(
                    "/api/service-lifecycle/probe", probe, methods=["POST"]
                )

        def after(result: Any, started: int) -> None:
            record: dict[str, Any] = {
                "pid": os.getpid(),
                "op": op,
                "started_ms": started,
                "ms": _now_ms(),
            }
            record["result"] = result
            if entry == "startup_ready":
                services = getattr(getattr(_runner(), "http_server", None), "services", None)
                record["startup_ready"] = getattr(services, "startup_ready", None)
            _append(home, OPS, record)
            if drop_listener:
                asyncio.get_running_loop().create_task(_drop_listener_when_asked(home))

        if is_async:

            @functools.wraps(original)
            async def recorded_async(*args: Any, **kwargs: Any) -> Any:
                started = _now_ms()
                before()
                try:
                    result = await original(*args, **kwargs)
                except BaseException as exc:
                    _append(
                        home,
                        OPS,
                        {"pid": os.getpid(), "op": op, "ms": _now_ms(), "error": repr(exc)},
                    )
                    raise
                after(result, started)
                return result

            return recorded_async

        @functools.wraps(original)
        def recorded(*args: Any, **kwargs: Any) -> Any:
            started = _now_ms()
            before()
            result = original(*args, **kwargs)
            after(result, started)
            return result

        return recorded

    return wrap


async def _drop_listener_when_asked(home: Path) -> None:
    """End this worker's bound listener once the test asks, with no shutdown requested."""
    runner = _runner()
    while not (home / DROP_LISTENER).exists():
        await asyncio.sleep(POLL_SECONDS)
    if not _claim(home, LISTENER_DROPPED):
        return
    server = getattr(runner, "worker_http_server", None)
    if server is not None:
        server.should_exit = True


def _monitor_pass(home: Path, monitor: str) -> Callable[[Any], Any]:
    def wrap(original: Any) -> Any:
        @functools.wraps(original)
        async def counted(*args: Any, **kwargs: Any) -> Any:
            _append(home, MONITOR_PASSES, {"pid": os.getpid(), "monitor": monitor})
            return await original(*args, **kwargs)

        return counted

    return wrap


def _held(home: Path, boot: int, step: str) -> Callable[[Any], Any]:
    held_name, release = f"{HELD}-{boot}-{step}", home / f"{RELEASE}-{boot}-{step}"

    def wrap(original: Any) -> Any:
        if inspect.iscoroutinefunction(original):

            @functools.wraps(original)
            async def held_async(*args: Any, **kwargs: Any) -> Any:
                if step == SESSION_STEP:
                    received = {
                        "excluded_session_ids": sorted(kwargs["excluded_session_ids"]),
                        "recovery_safe": kwargs["recovery_safe"],
                    }
                    (home / f"service-held-session-input-{boot}.json").write_text(
                        json.dumps(received), encoding="utf-8"
                    )
                if _claim(home, held_name):
                    while not release.exists():
                        await asyncio.sleep(POLL_SECONDS)
                return await original(*args, **kwargs)

            return held_async

        @functools.wraps(original)
        def held(*args: Any, **kwargs: Any) -> Any:
            if _claim(home, held_name):
                while not release.exists():
                    time.sleep(POLL_SECONDS)
            return original(*args, **kwargs)

        return held

    return wrap


def _dispatch_recorded(home: Path) -> Callable[[Any], Any]:
    def wrap(original: Any) -> Any:
        @functools.wraps(original)
        def recorded(envelope_id: str, *args: Any, **kwargs: Any) -> Any:
            result = original(envelope_id, *args, **kwargs)
            record = {
                "pid": os.getpid(),
                "envelope_id": envelope_id,
                "executed": "response" in kwargs,
                "ms": _now_ms(),
            }
            _append(home, DISPATCHES, record)
            return result

        return recorded

    return wrap


def _terminal_wake_recorded(home: Path) -> Callable[[Any], Any]:
    def wrap(original: Any) -> Any:
        @functools.wraps(original)
        async def recorded(
            dispatcher: Any, session_id: str, session: Any, terminal: Any, send: Any, **kwargs: Any
        ) -> Any:
            send_calls = 0

            async def counted_send(*args: Any, **send_kwargs: Any) -> Any:
                nonlocal send_calls
                send_calls += 1
                return await send(*args, **send_kwargs)

            result = await original(
                dispatcher, session_id, session, terminal, counted_send, **kwargs
            )
            outcome = result if isinstance(result, dict) else {}
            record = {
                "pid": os.getpid(),
                "session_id": session_id,
                "delivered": outcome.get("delivered"),
                "send_calls": send_calls,
                "ms": _now_ms(),
            }
            _append(home, TERMINAL_WAKES, record)
            return result

        return recorded

    return wrap


def _focus_recorded(home: Path) -> Callable[[Any], Any]:
    def wrap(original: Any) -> Any:
        @functools.wraps(original)
        async def recorded(**params: Any) -> bool:
            kind = params["kind"]
            held = home / "service-hold-focus-refill"
            if kind == "snapshot" and held.exists():
                _append(
                    home,
                    OPS,
                    {
                        "pid": os.getpid(),
                        "op": "terminal_focus_changed",
                        "kind": "snapshot_waiting",
                        "generation": params["generation"],
                        "terminal_count": len(params["focused_terminals"] or ()),
                    },
                )
                deadline = time.monotonic() + 45.0
                while held.exists() and time.monotonic() < deadline:
                    await asyncio.sleep(POLL_SECONDS)
                if held.exists():
                    return False
            refused = kind != "refill_pending" and (home / "service-refuse-focus-refill").exists()
            accepted = False if refused else bool(await original(**params))
            _append(
                home,
                OPS,
                {
                    "pid": os.getpid(),
                    "op": "terminal_focus_changed",
                    "kind": kind,
                    "generation": params["generation"],
                    "sequence": params["sequence"],
                    "focused": params["focused"],
                    "terminal_count": len(params["focused_terminals"] or ()),
                    "result": accepted,
                    "ms": _now_ms(),
                },
            )
            return accepted

        return recorded

    return wrap


def _sdk_wake_recorded(home: Path) -> Callable[[Any], Any]:
    def wrap(original: Any) -> Any:
        @functools.wraps(original)
        async def recorded(dispatcher: Any, session_id: str, *args: Any, **kwargs: Any) -> Any:
            result = await original(dispatcher, session_id, *args, **kwargs)
            record = {
                "pid": os.getpid(),
                "session_id": session_id,
                "routed": result is not None,
                "ms": _now_ms(),
            }
            _append(home, SDK_WAKES, record)
            return result

        return recorded

    return wrap


def _drain_recorded(home: Path) -> Callable[[Any], Any]:
    def wrap(original: Any) -> Any:
        @functools.wraps(original)
        async def recorded(*args: Any, **kwargs: Any) -> Any:
            started = _now_ms()
            replayed = await original(*args, **kwargs)
            record = {"pid": os.getpid(), "started_ms": started, "ms": _now_ms()}
            record["replayed"] = replayed
            _append(home, DRAIN_PASSES, record)
            return replayed

        return recorded

    return wrap


def _broadcast_recorded(home: Path) -> Callable[[Any], Any]:
    def wrap(original: Any) -> Any:
        @functools.wraps(original)
        def recorded(websocket_server: Any, communications_manager: Any) -> Any:
            result = original(websocket_server, communications_manager)
            fan_out = communications_manager.event_callback
            if fan_out is None:
                return result

            async def recorded_event(event: str, **kwargs: Any) -> Any:
                message = kwargs.get("message")
                record = {
                    "pid": os.getpid(),
                    "event": event,
                    "message_id": getattr(message, "id", None),
                    "ms": _now_ms(),
                }
                _append(home, INBOUND_EVENTS, record)
                return await fan_out(event, **kwargs)

            communications_manager.event_callback = recorded_event
            return result

        return recorded

    return wrap


def _wake_recorded(home: Path) -> Callable[[Any], Any]:
    def wrap(original: Any) -> Any:
        @functools.wraps(original)
        async def recorded(dispatcher: Any, session_id: str, *args: Any, **kwargs: Any) -> Any:
            result = await original(dispatcher, session_id, *args, **kwargs)
            outcome = result if isinstance(result, dict) else {}
            record = {
                "pid": os.getpid(),
                "session_id": session_id,
                "delivered": outcome.get("delivered"),
                "method": outcome.get("method"),
                "skipped": outcome.get("skipped"),
                "error_code": outcome.get("error_code"),
                "error_message": outcome.get("error_message"),
                "ms": _now_ms(),
            }
            _append(home, WAKES, record)
            return result

        return recorded

    return wrap


def _boot_index(home: Path) -> int:
    """This worker's spawn index, counted from 1, before the park bootstrap appends its line."""
    try:
        lines = (home / BOOTS).read_text(encoding="utf-8").splitlines()
    except FileNotFoundError:
        lines = []
    return sum(1 for line in lines if line.strip()) + 1


def _register_inbound_adapter(home: Path, channel_type: str) -> None:
    """Register a test-only polling adapter for the synthetic ``channel_type``."""
    from gobby.communications.adapters import register_adapter
    from gobby.communications.adapters.base import BaseChannelAdapter
    from gobby.communications.models import ChannelCapabilities, CommsMessage

    class SyntheticPollingAdapter(BaseChannelAdapter):
        @property
        def channel_type(self) -> str:
            return channel_type

        @property
        def max_message_length(self) -> int:
            return 4096

        @property
        def supports_webhooks(self) -> bool:
            return False

        @property
        def supports_polling(self) -> bool:
            return True

        async def initialize(self, config: Any, secret_resolver: Any) -> None:
            self._config = config

        async def send_message(self, message: CommsMessage) -> str | None:
            return None

        async def shutdown(self) -> None:
            return None

        def capabilities(self) -> ChannelCapabilities:
            return ChannelCapabilities()

        def parse_webhook(self, payload: Any, headers: dict[str, str]) -> list[CommsMessage]:
            return []

        def verify_webhook(self, payload: bytes, headers: dict[str, str], secret: str) -> bool:
            return False

        async def poll(self) -> list[CommsMessage]:
            _append(home, INBOUND_FETCHES, {"pid": os.getpid(), "ms": _now_ms()})
            if not _claim(home, INBOUND_SENT):
                return []
            return [
                CommsMessage(
                    id=str(uuid.uuid4()),
                    channel_id=getattr(self._config, "id", ""),
                    direction="inbound",
                    content="service lifecycle inbound probe",
                    created_at=datetime.now(UTC),
                    platform_message_id="service-lifecycle-inbound-1",
                    identity_id=None,
                )
            ]

    register_adapter(channel_type, SyntheticPollingAdapter)


def install(home: Path, patches: ExitStack) -> None:
    sys.path.insert(0, str(REPO))
    from tests.e2e import recovery_park_bootstrap as park

    try:
        directives = json.loads((home / DIRECTIVES).read_text(encoding="utf-8")) or {}
    except FileNotFoundError:
        directives = {}
    if directives.get("census"):
        from tests.e2e import task_census_bootstrap, task_census_recorder

        log = home / task_census_bootstrap.CENSUS_LOG
        log.parent.mkdir(parents=True, exist_ok=True)
        handle = patches.enter_context(log.open("w", encoding="utf-8"))
        census = task_census_bootstrap.Census(task_census_recorder, handle)
        census.set_stage("serve")
        census.install_runtime(patches)
    for op in OP_NAMES:
        park.replace(SERVICES, op, _recorded_op(home, directives, op))
    for module_name, qualified_name in MONITORS:
        park.replace(module_name, qualified_name, _monitor_pass(home, qualified_name))
    for qualified_name in DISPATCH_TARGETS:
        park.replace("gobby.hooks.envelope_dedupe", qualified_name, _dispatch_recorded(home))
    park.replace(*WAKE_TARGET, _wake_recorded(home))
    park.replace(*SDK_WAKE_TARGET, _sdk_wake_recorded(home))
    park.replace(*TERMINAL_WAKE_TARGET, _terminal_wake_recorded(home))
    park.replace("gobby.worker.terminal_ops", "terminal_focus_changed", _focus_recorded(home))
    park.replace(
        "gobby.worker.recovery",
        "wake_replay_open",
        _recorded_op(home, directives, "wake_replay_open"),
    )
    park.replace(*DRAIN_TARGET, _drain_recorded(home))
    park.replace(*BROADCAST_TARGET, _broadcast_recorded(home))
    holds = directives.get("hold") or []
    boot = _boot_index(home)
    for hold in [holds] if isinstance(holds, dict) else holds:
        step = hold["step"]
        if step not in park.TARGETS:
            raise RuntimeError(f"no recovery park target for step {step!r}")
        armed = hold.get("armed")
        if armed is not None and not (home / str(armed)).exists():
            continue
        if (armed is None or "boots" in hold) and boot not in hold.get("boots", [1]):
            continue
        for module_name, qualified_name, _after in park.TARGETS[step]:
            park.replace(module_name, qualified_name, _held(home, boot, step))
    inbound = directives.get("inbound")
    if inbound:
        _register_inbound_adapter(home, str(inbound["channel_type"]))


def main() -> None:
    if os.environ.get("GOBBY_TEST_PROTECT") != "1":
        raise RuntimeError("The service lifecycle bootstrap requires an isolated test process")
    home = Path(os.environ["GOBBY_HOME"])
    with ExitStack() as patches:
        install(home, patches)
        from tests.e2e import recovery_park_bootstrap

        recovery_park_bootstrap.main()


if __name__ == "__main__":
    main()
