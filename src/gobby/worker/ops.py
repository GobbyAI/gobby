"""Allow-listed domain-invocation op table.

Each served op has one ``DomainOp(...)`` entry in ``_REGISTRATIONS``, among them the
recovery ops of ``gobby.worker.recovery`` and the periodic ops.

Caller ownership. The facade binds no caller and no daemon-owned
execution for an op. Unless the op binds a caller itself, ``require_machine_owned``
returns at once because no caller scope is bound (``gobby.hub.caller_scope``), and
``is_daemon_execution`` reads False (``gobby.utils.session_context``). A native route that
exposes such an op checks machine ownership itself before it calls the op.
``mcp_tool_policy`` binds the scope user its request's typed ``authority`` carries for
each phase, so machine ownership is checked under that user. Cron action handlers
validate their native claims and use the cron executor's daemon-owned effect scope.

Resolution is lazy. Importing this module imports no module that an op names, so a
registration names its function as a ``"module:qualname"`` string.
"""

from __future__ import annotations

import functools
import importlib
import inspect
import types
from collections.abc import Callable, Mapping
from dataclasses import dataclass

from gobby.worker.decode import (
    Anything,
    Bool,
    DataclassFields,
    Int,
    IsoDatetime,
    JsonObject,
    Literal,
    Optional,
    Spec,
    Str,
    StrArray,
)


class OpRegistrationError(Exception):
    """An op registration names a function that cannot serve it."""


@dataclass(frozen=True)
class DomainOp:
    """One allow-listed domain op. ``func`` is resolved on first use."""

    name: str
    func: str
    params: Mapping[str, Spec]


def _build(ops: tuple[DomainOp, ...]) -> Mapping[str, DomainOp]:
    table: dict[str, DomainOp] = {}
    for op in ops:
        if op.name in table:
            raise OpRegistrationError(f"duplicate op name: {op.name}")
        table[op.name] = op
    return types.MappingProxyType(table)


_CRON_CLAIM = {"claim": DataclassFields("gobby.worker.cron_actions:NativeCronClaim")}

# The five identity fields every live-terminal guard checks.
_TERMINAL_IDENTITY: dict[str, Spec] = {
    "session_id": Str(),
    "machine_id": Str(),
    "project_id": Str(),
    "source": Str(),
    "external_id": Str(),
}

