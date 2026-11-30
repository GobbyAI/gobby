"""The watched run, terminal writes and lifecycle monitor of the completion watchdog cases.

``input.watched`` seeds the one running local run a watchdog looks at, bound to a fake-runtime
terminal (``@terminal@``, ``live`` unless ``terminal`` names another state) whose snapshot is
``pane`` (``idle``, the synthetic idle prompt, by default; ``capacity`` shows the provider's
capacity banner over it). The run's
child is the seeded session ``child`` names, with ``source`` (default ``claude``) and its
last update ``stale_minutes`` ago by the database clock. ``composer`` puts the terminal in the
case's composer ledger as ``empty`` (the default, a spawn record), ``draft`` (an operator
write) or ``untracked``. ``capacity_transcript`` writes the child's transcript as one turn
that ended on the provider's capacity error.

Every terminal write goes through a real ``WriteCoordinator`` subclass that logs it first as
``write_coordinator.write`` or ``write_coordinator.run_sequence``, with its ``action_key`` and
its ``steps`` as ``[kind, payload]`` pairs; ``input.write_failures`` maps an action (the key
before its first colon) to how many of its writes fail (``-1``: all of them), and a failed
write is logged with outcome ``failed`` before it raises ``TerminalWriteError``. Each terminal
kill is logged as ``kill`` by the fake runtime.

The lifecycle monitor is the real ``AgentLifecycleMonitor`` over the case database, with the
logged registry, these terminal services, a synthetic detection manifest for the provider
(its idle prompt is the only rule) and, for a stuck check, a stuck detector double that logs
each call and answers ``input.stuck``.
"""

from __future__ import annotations

import contextlib
import json
from collections.abc import Iterator, Mapping, Sequence
from dataclasses import dataclass
from typing import Any, cast

from gobby.agents.detection.matcher import CompiledManifest, compile_manifest
from gobby.agents.lifecycle_monitor import AgentLifecycleMonitor
from gobby.autonomous.stuck_detector import StuckDetectionResult, StuckDetector
from gobby.config.terminals import TerminalConfig
from gobby.storage.agents import AgentRun, LocalAgentRunManager
from gobby.storage.attention import AttentionStateManager
from gobby.storage.sessions import SessionManager
from gobby.storage.terminals import TerminalManager
from gobby.terminals import composer_ledger
from gobby.terminals.composer_ledger import ComposerLedger
from gobby.terminals.leases import TerminalLeaseRegistry
from gobby.terminals.runtime import TerminalWriteError
from gobby.terminals.services import TerminalServices
from gobby.terminals.write_coordinator import SequenceDelay, WriteCoordinator, WriteRequest
from tests.contracts.agents_completion_world import World
from tests.contracts.agents_launch_terminate import (
    RUN_ID,
    TERMINAL_ID,
    KillRecordingRuntime,
    seed_local_run,
)
from tests.contracts.vector_support import CallLog
from tests.terminals.fakes import runtime_registry

IDLE_PROMPT = "synthetic idle prompt"
CAPACITY_BANNER = "Selected model is at capacity. Please try a different model."
PANES = {
    "idle": f"synthetic agent output\n{IDLE_PROMPT}\n",
    "capacity": f"{CAPACITY_BANNER}\n{IDLE_PROMPT}\n",
}
TRANSCRIPT_TIME = "2026-11-23T12:00:00+00:00"
OPERATOR_DRAFT = "synthetic operator draft"
WRITE = "write_coordinator.write"
WRITE_SEQUENCE = "write_coordinator.run_sequence"
_MANIFEST = """\
id = "{provider}"
version = "1"
engine = 1

[[rules]]
id = "idle_prompt"
state = "idle"
priority = 100
region = "whole_recent"
contains = ["{prompt}"]
"""


class SyntheticDetectionRegistry:
    """A detection registry whose every provider has one rule: the synthetic idle prompt."""

    def for_provider(self, provider_id: str) -> CompiledManifest | None:
        provider = provider_id.strip().lower()
        return compile_manifest(_MANIFEST.format(provider=provider, prompt=IDLE_PROMPT).encode())


def _steps(steps: Sequence[WriteRequest | SequenceDelay]) -> list[list[str]]:
    return [[step.kind, step.payload] for step in steps if isinstance(step, WriteRequest)]


class LoggedCoordinator(WriteCoordinator):
    """A real write coordinator that logs each write first and fails the scripted ones."""

    def __init__(self, *args: Any, calls: CallLog, failures: Mapping[str, int], **kwargs: Any):
        super().__init__(*args, **kwargs)
        self._calls = calls
        self._failures = dict(failures)

    def _logged(self, method: str, action_key: str, steps: list[list[str]]) -> None:
        action = action_key.split(":", 1)[0]
        left = self._failures.get(action, 0)
        kwargs = {"action_key": action_key, "steps": steps}
        if left == 0:
            self._calls.record("write_coordinator", method, (), kwargs)
            return
        if left > 0:
            self._failures[action] = left - 1
        self._calls.record("write_coordinator", method, (), kwargs, outcome="failed")
        raise TerminalWriteError(stage="none")

    async def write(self, request: WriteRequest, **kwargs: Any) -> Any:
        self._logged(WRITE, request.action_key, _steps([request]))
        return await super().write(request, **kwargs)

    async def run_sequence(self, terminal_id: str, **kwargs: Any) -> Any:
        self._logged(WRITE_SEQUENCE, str(kwargs["action_key"]), _steps(kwargs["steps"]))
        return await super().run_sequence(terminal_id, **kwargs)


