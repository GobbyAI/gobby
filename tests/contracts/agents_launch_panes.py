"""Local idle and reported pane runners for the agents launch vector family.

- ``local_idle``: one running local run whose fake runtime pane is ``input.pane``, with a
  clean composer recorded for its terminal in a bound composer ledger. A node report under
  the local machine's own id carries idle facts that would fail or hold the run, so a local
  run that read reported facts would answer differently. One ``check_idle_agents`` pass by
  the real idle handler follows; the terminal writes the fake runtime took are its launch
  record's write log.
- ``reported_pane``: ``input.runs`` remote runs launched through their node. The store is
  seeded directly first: ``record_tail`` stores a hub-side kill tail for the first run,
  ``seed_reports`` are applied with ``RemotePaneStore.apply_report`` and ``stopped`` marks
  the first run's pane stopped. Each ``input.reports`` entry is then one
  ``apply_report_panes`` call with an attention tracker over a real attention state
  manager; the tracker's ``apply`` and ``clear_after_injection`` calls and each store
  ``apply_report`` answer are logged. The result is whether the store accepted every
  measured report, each run's stored pane and its attention state afterwards.

A pane spec names its run by index (``run``) and carries ``injections``, ``tail`` and an
optional ``attention`` (``kind`` and ``reason``).
"""

from __future__ import annotations

import dataclasses
from collections.abc import Mapping
from typing import Any
from unittest import mock

from gobby.agents.attention_tracker import AgentAttentionTracker, AttentionClassification
from gobby.agents.prompt_detector import PromptDetector
from gobby.agents.stall_classifier import StallClassifier
from gobby.config.terminals import TerminalConfig
from gobby.hub.node_commands import ReportAgent
from gobby.hub.remote_pane import RemotePane, apply_report_panes, remote_pane_store
from gobby.storage.agents import AgentRun
from gobby.storage.attention import (
    AttentionState,
    AttentionStateManager,
    run_attention_entry_id,
)
from gobby.storage.terminals import Terminal
from gobby.terminals.composer_ledger import ComposerLedger, bind_composer_ledger
from tests.agents.detection_test_support import BundledDetectionRegistry
from tests.contracts.agents_launch_cases import LOCAL_MACHINE_ID, REMOTE_MACHINE_ID, CaseContext
from tests.contracts.agents_launch_node import idle_pass, launch_remote_run
from tests.contracts.agents_launch_recorder import DATETIME_PLACEHOLDER
from tests.contracts.agents_launch_terminate import (
    TERMINAL_ID,
    KillRecordingRuntime,
    seed_local_run,
)
from tests.contracts.vector_support import CallLog

FINGERPRINT = "a" * 64
WALL_CLOCK_FIELDS = ("since", "seen_at", "updated_at")
HELD_FACTS = {
    "status": "context_full",
    "turn_in_flight": False,
    "unsubmitted_input": True,
    "queued_message_prompt": False,
    "capacity_message": None,
    "quota": None,
}


def _attention(spec: Mapping[str, Any] | None) -> dict[str, Any] | None:
    if spec is None:
        return None
    return {
        "reason": str(spec["reason"]),
        "kind": str(spec["kind"]),
        "fingerprint": FINGERPRINT,
        "payload": {
            "kind": str(spec["reason"]),
            "excerpt": "synthetic prompt",
            "options": [],
            "fingerprint": FINGERPRINT,
        },
        "dismissed": False,
    }


def _pane(
    run_id: str, terminal_id: str, spec: Mapping[str, Any], *, idle: Any = None, composer: str
) -> dict[str, Any]:
    return {
        "run_id": run_id,
        "terminal_id": terminal_id,
        "pid": 4242,
        "locator": f"pane-{terminal_id}",
        "locator_key": f"synthetic-host:{terminal_id}",
        "workspace": None,
        "pane": {
            "attention": _attention(spec.get("attention")),
            "injections": int(spec.get("injections", 0)),
            "composer": {"state": composer, "line": None},
            "idle": idle,
            "tail": str(spec.get("tail", "synthetic pane\n")),
        },
        "sandbox": None,
    }


def _agents(
    context: CaseContext, machine_id: str, panes: list[dict[str, Any]]
) -> list[ReportAgent]:
    """The node double records the report as a case input; its copy becomes the agents."""
    return [
        ReportAgent.model_validate(entry) for entry in context.node.report_panes(machine_id, panes)
    ]


async def run_local_idle(context: CaseContext, case_input: Mapping[str, Any]) -> dict[str, Any]:
    """One idle pass over a local run, whose facts come from its own pane."""
    runtime = KillRecordingRuntime(calls=context.calls, snapshot_text=str(case_input["pane"]))
    run = seed_local_run(context, runtime)
    ledger = ComposerLedger()
    bind_composer_ledger(ledger)
    ledger.record_spawn(TERMINAL_ID, "")
    held = _pane(run.id, TERMINAL_ID, {}, idle=dict(HELD_FACTS), composer="draft")
    remote_pane_store().apply_report(
        LOCAL_MACHINE_ID, 1, _agents(context, LOCAL_MACHINE_ID, [held])
    )
    return await idle_pass(context, run, int(case_input.get("reprompts", 0)), runtime)


