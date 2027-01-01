"""Parameter decoders, the op table and lazy resolution of worker ops."""

import asyncio
import inspect
import json
import os
import subprocess
import sys
from dataclasses import dataclass
from datetime import UTC, datetime
from pathlib import Path
from types import MappingProxyType, SimpleNamespace
from typing import Any, Literal, cast
from unittest.mock import AsyncMock

import pytest

import gobby
from gobby.events.wake_batch import in_notice_dispatch
from gobby.hub.caller_scope import require_machine_owned
from gobby.storage.terminals import Terminal
from gobby.terminals.write_coordinator import WriteRequest
from gobby.utils.session_context import is_daemon_execution
from gobby.worker import decode, mailbox, ops
from gobby.worker.decode import DecodeError
from gobby.worker.gate import owner_scope
from gobby.worker.ops import DomainOp, OpRegistrationError, resolve

NOT_CALLABLE_CONSTANT = 3


@dataclass(frozen=True)
class Window:
    start: datetime
    label: str = "w"


@dataclass(frozen=True)
class Labelled:
    mode: Literal["alpha", "beta"]
    flag: Literal[1, 2]


@dataclass(frozen=True)
class Strict:
    name: str
    count: int = 0


@dataclass(frozen=True)
class Holder:
    items: set[int]


@dataclass(frozen=True)
class Bounded:
    count: int

    def __post_init__(self) -> None:
        if self.count > 10:
            raise ValueError("count is over the bound")


def sync_op(value: str) -> str:
    return value


async def async_op(value: str) -> str:
    return value


def defaults_op(a: str, b: int = 0) -> str:
    return f"{a}{b}"


def needs_two(first: str, second: str) -> str:
    return f"{first}{second}"


def positional_only_op(value: str, /) -> str:
    return value


def var_keyword_op(**params: object) -> object:
    return params


def test_optional_datetime_null() -> None:
    spec = decode.Optional(decode.IsoDatetime())

    assert spec.decode(None) is None
    assert spec.decode("2026-11-18T12:00:00+00:00") == datetime(2026, 11, 18, 12, tzinfo=UTC)


def test_iso_datetime_bad_text_is_decode_error() -> None:
    with pytest.raises(DecodeError):
        decode.IsoDatetime().decode("not a date")
    with pytest.raises(DecodeError):
        decode.IsoDatetime().decode(12)


def test_scalar_specs_are_strict_about_type() -> None:
    with pytest.raises(DecodeError):
        decode.Int().decode(True)
    with pytest.raises(DecodeError):
        decode.Bool().decode(1)
    with pytest.raises(DecodeError):
        decode.Str().decode(1)
    assert decode.Anything().decode([1, "x"]) == [1, "x"]


def test_json_object_requires_str_keys() -> None:
    assert decode.JsonObject().decode({"a": 1}) == {"a": 1}
    with pytest.raises(DecodeError):
        decode.JsonObject().decode([1])
    with pytest.raises(DecodeError):
        decode.JsonObject().decode({1: "non-str key"})


def test_dataclass_decoder_rejects_unknown_field() -> None:
    spec = decode.DataclassFields(Strict)

    with pytest.raises(DecodeError):
        spec.decode({"name": "a", "extra": 1})
    with pytest.raises(DecodeError):
        spec.decode({"count": 1})  # required field "name" is absent
    assert spec.decode({"name": "a"}) == Strict(name="a", count=0)


def test_dataclass_decoder_decodes_datetime_field() -> None:
    window = decode.DataclassFields(Window).decode({"start": "2026-11-18T12:00:00+00:00"})

    assert window == Window(start=datetime(2026, 11, 18, 12, tzinfo=UTC), label="w")
    assert isinstance(window, Window)
    assert isinstance(window.start, datetime)


def test_dataclass_decoder_validates_literal_field() -> None:
    spec = decode.DataclassFields(Labelled)

    assert spec.decode({"mode": "alpha", "flag": 1}) == Labelled(mode="alpha", flag=1)
    with pytest.raises(DecodeError):
        spec.decode({"mode": "gamma", "flag": 1})
    with pytest.raises(DecodeError):
        spec.decode({"mode": 1, "flag": 1})
    # True equals 1 in Python, but its JSON type is not the literal's type.
    with pytest.raises(DecodeError):
        spec.decode({"mode": "alpha", "flag": True})