_REGISTRATIONS: tuple[DomainOp, ...] = (
    # One DomainOp(name=..., func="module:qualname", params={...}) line per op.
    DomainOp(
        name="mcp_internal_inventory",
        func="gobby.worker.mcp_policy:mcp_internal_inventory",
        params={},
    ),
    DomainOp(
        name="mcp_tool_policy",
        func="gobby.worker.mcp_policy:mcp_tool_policy",
        params={"request": JsonObject()},
    ),
    DomainOp(
        name="release_composer",
        func="gobby.worker.terminal_ops:release_composer",
        params={"session_id": Str(), "caller_session_id": Optional(Str())},
    ),
    DomainOp(
        name="finalize_resume_handoff",
        func="gobby.worker.hook_ops:finalize_resume_handoff",
        params={"original_run_id": Str(), "successor_run_id": Str(), "child_session_id": Str()},
    ),
    DomainOp(
        name="consume_and_schedule_handoff_compact_continuation",
        func="gobby.worker.hook_ops:consume_and_schedule_handoff_compact_continuation",
        params=_TERMINAL_IDENTITY,
    ),
    # Throwaway D75 and composer ledger ops; S3-DELETE deletes them.
    DomainOp(
        name="handoff_delivery",
        func="gobby.worker.hook_ops:handoff_delivery",
        params={
            "entry": Literal(("after_tool", "stop", "compact_boundary", "codex_compact_watch")),
            **_TERMINAL_IDENTITY,
            "mcp_server": Optional(Str()),
            "mcp_tool": Optional(Str()),
            "tool_output": Optional(Anything()),
            "tool_outcome": Optional(JsonObject()),
        },
    ),
    DomainOp(
        name="composer.record_submit",
        func="gobby.worker.composer_ops:record_submit",
        params={**_TERMINAL_IDENTITY, "submitted_at": Optional(IsoDatetime())},
    ),
    DomainOp(
        name="composer.record_queued_submit",
        func="gobby.worker.composer_ops:record_queued_submit",
        params={**_TERMINAL_IDENTITY, "consumed_at": IsoDatetime()},
    ),
    DomainOp(
        name="composer.open_wait",
        func="gobby.worker.composer_ops:open_wait",
        params=_TERMINAL_IDENTITY,
    ),
    DomainOp(
        name="composer.close_wait",
        func="gobby.worker.composer_ops:close_wait",
        params={
            **_TERMINAL_IDENTITY,
            "outcome": Literal(("resumed", "abandoned", "ambiguous")),
        },
    ),
    DomainOp(
        name="composer.block",
        func="gobby.worker.composer_ops:block",
        params={**_TERMINAL_IDENTITY, "reason": Literal(("provider_limit",))},
    ),
    DomainOp(
        name="recovery.hook_inbox_drain",
        func="gobby.worker.recovery:hook_inbox_drain",
        params={"restart_horizon_ms": Int()},
    ),
    DomainOp(
        name="recovery.hook_barrier_classification",
        func="gobby.worker.recovery:hook_barrier_classification",
        params={
            "replayed": Int(),
            "timed_out": Bool(),
            "unresolved_run_ids": StrArray(),
            "unresolved_session_ids": StrArray(),
            "residue_hook_count": Int(),
            "live_hook_count": Int(),
            "receipt_count": Int(),
        },
    ),
    DomainOp(
        name="recovery.restart_recovery_ready",
        func="gobby.worker.recovery:restart_recovery_ready",
        params={"failed_steps": StrArray()},
    ),
    # One start op per worker start-list entry, in start order.
    DomainOp(
        name="services.start.message_processor",
        func="gobby.worker.services:start_message_processor",
        params={},
    ),
    DomainOp(
        name="services.start.owner_loop_bindings",
        func="gobby.worker.services:start_owner_loop_bindings",
        params={},
    ),
    DomainOp(
        name="services.start.coordination_waits",
        func="gobby.worker.services:start_coordination_waits",
        params={},
    ),
    DomainOp(
        name="services.start.http_serve",
        func="gobby.worker.services:start_http_serve",
        params={"lifespan": StrArray()},
    ),
    DomainOp(
        name="services.start.web_chat_runtime",
        func="gobby.worker.services:start_web_chat_runtime",
        params={},
    ),
    DomainOp(
        name="services.start.generation_endpoint_health",
        func="gobby.worker.services:start_generation_endpoint_health",
        params={},
    ),
    DomainOp(
        name="services.start.terminal_host",
        func="gobby.worker.services:start_terminal_host",
        params={},
    ),
    DomainOp(
        name="services.start.websocket_server",
        func="gobby.worker.services:start_websocket_server",
        params={},
    ),
    DomainOp(
        name="services.start.mcp_connections",
        func="gobby.worker.services:start_mcp_connections",
        params={},
    ),
    DomainOp(
        name="services.start.code_index_bm25",
        func="gobby.worker.services:start_code_index_bm25",
        params={},
    ),
    DomainOp(
        name="services.start.embedding_check",
        func="gobby.worker.services:start_embedding_check",
        params={},
    ),
    DomainOp(
        name="services.start.expansion_cleanup",
        func="gobby.worker.services:start_expansion_cleanup",
        params={},
    ),
    DomainOp(
        name="services.start.vector_store",
        func="gobby.worker.services:start_vector_store",
        params={},
    ),
    DomainOp(
        name="services.start.code_index_tasks",
        func="gobby.worker.services:start_code_index_tasks",
        params={"bm25_ready": Bool()},
    ),
    DomainOp(
        name="services.start.ui_development_server",
        func="gobby.worker.services:start_ui_development_server",
        params={},
    ),
    DomainOp(
        name="services.start.startup_ready",
        func="gobby.worker.services:start_startup_ready",
        params={},
    ),
    # The communications slot of the recovery order and its inbound open.
    DomainOp(
        name="services.communications_start",
        func="gobby.worker.services:communications_start",
        params={},
    ),
    DomainOp(
        name="services.communications_inbound_open",
        func="gobby.worker.services:communications_inbound_open",
        params={},
    ),
    DomainOp(
        name="communications.session_status_transition",
        func="gobby.worker.session_status:session_status_transition",
        params={
            "session_id": Str(),
            "project_id": Str(),
            "agent_run_id": Optional(Str()),
            "status": Str(),
            "transitioned_at": Str(),
            "seq_num": Optional(Int()),
            "source": Str(),
            "session_ref": Optional(Str()),
        },
    ),
    # Native adapter sends until COMMS-2 owns the connections (CP-WAVE5-CUT).
    DomainOp(
        name="communications.send",
        func="gobby.worker.services:communications_send",
        params={
            "mode": Literal(values=("message", "proactive")),
            "channel_name": Str(),
            "content": Str(),
            "session_id": Optional(Str()),
            "metadata": Optional(JsonObject()),
            "conversation_id": Optional(Str()),
            "content_type": Optional(Str()),
        },
    ),
    DomainOp(
        name="communications.mirror_session_message",
        func="gobby.worker.session_transcript_mirror:mirror_session_message",
        params={
            "session_id": Str(),
            "message_id": Str(),
            "content": Str(),
            "metadata": Optional(JsonObject()),
        },
    ),
    DomainOp(
        name="communications.retry_transcript_deliveries",
        func="gobby.worker.session_transcript_mirror:retry_transcript_deliveries",
        params={"session_id": Str()},
    ),
    DomainOp(
        name="communications.transcript_mirror_start_offset",
        func="gobby.worker.session_transcript_mirror:transcript_mirror_start_offset",
        params={"session_id": Str()},
    ),
    DomainOp(
        name="communications.hold_transcript_message",
        func="gobby.worker.session_transcript_mirror:hold_transcript_message",
        params={
            "session_id": Str(),
            "message_id": Str(),
            "content": Str(),
            "metadata": JsonObject(),
        },
    ),
    DomainOp(
        name="communications.get_transcript_delivery",
        func="gobby.worker.session_transcript_mirror:get_transcript_delivery",
        params={"session_id": Str(), "message_id": Str()},
    ),
    # The native completion deliverer's two delivery ops.
    DomainOp(
        name="agents.deliver_existing_terminal_run",
        func="gobby.worker.agent_completion:deliver_existing_terminal_run",
        params={"run_id": Str(), "message": Optional(Str())},
    ),
    DomainOp(
        name="agents.deliver_composed_terminal_run",
        func="gobby.worker.agent_completion:deliver_composed_terminal_run",
        params={"run_id": Str(), "result": Optional(JsonObject()), "message": Str()},
    ),
    # The remote run reconcile the native unhealthy-run sweep calls after each pass.
    DomainOp(
        name="agents.reconcile_remote_runs",
        func="gobby.worker.remote_reconcile:reconcile_remote_runs",
        params={},
    ),
    DomainOp(
        name="agent_runtime_spawn",
        func="gobby.worker.agent_runtime_spawn:agent_runtime_spawn",
        params={
            "argv": StrArray(),
            "env": JsonObject(),
            "project_id": Str(),
            "machine_id": Str(),
            "child_session_id": Str(),
            "parent_session_id": Str(),
            "agent_run_id": Str(),
            "title": Optional(Str()),
            "auth_cli": Str(),
            "cwd": Str(),
            "timeout_ms": Int(),
            "retry_terminal_id": Optional(Str()),
        },
    ),
    DomainOp(
        name="recovery.restart_session_reconciliation",
        func="gobby.worker.recovery:restart_session_reconciliation",
        params={
            "restart_horizon_ms": Int(),
            "excluded_session_ids": StrArray(),
            "recovery_safe": Bool(),
        },
    ),
    DomainOp(
        name="recovery.dead_handoff_resume",
        func="gobby.worker.recovery:dead_handoff_resume",
        params={"barrier_complete": Bool(), "held_session_ids": StrArray()},
    ),
    DomainOp(
        name="recovery.wake_replay_open",
        func="gobby.worker.recovery:wake_replay_open",
        params={"held_session_ids": StrArray()},
    ),
    DomainOp(
        name="submit_live_wakes",
        func="gobby.worker.mailbox:submit_live_wakes",
        params={"session_ids": StrArray()},
    ),
    DomainOp(
        name="submit_notice_wakes",
        func="gobby.worker.mailbox:submit_notice_wakes",
        params={"session_ids": StrArray()},
    ),
    DomainOp(
        name="poll_live_wakes",
        func="gobby.worker.mailbox:poll_live_wakes",
        params={"job_id": Str()},
    ),
    # Lifecycle ops of the Rust-mode supervisor. No float decoder exists, so a budget in
    # seconds travels as decimal text.
    DomainOp(
        name="restart_notice",
        func="gobby.worker.lifecycle_ops:restart_notice",
        params={"notice": Literal(values=("back",)), "timeout_seconds": Str()},
    ),
    DomainOp(
        name="restart_start_proof",
        func="gobby.worker.lifecycle_ops:restart_start_proof",
        params={"action": Literal(values=("begin", "poll")), "proof_id": Str()},
    ),
    DomainOp(
        name="admit_managed_activation",
        func="gobby.worker.lifecycle_ops:admit_managed_activation",
        params={
            "method": Str(),
            "raw_path": Str(),
            "query_string": Str(),
            "body": Str(),
            "headers": Str(),
            "budget_ms": Int(),
        },
    ),
    DomainOp(
        name="recovery.feedback_orphan_mark",
        func="gobby.worker.recovery:feedback_orphan_mark",
        params={},
    ),
    DomainOp(
        name="recovery.memory_dream_reconcile",
        func="gobby.worker.recovery:memory_dream_reconcile",
        params={},
    ),
    DomainOp(
        name="recovery.worktree_delete_recovery",
        func="gobby.worker.recovery:worktree_delete_recovery",
        params={},
    ),
    DomainOp(
        name="recovery.agent_run_reconciliation",
        func="gobby.worker.recovery:agent_run_reconciliation",
        params={"run_ids": Optional(StrArray()), "excluded_run_ids": StrArray()},
    ),
    DomainOp(
        name="recovery.fenced_run_ids",
        func="gobby.worker.recovery:fenced_run_ids",
        params={},
    ),
    DomainOp(
        name="recovery.sandbox_reaping",
        func="gobby.worker.recovery:sandbox_reaping",
        params={},
    ),
    DomainOp(
        name="recovery.completion_subscriber_recovery",
        func="gobby.worker.recovery:completion_subscriber_recovery",
        params={"held_session_ids": StrArray()},
    ),
    DomainOp(
        name="recovery.agent_lifecycle_monitor",
        func="gobby.worker.recovery:agent_lifecycle_monitor",
        params={"barrier_complete": Bool()},
    ),
    DomainOp(
        name="recovery.pipeline_recovery",
        func="gobby.worker.recovery:pipeline_recovery",
        params={"barrier_complete": Bool(), "held_session_ids": StrArray()},
    ),
    DomainOp(
        name="cron.startup_reconcile",
        func="gobby.worker.periodic.cron:startup_reconcile",
        params={},
    ),
    DomainOp(
        name="cron.pipeline_failure",
        func="gobby.worker.cron_actions:pipeline_failure",
        params={"project_id": Str(), "execution_id": Str(), "error": Str()},
    ),
    DomainOp("cron.agent_spawn", "gobby.worker.cron_actions:agent_spawn", _CRON_CLAIM),
    DomainOp("cron.pipeline_dispatch", "gobby.worker.cron_actions:pipeline_dispatch", _CRON_CLAIM),
    DomainOp(
        "cron.code_index_nightly_repair",
        "gobby.worker.cron_actions:code_index_nightly_repair",
        _CRON_CLAIM,
    ),
    DomainOp("cron.code_index_prune", "gobby.worker.cron_actions:code_index_prune", _CRON_CLAIM),
    DomainOp("cron.memory_dream", "gobby.worker.cron_actions:memory_dream", _CRON_CLAIM),
    DomainOp("cron.agent_workspaces", "gobby.worker.cron_actions:agent_workspaces", _CRON_CLAIM),
    DomainOp("cron.feedback_review", "gobby.worker.cron_actions:feedback_review", _CRON_CLAIM),
    DomainOp("cron.project_purge", "gobby.worker.cron_actions:project_purge", _CRON_CLAIM),
    DomainOp("cron.action_poll", "gobby.worker.cron_actions:action_poll", _CRON_CLAIM),
    DomainOp("cron.pipeline_continue", "gobby.worker.cron_actions:pipeline_continue", _CRON_CLAIM),
    DomainOp("cron.pipeline_poll", "gobby.worker.cron_actions:pipeline_poll", _CRON_CLAIM),
    DomainOp("cron.action_release", "gobby.worker.cron_actions:action_release", _CRON_CLAIM),
    DomainOp(
        name="periodic.schedule",
        func="gobby.worker.periodic.runtime:periodic_schedule",
        params={"generation": Int(), "bound_natives": StrArray()},
    ),
    DomainOp(
        name="periodic.start",
        func="gobby.worker.periodic.runtime:periodic_start",
        params={
            "group": Str(),
            "attempt": Str(),
            "segment": Int(),
            "deadline_ms": Optional(Int()),
            "skip_scopes": StrArray(),
        },
    ),
    DomainOp(
        name="periodic.poll",
        func="gobby.worker.periodic.runtime:periodic_poll",
        params={"group": Str(), "attempt": Str(), "segment": Int()},
    ),
    # Terminal lifecycle ops of the native terminal WebSocket family.
    DomainOp(
        name="spawn_web_terminal",
        func="gobby.worker.terminal_ops:spawn_web_terminal",
        params={
            "project_id": Str(),
            "rows": Int(),
            "cols": Int(),
            "cwd": Anything(),
            "command": StrArray(),
            "terminal_theme": Optional(JsonObject()),
        },
    ),
    DomainOp(
        name="terminate_terminal",
        func="gobby.worker.terminal_ops:terminate_terminal",
        params={"terminal_id": Str()},
    ),
    DomainOp(
        name="terminal_inventory_processes",
        func="gobby.worker.terminal_ops:terminal_inventory_processes",
        params={"pids": JsonObject()},
    ),
    DomainOp(
        name="workspace_spawns_in_flight",
        func="gobby.worker.terminal_ops:workspace_spawns_in_flight",
        params={"pane_ids": StrArray()},
    ),
    DomainOp(
        name="terminal_spawns_in_doubt",
        func="gobby.worker.terminal_ops:terminal_spawns_in_doubt",
        params={"terminal_ids": StrArray()},
    ),
    DomainOp(
        name="terminal_focus_changed",
        func="gobby.worker.terminal_ops:terminal_focus_changed",
        params={
            "kind": Literal(("refill_pending", "snapshot", "change")),
            "epoch": Str(),
            "generation": Int(),
            "sequence": Int(),
            "focused_terminals": Optional(StrArray()),
            "terminal_id": Optional(Str()),
            "focused": Optional(Bool()),
        },
    ),
    DomainOp(
        name="terminal_operator_write",
        func="gobby.worker.terminal_ops:terminal_operator_write",
        params={
            "terminal_id": Str(),
            "attachment_id": Str(),
            "action_key": Str(),
            "kind": Literal(("input", "paste")),
            "payload": Str(),
            "terminal": DataclassFields("gobby.storage.terminals:Terminal"),
        },
    ),
    DomainOp(
        name="resize_terminal",
        func="gobby.worker.terminal_ops:resize_terminal",
        params={
            "terminal_id": Str(),
            "host_epoch": Optional(Str()),
            "attempt_generation": Int(),
            "rows": Int(),
            "cols": Int(),
        },
    ),
    DomainOp(
        name="send_keys_target_refusal",
        func="gobby.worker.terminal_ops:send_keys_target_refusal",
        params={
            "session_id": Str(),
            "terminal_context": Optional(JsonObject()),
            "clear_held": Bool(),
            "composer_gate": Bool(),
        },
    ),
    DomainOp(
        name="recipient_policy",
        func="gobby.worker.terminal_ops:recipient_policy",
        params={"sender_id": Str(), "recipient_ids": StrArray()},
    ),
    DomainOp(
        name="evaluate_closure_policy",
        func="gobby.worker.closure_ops:evaluate_closure_policy",
        params={"snapshot": JsonObject(), "agent": JsonObject(), "rules": Anything()},
    ),
    DomainOp(
        name="refresh_landed_index",
        func="gobby.worker.landing_index:refresh_landed_index",
        params={"project_id": Str(), "commit": Str(), "paths": StrArray()},
    ),
    DomainOp(
        name="capture_terminal",
        func="gobby.worker.terminal_ops:capture_terminal",
        params={"terminal_id": Str(), "lines": Int()},
    ),
    DomainOp(
        name="write_terminal",
        func="gobby.worker.terminal_ops:write_terminal",
        params={"request": DataclassFields("gobby.terminals.write_coordinator:WriteRequest")},
    ),
)

