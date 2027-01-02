"""A fixture worker for the recovery spawn and serve tests; never a production entry point.

It serves the real ``WorkerFacade`` with a synthetic create, a synthetic recovery op table and
synthetic service start ops, and it records what it served under ``GOBBY_HOME``:

- ``fixture-booted`` is written at process entry, so a harness can wait on it.
- ``boots.jsonl`` gets one line per process: its pid, its spawn index and whether it was marked.
- ``ops.jsonl`` gets one line per phase that finished, per service start op call (kind
  ``start``) and per recovery op call (kind ``op``): its name, params, pid, spawn index and
  wall-clock millisecond. A start op's default reply says it ran, ``http_serve``'s that its
  listener is bound; no listener is opened.

``<home>/fixture.json`` scripts it. Top-level keys apply to every spawn, and an entry of
``by_spawn`` (keyed by the spawn index as text) overrides them for that spawn:

- ``"<op name>": {"reply": <value>}`` replies with that value, ``{"op_failed": <text>}`` fails
  the op with ``op_failed``, and ``{"park": true}`` writes ``op-parked`` and waits until
  ``op-release`` exists, then gives the default reply. An op not scripted takes its default.
- ``"exit_after": <op name>`` with ``"exit_status": <int>`` exits once that op's reply frame is
  flushed, after ``"exit_delay_ms"`` (default 1000).
- ``"park_create": true`` holds the create inside its last phase: it writes ``create-parked``
  and waits until ``create-release`` exists.
- ``"record_sigterm": true`` keeps the worker alive through SIGTERM and records each one in
  ``ops.jsonl`` (kind ``signal``), so a test sees which frames the daemon wrote after its stop.

An unmarked start (no worker channel) records its boot and idles until it is stopped. The
argv the harness appends (``gobby.runner --config <path>``) is ignored.
"""

from __future__ import annotations

import asyncio
import contextlib
import json
import os
import signal
import socket
import sys
import time
from pathlib import Path
from types import SimpleNamespace
from typing import Any, Literal

from gobby.worker.channel import (
    MAX_FRAME_BYTES,
    FrameError,
    encode_frame,
    read_frame,
    take_worker_boot,
)
from gobby.worker.facade import WorkerFacade
from gobby.worker.gate import phase_scope
from gobby.worker.ops import OPS, DomainOp
from gobby.worker.periodic.cron import CronReconcileOutput
from gobby.worker.phase_ids import PHASE_ORDER, InitPhase

DRAIN = "recovery.hook_inbox_drain"
CLASSIFY = "recovery.hook_barrier_classification"
READY = "recovery.restart_recovery_ready"
SESSION = "recovery.restart_session_reconciliation"
HANDOFF = "recovery.dead_handoff_resume"
WAKE = "recovery.wake_replay_open"
FEEDBACK = "recovery.feedback_orphan_mark"
DREAM = "recovery.memory_dream_reconcile"
WORKTREE = "recovery.worktree_delete_recovery"
AGENT_RUN = "recovery.agent_run_reconciliation"
SANDBOX = "recovery.sandbox_reaping"
COMPLETION = "recovery.completion_subscriber_recovery"
MONITOR = "recovery.agent_lifecycle_monitor"
PIPELINE = "recovery.pipeline_recovery"
COMMUNICATIONS = "services.communications_start"
TERMINAL_FOCUS = "terminal_focus_changed"
RESTART_NOTICE = "restart_notice"
START_PREFIX = "services.start."
CRON = "cron.startup_reconcile"
SERVED = (
    COMMUNICATIONS,
    TERMINAL_FOCUS,
    RESTART_NOTICE,
    "spawn_web_terminal",
    "mcp_internal_inventory",
    DRAIN,
    CLASSIFY,
    READY,
    SESSION,
    HANDOFF,
    WAKE,
    FEEDBACK,
    DREAM,
    WORKTREE,
    AGENT_RUN,
    SANDBOX,
    COMPLETION,
    MONITOR,
    PIPELINE,
)
POLL_SECONDS = 0.05

HOME = Path(os.environ.get("GOBBY_HOME") or Path(sys.argv[-1]).parent)


def _now_ms() -> int:
    return int(time.time() * 1000)