def test_write_request_decodes_without_terminal() -> None:
    spec = decode.DataclassFields(WriteRequest)

    request = spec.decode(
        {
            "terminal_id": "t-1",
            "action_key": "a-1",
            "origin": "operator",
            "kind": "text",
            "payload": "ls",
            "submit": True,
        }
    )

    assert request == WriteRequest(
        terminal_id="t-1",
        action_key="a-1",
        origin="operator",
        kind="text",
        payload="ls",
        submit=True,
    )
    assert isinstance(request, WriteRequest)
    assert request.terminal is None
    with pytest.raises(DecodeError):
        spec.decode(
            {
                "terminal_id": "t-1",
                "action_key": "a-1",
                "origin": "robot",
                "kind": "text",
                "payload": "",
            }
        )


def test_write_request_decodes_with_terminal() -> None:
    spec = decode.DataclassFields(WriteRequest)
    terminal_json: dict[str, Any] = {
        "id": "term-1",
        "backend": "tmux",
        "ownership": "daemon",
        "state": "running",
        "machine_id": "machine-1",
        "project_id": "project-1",
        "created_at": "2026-11-18T12:00:00+00:00",
        "updated_at": "2026-11-18T12:01:00+00:00",
        "attempt_generation": 1,
        "attempt_started_at": "2026-11-18T12:00:00+00:00",
        "unresolved_writes": {},
    }

    request = spec.decode(
        {
            "terminal_id": "term-1",
            "action_key": "a-1",
            "origin": "automatic",
            "kind": "key",
            "payload": "Enter",
            "terminal": terminal_json,
        }
    )

    assert isinstance(request, WriteRequest)
    assert isinstance(request.terminal, Terminal)
    assert request.terminal.created_at == datetime(2026, 11, 18, 12, tzinfo=UTC)
    assert request.terminal.unresolved_writes == {}
    assert request.terminal.liveness_at is None


def test_unsupported_annotation_is_registration_error() -> None:
    # The field annotation set[int] is outside the 5.12 table.
    with pytest.raises(TypeError):
        decode.DataclassFields(Holder)
    with pytest.raises(TypeError):
        decode.spec_for(complex)
    with pytest.raises(TypeError):
        decode.spec_for(list[str])


def test_dataclass_constructor_failure_is_decode_error() -> None:
    # The constructor's own validation rejects the value, so it is a decode failure.
    spec = decode.DataclassFields(Bounded)

    assert spec.decode({"count": 3}) == Bounded(count=3)
    with pytest.raises(DecodeError):
        spec.decode({"count": 11})


def test_dataclass_string_target_resolves_lazily() -> None:
    spec = decode.DataclassFields(f"{__name__}:Strict")

    assert spec.decode({"name": "lazy"}) == Strict(name="lazy", count=0)


class _WakeOwner:
    def __init__(self, dispatcher: SimpleNamespace) -> None:
        self.wake_dispatcher = dispatcher


def _wake_op(owner: _WakeOwner, name: str, **params: object) -> dict[str, object]:
    op = ops.OPS[name]
    decoded = {key: spec.decode(params[key]) for key, spec in op.params.items()}
    with owner_scope(owner):
        return cast(dict[str, object], resolve(op)(**decoded))


@pytest.mark.asyncio
@pytest.mark.parametrize("notice", [False, True])
async def test_mailbox_wake_ops_return_while_dispatch_is_blocked(
    monkeypatch: pytest.MonkeyPatch,
    notice: bool,
) -> None:
    monkeypatch.setattr(mailbox, "_MAX_JOBS", 1)
    started = asyncio.Event()
    release = asyncio.Event()
    finished = asyncio.Event()
    outcomes: list[dict[str, object]] = [
        {"session_id": "first", "delivered": True},
        {"session_id": "second", "delivered": False},
    ]

    async def dispatch(_session_ids: list[str]) -> list[dict[str, object]]:
        assert in_notice_dispatch() is notice
        started.set()
        await release.wait()
        finished.set()
        return outcomes

    batch = AsyncMock(side_effect=dispatch)
    owner = _WakeOwner(SimpleNamespace(dispatch_live_wakes=batch))
    try:
        async with asyncio.timeout(2):
            submit = "submit_notice_wakes" if notice else "submit_live_wakes"
            receipt = _wake_op(owner, submit, session_ids=["first", "second"])
            assert receipt["status"] == "submitted"
            ticket = receipt["job_id"]
            await started.wait()
            assert _wake_op(owner, "poll_live_wakes", job_id=ticket) == {"status": "pending"}
            assert _wake_op(owner, "submit_live_wakes", session_ids=["third"]) == {
                "status": "capacity"
            }
            release.set()
            await finished.wait()
            assert _wake_op(owner, "poll_live_wakes", job_id=ticket) == {
                "status": "complete",
                "outcomes": outcomes,
            }
            assert _wake_op(owner, "poll_live_wakes", job_id=ticket) == {"status": "unknown"}
        batch.assert_awaited_once_with(["first", "second"])
    finally:
        await mailbox.close_wake_jobs(owner)