@dataclass
class Watched:
    """The watched run, its terminal services and fake runtime."""

    run: AgentRun
    services: TerminalServices
    runtime: KillRecordingRuntime
    terminals: TerminalManager


def terminal_services(world: World, runtime: KillRecordingRuntime) -> TerminalServices:
    manager = TerminalManager(world.db)
    registry = runtime_registry(runtime)
    coordinator = LoggedCoordinator(
        manager,
        registry,
        lease_registry=TerminalLeaseRegistry(daemon_epoch="synthetic"),
        calls=world.calls,
        failures=dict(world.case_input.get("write_failures", {})),
    )
    return TerminalServices(manager=manager, registry=registry, coordinator=coordinator)


def _capacity_transcript(world: World, path_name: str) -> str:
    """A transcript of one turn that ended on the provider's capacity error."""
    path = world.context.root / path_name
    events = [
        {"type": "event_msg", "payload": {"type": "task_started"}},
        {
            "type": "response_item",
            "payload": {"type": "message", "role": "user", "content": "continue"},
        },
        {
            "type": "event_msg",
            "payload": {
                "type": "error",
                "message": CAPACITY_BANNER,
                "codex_error_info": "server_overloaded",
            },
        },
        {"type": "event_msg", "payload": {"type": "task_complete"}},
    ]
    path.write_text(
        "".join(json.dumps({"timestamp": TRANSCRIPT_TIME, **event}) + "\n" for event in events)
    )
    return str(path)


def seed_watched(world: World, spec: Mapping[str, Any]) -> Watched:
    """Seed the watched run, its child session and live terminal, and the composer ledger."""
    runtime = KillRecordingRuntime(
        calls=world.calls, snapshot_text=PANES[str(spec.get("pane", "idle"))]
    )
    services = terminal_services(world, runtime)
    seed_local_run(world.context, runtime, terminal_state=str(spec.get("terminal", "live")))
    db = world.db
    child = world.session(str(spec.get("child", "child")))
    transcript = None
    if spec.get("capacity_transcript"):
        transcript = _capacity_transcript(world, "synthetic-capacity.jsonl")
    db.execute(
        "UPDATE agent_runs SET child_session_id = %s, provider = %s WHERE id = %s",
        (child, str(spec.get("source", "claude")), RUN_ID),
    )
    db.execute(
        "UPDATE terminals SET session_id = %s WHERE id = %s",
        (child, TERMINAL_ID),
    )
    db.execute(
        """
        UPDATE sessions
        SET agent_run_id = %s, parent_session_id = %s, source = %s, transcript_path = %s,
            updated_at = NOW() - (%s * INTERVAL '1 minute')
        WHERE id = %s
        """,
        (
            RUN_ID,
            world.context.seeded.parent_session_id,
            str(spec.get("source", "claude")),
            transcript,
            int(spec.get("stale_minutes", 120)),
            child,
        ),
    )
    run = LocalAgentRunManager(db).get(RUN_ID)
    if run is None:
        raise AssertionError("the watched run was not stored")
    return Watched(run=run, services=services, runtime=runtime, terminals=TerminalManager(db))


@contextlib.contextmanager
def composer_bound(world: World, state: str) -> Iterator[ComposerLedger]:
    """Bind a fresh composer ledger holding the watched terminal in ``state`` for the block."""
    ledger = ComposerLedger()
    if state != "untracked":
        ledger.record_spawn(TERMINAL_ID, "")
    if state == "draft":
        ledger.observe_write(TERMINAL_ID, origin="operator", kind="text", payload=OPERATOR_DRAFT)
    composer_ledger.bind_composer_ledger(ledger)
    try:
        yield ledger
    finally:
        composer_ledger.bind_composer_ledger(None)


class ScriptedStuckDetector:
    """A stuck detector that logs each call and answers the case's scripted verdict."""

    def __init__(self, calls: CallLog, verdict: Mapping[str, Any]) -> None:
        self._calls = calls
        self._verdict = dict(verdict)

    def is_stuck(self, session_id: str, **_kwargs: object) -> StuckDetectionResult:
        self._calls.record("stuck_detector", "is_stuck", (session_id,))
        return StuckDetectionResult(is_stuck=True, **self._verdict)


def monitor(world: World, services: TerminalServices) -> AgentLifecycleMonitor:
    """The real lifecycle monitor over the case database and the watched terminal services."""
    stuck = world.case_input.get("stuck")
    max_attempts = int(world.case_input.get("max_reprompt_attempts", 3))
    detector = None if stuck is None else ScriptedStuckDetector(world.calls, stuck)
    return AgentLifecycleMonitor(
        agent_run_manager=LocalAgentRunManager(world.db),
        db=world.db,
        detection_registry=SyntheticDetectionRegistry(),
        session_manager=SessionManager(world.db),
        completion_registry=world.registry,
        # The double answers the one method the stuck check calls.
        stuck_detector=cast("StuckDetector | None", detector),
        attention_manager=AttentionStateManager(world.db),
        terminal_services=services,
        terminal_config=TerminalConfig(max_reprompt_attempts=max_attempts),
    )