def _append(name: str, entry: dict[str, Any]) -> None:
    with (HOME / name).open("a", encoding="utf-8") as stream:
        stream.write(json.dumps(entry) + "\n")


def _script() -> dict[str, Any]:
    path = HOME / "fixture.json"
    loaded: dict[str, Any] = json.loads(path.read_text()) if path.exists() else {}
    return loaded


def _spawn_index() -> int:
    boots = HOME / "boots.jsonl"
    if not boots.exists():
        return 1
    return 1 + sum(1 for line in boots.read_text().splitlines() if line.strip())


class _Worker:
    """One marked worker process: its spawn index, its script and its pending exit."""

    def __init__(self, spawn: int) -> None:
        self.spawn = spawn
        script = _script()
        per_spawn = script.get("by_spawn", {}).get(str(spawn), {})
        self.script = {key: value for key, value in script.items() if key != "by_spawn"}
        self.script.update(per_spawn)
        self.exit_status: int | None = None

    def record(self, entry: dict[str, Any]) -> None:
        _append("ops.jsonl", {**entry, "pid": os.getpid(), "spawn": self.spawn, "ms": _now_ms()})

    async def create(self) -> object:
        owner = SimpleNamespace()
        for phase in PHASE_ORDER:
            async with phase_scope(phase, owner):
                if phase is InitPhase.RUNTIME_SERVICES:
                    await self.initialize_runtime_services(owner)
            self.record({"kind": "phase", "name": phase.value})
        return owner

    async def initialize_runtime_services(self, _owner: SimpleNamespace) -> None:
        if self.script.get("park_create"):
            await _park("create-parked", "create-release")

    async def answer(
        self, op: str, params: dict[str, Any], default: object, kind: str = "op"
    ) -> object:
        self.record({"kind": kind, "name": op, "params": params})
        action = self.script.get(op, {})
        if self.script.get("exit_after") == op:
            self.exit_status = int(self.script.get("exit_status", 0))
        if "op_failed" in action:
            raise RuntimeError(str(action["op_failed"]))
        if action.get("park"):
            await _park("op-parked", "op-release")
        return action["reply"] if "reply" in action else default


async def _park(signal: str, release: str) -> None:
    (HOME / signal).write_text(str(os.getpid()))
    while not (HOME / release).exists():
        await asyncio.sleep(POLL_SECONDS)


WORKER: _Worker | None = None


def _worker() -> _Worker:
    if WORKER is None:
        raise RuntimeError("no fixture worker")
    return WORKER


async def terminal_focus_changed(
    kind: Literal["refill_pending", "snapshot", "change"],
    epoch: str,
    generation: int,
    sequence: int,
    focused_terminals: tuple[str, ...] | None = None,
    terminal_id: str | None = None,
    focused: bool | None = None,
) -> object:
    return await _worker().answer(
        TERMINAL_FOCUS,
        {
            "kind": kind,
            "epoch": epoch,
            "generation": generation,
            "sequence": sequence,
            "focused_terminals": focused_terminals,
            "terminal_id": terminal_id,
            "focused": focused,
        },
        True,
    )


async def hook_inbox_drain(*, restart_horizon_ms: int) -> object:
    default = {
        "replayed": 0,
        "timed_out": False,
        "unresolved_run_ids": [],
        "unresolved_session_ids": [],
        "residue_hook_count": 0,
        "live_hook_count": 0,
        "receipt_count": 0,
    }
    return await _worker().answer(DRAIN, {"restart_horizon_ms": restart_horizon_ms}, default)


async def hook_barrier_classification(
    *,
    replayed: int,
    timed_out: bool,
    unresolved_run_ids: list[str],
    unresolved_session_ids: list[str],
    residue_hook_count: int,
    live_hook_count: int,
    receipt_count: int,
) -> object:
    params = {
        "replayed": replayed,
        "timed_out": timed_out,
        "unresolved_run_ids": list(unresolved_run_ids),
        "unresolved_session_ids": list(unresolved_session_ids),
        "residue_hook_count": residue_hook_count,
        "live_hook_count": live_hook_count,
        "receipt_count": receipt_count,
    }
    default = {
        "settled": True,
        "session_recovery_safe": True,
        "excluded_session_ids": [],
        "queued_run_ids": [],
        "queued_session_ids": [],
    }
    return await _worker().answer(CLASSIFY, params, default)