@pytest.mark.asyncio
async def test_mailbox_wake_ops_join_dispatch_on_owner_close() -> None:
    started = asyncio.Event()
    stopped = asyncio.Event()

    async def dispatch(_session_id: str) -> dict[str, object]:
        started.set()
        try:
            await asyncio.Future[None]()
        finally:
            stopped.set()
        return {}

    single = AsyncMock(side_effect=dispatch)
    owner = _WakeOwner(SimpleNamespace(dispatch_live_wake=single))
    async with asyncio.timeout(2):
        try:
            receipt = _wake_op(owner, "submit_live_wakes", session_ids=["first"])
            await started.wait()
        finally:
            await mailbox.close_wake_jobs(owner)
        assert stopped.is_set()
        assert _wake_op(owner, "poll_live_wakes", job_id=receipt["job_id"]) == {"status": "unknown"}
    single.assert_awaited_once_with("first")


def test_op_table_at_this_head() -> None:
    assert isinstance(ops.OPS, MappingProxyType)
    assert set(ops.OPS) == {
        "mcp_tool_policy",
        "mcp_internal_inventory",
        "release_composer",
        "finalize_resume_handoff",
        "consume_and_schedule_handoff_compact_continuation",
        "handoff_delivery",
        "composer.record_submit",
        "composer.record_queued_submit",
        "composer.open_wait",
        "composer.close_wait",
        "composer.block",
        "recovery.hook_inbox_drain",
        "recovery.hook_barrier_classification",
        "recovery.restart_recovery_ready",
        "recovery.restart_session_reconciliation",
        "recovery.dead_handoff_resume",
        "recovery.wake_replay_open",
        "submit_live_wakes",
        "submit_notice_wakes",
        "poll_live_wakes",
        "recovery.feedback_orphan_mark",
        "recovery.memory_dream_reconcile",
        "recovery.worktree_delete_recovery",
        "recovery.agent_run_reconciliation",
        "recovery.fenced_run_ids",
        "recovery.sandbox_reaping",
        "recovery.completion_subscriber_recovery",
        "recovery.agent_lifecycle_monitor",
        "recovery.pipeline_recovery",
        "cron.startup_reconcile",
        "cron.pipeline_failure",
        "cron.agent_spawn",
        "cron.pipeline_dispatch",
        "cron.code_index_nightly_repair",
        "cron.code_index_prune",
        "cron.memory_dream",
        "cron.agent_workspaces",
        "cron.feedback_review",
        "cron.project_purge",
        "cron.action_poll",
        "cron.pipeline_continue",
        "cron.pipeline_poll",
        "cron.action_release",
        "periodic.schedule",
        "periodic.start",
        "periodic.poll",
        # One start op per entry of the compiled worker start list.
        "services.start.message_processor",
        "services.start.owner_loop_bindings",
        "services.start.coordination_waits",
        "services.start.http_serve",
        "services.start.web_chat_runtime",
        "services.start.generation_endpoint_health",
        "services.start.terminal_host",
        "services.start.websocket_server",
        "services.start.mcp_connections",
        "services.start.code_index_bm25",
        "services.start.embedding_check",
        "services.start.expansion_cleanup",
        "services.start.vector_store",
        "services.start.code_index_tasks",
        "services.start.ui_development_server",
        "services.start.startup_ready",
        # The communications slot of the recovery order and its inbound open.
        "services.communications_start",
        "services.communications_inbound_open",
        # The communications domain ops.
        "communications.session_status_transition",
        "communications.mirror_session_message",
        "communications.retry_transcript_deliveries",
        "communications.transcript_mirror_start_offset",
        "communications.hold_transcript_message",
        "communications.get_transcript_delivery",
        "communications.send",
        # The lifecycle ops: DAEMON BACK, the restart start proof and managed activation.
        "restart_notice",
        "restart_start_proof",
        "admit_managed_activation",
        # The terminal lifecycle ops of the native terminal WebSocket family.
        "spawn_web_terminal",
        "terminate_terminal",
        "resize_terminal",
        "terminal_focus_changed",
        "terminal_inventory_processes",
        "workspace_spawns_in_flight",
        "terminal_spawns_in_doubt",
        "terminal_operator_write",
        "send_keys_target_refusal",
        "recipient_policy",
        "capture_terminal",
        "write_terminal",
        "agent_runtime_spawn",
        # The native completion deliverer's two delivery ops.
        "agents.deliver_existing_terminal_run",
        "agents.deliver_composed_terminal_run",
        # The remote run reconcile the native unhealthy-run sweep calls after each pass.
        "agents.reconcile_remote_runs",
        # The interim closure-policy evaluation for native closes (D41), dormant until bound.
        "evaluate_closure_policy",
        "refresh_landed_index",
    }