class _LoggedTracker(AgentAttentionTracker):
    """The real attention tracker, with each apply and injection clear logged first."""

    def __init__(self, calls: CallLog, **kwargs: Any) -> None:
        super().__init__(**kwargs)
        self._calls = calls

    async def apply(self, run: AgentRun, classification: AttentionClassification | None) -> None:
        reason = None if classification is None else classification.reason
        self._calls.record("tracker", "apply", (run.id, reason))
        await super().apply(run, classification)

    async def clear_after_injection(self, run: AgentRun) -> None:
        self._calls.record("tracker", "clear_after_injection", (run.id,))
        await super().clear_after_injection(run)


async def _direct(func: Any, *args: Any, **kwargs: Any) -> Any:
    return func(*args, **kwargs)


def _tracker(context: CaseContext, manager: AttentionStateManager) -> _LoggedTracker:
    detection = BundledDetectionRegistry()
    return _LoggedTracker(
        context.calls,
        run_db=_direct,
        prompt_detector=PromptDetector(detection, "claude"),
        stall_classifier=StallClassifier(detection, "claude"),
        terminal_config=TerminalConfig(),
        attention_manager=manager,
    )


def _report_agents(
    context: CaseContext, launched: list[tuple[AgentRun, Terminal]], panes: list[Any]
) -> list[ReportAgent]:
    specs = []
    for spec in panes:
        run, terminal = launched[int(spec.get("run", 0))]
        specs.append(_pane(run.id, terminal.id, spec, composer="empty"))
    return _agents(context, REMOTE_MACHINE_ID, specs)


def _seed_store(
    context: CaseContext, launched: list[tuple[AgentRun, Terminal]], case_input: Mapping[str, Any]
) -> None:
    store = remote_pane_store()
    first_run, first_terminal = launched[0]
    if case_input.get("record_tail"):
        store.record_tail(
            first_terminal.id, REMOTE_MACHINE_ID, first_run.id, "synthetic hub-side kill tail\n"
        )
    for report in case_input.get("seed_reports", []):
        agents = _report_agents(context, launched, list(report["panes"]))
        store.apply_report(REMOTE_MACHINE_ID, int(report["revision"]), agents)
    if case_input.get("stopped"):
        store.mark_stopped(first_terminal.id, REMOTE_MACHINE_ID)


def _pane_state(entry: RemotePane | None) -> Any:
    return (
        None
        if entry is None
        else {"run_id": entry.run_id, "pane": entry.pane, "stopped": entry.stopped}
    )


async def run_reported_pane(context: CaseContext, case_input: Mapping[str, Any]) -> dict[str, Any]:
    """Apply node reports' panes to the runs they name, in revision order."""
    launched = [
        await launch_remote_run(context, case_input) for _ in range(int(case_input.get("runs", 1)))
    ]
    _seed_store(context, launched, case_input)
    store = remote_pane_store()
    manager = AttentionStateManager(context.db, epoch="synthetic-epoch")
    tracker = _tracker(context, manager)
    accepted: list[bool] = []

    def logged_apply(
        machine_id: str, revision: int, agents: list[ReportAgent]
    ) -> dict[str, RemotePane] | None:
        previous = type(store).apply_report(store, machine_id, revision, agents)
        accepted.append(previous is not None)
        context.calls.record("remote_pane", "apply_report", (revision, previous is not None))
        return previous

    # The instance attribute logs each answer; the class's apply_report still does the work.
    with mock.patch.object(store, "apply_report", logged_apply):
        for report in case_input["reports"]:
            await apply_report_panes(
                context.db,
                tracker,
                machine_id=REMOTE_MACHINE_ID,
                revision=int(report["revision"]),
                agents=_report_agents(context, launched, list(report["panes"])),
                run_db=_direct,
            )
    return {
        "applied": all(accepted),
        "panes": [
            _pane_state(store.get(terminal.id, REMOTE_MACHINE_ID)) for _run, terminal in launched
        ],
        "attention": [
            _attention_state(manager.get(run_attention_entry_id(run.id)))
            for run, _terminal in launched
        ],
    }


def _attention_state(state: AttentionState | None) -> dict[str, Any] | None:
    """A run's attention state, its wall-clock stamps written as one token."""
    if state is None:
        return None
    fields = dataclasses.asdict(state)
    return {
        key: DATETIME_PLACEHOLDER if key in WALL_CLOCK_FIELDS and value is not None else value
        for key, value in fields.items()
    }