async def restart_recovery_ready(*, failed_steps: list[str]) -> object:
    steps = list(failed_steps)
    return await _worker().answer(READY, {"failed_steps": steps}, not steps)


async def restart_session_reconciliation(
    *,
    restart_horizon_ms: int,
    excluded_session_ids: list[str],
    recovery_safe: bool,
) -> object:
    params = {
        "restart_horizon_ms": restart_horizon_ms,
        "excluded_session_ids": list(excluded_session_ids),
        "recovery_safe": recovery_safe,
    }
    return await _worker().answer(SESSION, params, [])


async def dead_handoff_resume(*, barrier_complete: bool, held_session_ids: list[str]) -> object:
    params = {"barrier_complete": barrier_complete, "held_session_ids": list(held_session_ids)}
    return await _worker().answer(HANDOFF, params, None)


async def wake_replay_open(*, held_session_ids: list[str]) -> object:
    return await _worker().answer(WAKE, {"held_session_ids": list(held_session_ids)}, None)


async def feedback_orphan_mark() -> object:
    return await _worker().answer(FEEDBACK, {}, 0)


async def memory_dream_reconcile() -> object:
    return await _worker().answer(DREAM, {}, [])


async def worktree_delete_recovery() -> object:
    return await _worker().answer(WORKTREE, {}, None)


async def agent_run_reconciliation(
    *, run_ids: list[str] | None, excluded_run_ids: list[str]
) -> object:
    params = {
        "run_ids": None if run_ids is None else list(run_ids),
        "excluded_run_ids": list(excluded_run_ids),
    }
    return await _worker().answer(AGENT_RUN, params, 0)


async def sandbox_reaping() -> object:
    return await _worker().answer(SANDBOX, {}, 0)


async def completion_subscriber_recovery(*, held_session_ids: list[str]) -> object:
    return await _worker().answer(COMPLETION, {"held_session_ids": list(held_session_ids)}, 0)


async def agent_lifecycle_monitor(*, barrier_complete: bool) -> object:
    default: dict[str, list[Any]] = {"completed": [], "errors": []}
    return await _worker().answer(MONITOR, {"barrier_complete": barrier_complete}, default)


async def pipeline_recovery(*, barrier_complete: bool, held_session_ids: list[str]) -> object:
    params = {"barrier_complete": barrier_complete, "held_session_ids": list(held_session_ids)}
    default: dict[str, list[Any]] = {"completed": [], "errors": []}
    return await _worker().answer(PIPELINE, params, default)


async def communications_start() -> object:
    return await _worker().answer(COMMUNICATIONS, {}, None)


async def restart_notice(notice: str, timeout_seconds: str) -> object:
    worker = _worker()
    if worker.script.get("record_back"):
        return await worker.answer(
            RESTART_NOTICE, {"notice": notice, "timeout_seconds": timeout_seconds}, None
        )
    return None


def _started(entry: str, result: object = None) -> dict[str, Any]:
    return {"entry": entry, "ran": True, "result": result}


async def _answer_start(entry: str, params: dict[str, Any], result: object = None) -> object:
    return await _worker().answer(
        f"{START_PREFIX}{entry}", params, _started(entry, result), kind="start"
    )


def _paramless_start(entry: str) -> Any:
    async def start() -> object:
        return await _answer_start(entry, {})

    return start


async def start_http_serve(*, lifespan: list[str]) -> object:
    return await _answer_start("http_serve", {"lifespan": list(lifespan)}, {"bound": True})


async def start_code_index_tasks(*, bm25_ready: bool) -> object:
    return await _answer_start("code_index_tasks", {"bm25_ready": bm25_ready})


# Every other start op takes no params; each gets a module-level function named for its op.
for _name, _op in OPS.items():
    if _name.startswith(START_PREFIX) and not _op.params:
        globals()[f"start_{_name.removeprefix(START_PREFIX)}"] = _paramless_start(
            _name.removeprefix(START_PREFIX)
        )


def _function_name(name: str) -> str:
    if name.startswith(START_PREFIX):
        return f"start_{name.removeprefix(START_PREFIX)}"
    return name.removeprefix("recovery.").removeprefix("services.")