def test_provisional_resume_finalization_op_accepts_only_handoff_ids() -> None:
    registration = ops.OPS.get("finalize_resume_handoff")

    assert registration is not None
    assert set(registration.params) == {
        "original_run_id",
        "successor_run_id",
        "child_session_id",
    }
    assert inspect.iscoroutinefunction(resolve(registration))


def test_a_var_keyword_op_is_refused_at_registration() -> None:
    probe = DomainOp(name="probe", func=f"{__name__}:var_keyword_op", params={"a": decode.Int()})

    with pytest.raises(OpRegistrationError, match="declared parameters the op does not take"):
        resolve(probe)


def test_import_is_lazy() -> None:
    probe = DomainOp(name="r0-probe", func="r0_probe_missing_module:call", params={})

    table = ops._build((probe,))

    assert probe.name in table
    assert "r0_probe_missing_module" not in sys.modules
    with pytest.raises(OpRegistrationError):
        resolve(probe)


def test_importing_op_table_loads_no_other_gobby_module() -> None:
    src = Path(gobby.__file__).resolve().parents[1]
    code = (
        "import json, sys\n"
        "import gobby.worker.ops\n"
        "print(json.dumps(sorted(m for m in sys.modules if m.startswith('gobby'))))\n"
    )
    env = {**os.environ, "PYTHONPATH": str(src)}

    done = subprocess.run(
        [sys.executable, "-c", code], env=env, capture_output=True, text=True, check=True
    )

    loaded = json.loads(done.stdout)
    extra = [m for m in loaded if m != "gobby" and not m.startswith("gobby.worker")]
    assert extra == []


def test_registration_checks() -> None:
    resolved = resolve(DomainOp("ok", f"{__name__}:sync_op", {"value": decode.Str()}))
    assert resolved is sync_op

    defaults = resolve(DomainOp("defaults", f"{__name__}:defaults_op", {"a": decode.Str()}))
    assert defaults is defaults_op

    bad_ops = [
        # A declared name the function does not take.
        DomainOp(
            "undeclared", f"{__name__}:sync_op", {"value": decode.Str(), "extra": decode.Str()}
        ),
        # A required parameter the op does not declare.
        DomainOp("missing", f"{__name__}:needs_two", {"first": decode.Str()}),
        # Keyword calls cannot reach a positional-only parameter.
        DomainOp("positional", f"{__name__}:positional_only_op", {"value": decode.Str()}),
        # No module:qualname separator.
        DomainOp("no-separator", "no_separator_here", {}),
        # The qualname names nothing in the module.
        DomainOp("no-attr", f"{__name__}:no_such_name", {}),
        # The qualname names something that is not callable.
        DomainOp("not-callable", f"{__name__}:NOT_CALLABLE_CONSTANT", {}),
        # The module does not exist.
        DomainOp("no-module", "r0_probe_missing_module:call", {}),
    ]
    for bad in bad_ops:
        with pytest.raises(OpRegistrationError):
            resolve(bad)


def test_duplicate_op_names_are_rejected() -> None:
    first = DomainOp("dup", f"{__name__}:sync_op", {})
    second = DomainOp("dup", f"{__name__}:async_op", {})

    with pytest.raises(OpRegistrationError):
        ops._build((first, second))


def test_sync_and_async_ops() -> None:
    sync_fn = resolve(DomainOp("s", f"{__name__}:sync_op", {"value": decode.Str()}))
    async_fn = resolve(DomainOp("a", f"{__name__}:async_op", {"value": decode.Str()}))

    assert sync_fn is sync_op
    assert not inspect.iscoroutinefunction(sync_fn)
    assert inspect.iscoroutinefunction(async_fn)
    assert asyncio.run(async_fn(value="v")) == "v"


def test_ops_docstring_states_caller_facts() -> None:
    # A worker op binds no caller and no daemon-owned execution.
    # Returning without raising is the fact: no caller is bound, so nothing is refused.
    require_machine_owned("machine-r0")
    assert is_daemon_execution() is False

    doc = ops.__doc__ or ""
    assert "require_machine_owned" in doc
    assert "is_daemon_execution" in doc