OPS: Mapping[str, DomainOp] = _build(_REGISTRATIONS)


def resolve(op: DomainOp) -> Callable[..., object]:
    """Return the op's function, importing it on first use and checking its signature."""
    return _resolve_path(op.func, frozenset(op.params))


@functools.cache
def _resolve_path(path: str, declared: frozenset[str]) -> Callable[..., object]:
    module_name, separator, qualname = path.partition(":")
    if not separator or not module_name or not qualname:
        raise OpRegistrationError(f"op path must be 'module:qualname': {path!r}")
    try:
        found: object = importlib.import_module(module_name)
    except Exception as exc:
        # A module that fails on import is a registration fault of any class, not only a
        # missing module. The text names the module and the failure.
        raise OpRegistrationError(f"op module does not import: {module_name}: {exc}") from exc
    for part in qualname.split("."):
        found = getattr(found, part, None)
    if not callable(found):
        raise OpRegistrationError(f"op path does not name a callable: {path!r}")
    _check_signature(path, found, declared)
    return found


def _check_signature(path: str, fn: Callable[..., object], declared: frozenset[str]) -> None:
    try:
        signature = inspect.signature(fn)
    except (TypeError, ValueError) as exc:
        raise OpRegistrationError(f"op has no inspectable signature: {path!r}") from exc
    named: dict[str, inspect.Parameter] = {}
    for parameter in signature.parameters.values():
        if parameter.kind is inspect.Parameter.POSITIONAL_ONLY:
            raise OpRegistrationError(f"op takes a positional-only parameter: {path!r}")
        if parameter.kind in (inspect.Parameter.VAR_POSITIONAL, inspect.Parameter.VAR_KEYWORD):
            continue
        named[parameter.name] = parameter
    unknown = sorted(declared - named.keys())
    if unknown:
        raise OpRegistrationError(f"declared parameters the op does not take: {unknown}")
    missing = sorted(
        name
        for name, parameter in named.items()
        if parameter.default is inspect.Parameter.empty and name not in declared
    )
    if missing:
        raise OpRegistrationError(f"required parameters the op does not declare: {missing}")