async def startup_reconcile() -> object:
    # The real op's output type, which the facade encodes with its type tag.
    default = CronReconcileOutput(linked=0, held=(), interrupted=0, requeued=0)
    return await _worker().answer(CRON, {}, default)


async def spawn_web_terminal(
    project_id: str,
    rows: int,
    cols: int,
    cwd: object,
    command: tuple[str, ...],
    terminal_theme: dict[str, object] | None,
) -> object:
    params = {
        "project_id": project_id,
        "rows": rows,
        "cols": cols,
        "cwd": cwd,
        "command": command,
        "terminal_theme": terminal_theme,
    }
    return await _worker().answer("spawn_web_terminal", params, {"success": True})


def mcp_internal_inventory() -> dict[str, dict[str, dict[str, Any]]]:
    """Report the synthetic worker's empty inventory during native MCP startup."""
    return {}


# The real ops' names and param specs, each served by this module's function for that op.
SYNTHETIC_OPS = {
    name: DomainOp(name=name, func=f"{__name__}:{_function_name(name)}", params=op.params)
    for name, op in OPS.items()
    if name in SERVED or name.startswith(START_PREFIX)
}
# The cron slot's op, which the order sends by slot name.
SYNTHETIC_OPS[CRON] = DomainOp(name=CRON, func=f"{__name__}:startup_reconcile", params={})


async def _exit_on_spawn_marker(spawn: int) -> None:
    marker = HOME / f"recovery-exit-{spawn}"
    while not marker.exists():
        await asyncio.sleep(POLL_SECONDS)
    os._exit(1)


async def serve(worker: _Worker, channel_fd: int, credential: str) -> None:
    facade = WorkerFacade(credential=credential, ops=SYNTHETIC_OPS, create=worker.create)
    if worker.script.get("record_sigterm"):
        asyncio.get_running_loop().add_signal_handler(
            signal.SIGTERM, worker.record, {"kind": "signal", "name": "SIGTERM"}
        )
    reader, writer = await asyncio.open_connection(sock=socket.socket(fileno=channel_fd))
    exit_task = (
        asyncio.create_task(_exit_on_spawn_marker(worker.spawn))
        if worker.script.get("exit_on_spawn_marker")
        else None
    )
    try:
        while (request := await read_frame(reader, MAX_FRAME_BYTES)) is not None:
            fault = worker.script.get("recovery_frame_fault")
            record_frames = worker.script.get("record_frames")
            decoded = json.loads(request) if fault or record_frames else {}
            if record_frames:
                worker.record({"kind": "worker_frame", "name": decoded["command"]})
            if fault and decoded["body"].get("op") == fault["op"]:
                if fault["partial"]:
                    frame = encode_frame(await facade.handle(request))
                    writer.write(frame[: len(frame) // 2])
                    await writer.drain()
                worker.record({"kind": "recovery_fault", "name": fault["op"]})
                # Keep reading this attachment without finishing the pending frame. A second
                # request is evidence that the supervisor reused the interrupted exchange.
                while (later := await read_frame(reader, MAX_FRAME_BYTES)) is not None:
                    worker.record(
                        {"kind": "after_recovery_fault", "name": json.loads(later)["command"]}
                    )
                break
            writer.write(encode_frame(await facade.handle(request)))
            await writer.drain()
            if worker.exit_status is not None:
                await asyncio.sleep(int(worker.script.get("exit_delay_ms", 1000)) / 1000)
                os._exit(worker.exit_status)
    except (FrameError, ConnectionError):
        pass
    finally:
        if exit_task is not None:
            exit_task.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await exit_task
        writer.close()
        with contextlib.suppress(OSError):
            await writer.wait_closed()


def main(worker_type: type[_Worker] = _Worker) -> None:
    global WORKER
    (HOME / "fixture-booted").write_text(str(os.getpid()))
    spawn = _spawn_index()
    boot = take_worker_boot()
    _append("boots.jsonl", {"pid": os.getpid(), "spawn": spawn, "marked": boot is not None})
    if boot is None:
        while True:
            time.sleep(1)
    WORKER = worker_type(spawn)
    asyncio.run(serve(WORKER, boot.channel_fd, boot.credential))


if __name__ == "__main__":
    main()
