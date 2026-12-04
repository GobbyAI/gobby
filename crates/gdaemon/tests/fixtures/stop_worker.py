"""A fixture worker for the backend's stop tests; never a production entry point.

It is ``periodic_recovery_worker.py`` with a SIGTERM handler and two held-op actions added, so a
stop test sees what the worker saw when the stop's SIGTERM reached it:

- ``sigterm.jsonl`` gets one line per SIGTERM: the pid, the spawn index, the wall-clock
  millisecond, and the marker Python's own reader returns at that moment (non-consuming), as
  ``marker``: its intent, source, stale flag, error, ``drain_terminals`` and ``restart_scope``.
  The record also carries the SHA-256 of each marker file's bytes then, as ``active_sha`` and
  ``source_sha`` (null for a missing file).
- ``ops.jsonl`` also gets a ``reply`` line when a held op replies, with its millisecond.

``<home>/fixture.json`` scripts it as the base worker's script does, plus:

- ``"on_sigterm"``: ``"exit"`` (the default) exits at once after the record, ``"ignore"``
  keeps serving, and ``{"exit_after_ms": N}`` exits N ms after the record, even when the link
  closes first.
- ``"linger_after_eof": true`` keeps the process alive after the link closes, so a worker
  that ignores SIGTERM ends only by the supervisor's SIGKILL.
- ``"<op name>": {"hold_ms": N}`` replies after N ms; ``{"abort_on_sigterm": true}`` waits for
  the SIGTERM and replies ``{"aborted": true}``. Both apply only to calls after the recovery
  order's READY op, so an op the order also calls never holds the startup.
- ``"descendants": true`` starts two SIGTERM-ignoring ``sleep`` children at boot, one in the
  worker's process group and one in a session of its own, and records their pids in
  ``descendants.jsonl`` as ``own_group`` and ``own_session``.
- ``"python_handlers": true`` installs Python's own ``setup_signal_handlers`` in place of the
  plain handler. Its intent callback appends the intent and ``drain_terminals`` it receives to
  ``intent.jsonl``, and its shutdown callback is the SIGTERM record above.
"""

from __future__ import annotations

import asyncio
import hashlib
import os
import signal
import subprocess
from pathlib import Path
from typing import Any

import periodic_recovery_worker as periodic
import recovery_worker as base

from gobby.shutdown_intent import (
    ShutdownIntent,
    get_shutdown_marker_path,
    get_shutdown_source_path,
    read_shutdown_intent,
)

TERMED = asyncio.Event()

_serve = base.serve


def _sha(path: Path) -> str | None:
    try:
        return hashlib.sha256(path.read_bytes()).hexdigest()
    except FileNotFoundError:
        return None


def _marker() -> dict[str, Any]:
    record = read_shutdown_intent(home=base.HOME, consume=False, max_age_seconds=60.0)
    details = (record.raw or {}).get("details") or {}
    return {
        "intent": record.intent.value,
        "source": record.source,
        "stale": record.stale,
        "error": record.error,
        "drain_terminals": record.drain_terminals,
        "restart_scope": details.get("restart_scope"),
        "active_sha": _sha(get_shutdown_marker_path(base.HOME)),
        "source_sha": _sha(get_shutdown_source_path(base.HOME)),
    }


def _start_descendants(spawn: int) -> None:
    # Each ignores SIGTERM, so only the group sweep's SIGKILL ends the same-group one.
    sleeper = ["sh", "-c", "trap '' TERM; exec sleep 600"]
    own_group = subprocess.Popen(sleeper)
    own_session = subprocess.Popen(sleeper, start_new_session=True)
    base._append(
        "descendants.jsonl",
        {"spawn": spawn, "own_group": own_group.pid, "own_session": own_session.pid},
    )


class StopWorker(base._Worker):
    """The base worker, whose ops can be held and which records the SIGTERM it gets."""

    def __init__(self, spawn: int) -> None:
        super().__init__(spawn)
        self.ready = False
        self.exit_scheduled = False
        if self.script.get("descendants"):
            _start_descendants(spawn)

    def on_intent(self, intent: ShutdownIntent, *, drain_terminals: bool = False) -> None:
        base._append(
            "intent.jsonl",
            {"spawn": self.spawn, "intent": intent.value, "drain_terminals": drain_terminals},
        )

    def on_term(self) -> None:
        marker = _marker()
        base._append(
            "sigterm.jsonl",
            {"pid": os.getpid(), "spawn": self.spawn, "ms": base._now_ms(), "marker": marker},
        )
        TERMED.set()
        mode = self.script.get("on_sigterm", "exit")
        if mode == "exit":
            os._exit(0)
        if isinstance(mode, dict) and "exit_after_ms" in mode:
            delay = int(mode["exit_after_ms"]) / 1000
            asyncio.get_running_loop().call_later(delay, os._exit, 0)
            self.exit_scheduled = True

    async def answer(
        self, op: str, params: dict[str, Any], default: object, kind: str = "op"
    ) -> object:
        if op == base.READY:
            self.ready = True
        # The recovery order calls some of the same ops before READY; only later calls are held.
        action = self.script.get(op, {}) if self.ready else {}
        if action.get("abort_on_sigterm"):
            self.record({"kind": "op", "name": op, "params": params})
            await TERMED.wait()
            self.record({"kind": "reply", "name": op})
            return {"aborted": True}
        if "hold_ms" in action:
            self.record({"kind": "op", "name": op, "params": params})
            await asyncio.sleep(int(action["hold_ms"]) / 1000)
            self.record({"kind": "reply", "name": op})
            return action["reply"] if "reply" in action else default
        return await super().answer(op, params, default, kind)


async def serve(worker: base._Worker, channel_fd: int, credential: str) -> None:
    if isinstance(worker, StopWorker):
        if worker.script.get("python_handlers"):
            # Python's handler reads the marker from GOBBY_HOME, as the runner's does.
            os.environ["GOBBY_HOME"] = str(base.HOME)
            from gobby.runner_maintenance.lifecycle import setup_signal_handlers

            setup_signal_handlers(
                shutdown_callback=worker.on_term, shutdown_intent_callback=worker.on_intent
            )
        else:
            asyncio.get_running_loop().add_signal_handler(signal.SIGTERM, worker.on_term)
    await _serve(worker, channel_fd, credential)
    # A scheduled exit keeps the loop alive past the link's close, so the worker exits when its
    # script says. Interpreter teardown would take seconds on a loaded host.
    scheduled = isinstance(worker, StopWorker) and worker.exit_scheduled
    if scheduled or worker.script.get("linger_after_eof"):
        await asyncio.Event().wait()


def main() -> None:
    # The base main builds its worker and serves it through these module names.
    base._Worker = StopWorker
    base.serve = serve
    periodic.main()


if __name__ == "__main__":
    main()
