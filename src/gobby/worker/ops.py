"""Allow-listed domain-invocation op table.

Each served op has one ``DomainOp(...)`` entry in ``_REGISTRATIONS``, among them the
recovery ops of ``gobby.worker.recovery`` and the periodic ops.

Caller ownership. A worker op binds no caller and no daemon-owned
execution. ``require_machine_owned`` returns at once because no caller scope is bound
(``gobby.hub.caller_scope``), and ``is_daemon_execution`` reads False
(``gobby.utils.session_context``). A native route that exposes a worker op checks machine
ownership itself before it calls the op. The ``daemon_execution`` recipient exemption
cannot fire from a worker op.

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

from gobby.worker.decode import Bool, Int, Optional, Spec, Str, StrArray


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


_REGISTRATIONS: tuple[DomainOp, ...] = (
    # One DomainOp(name=..., func="module:qualname", params={...}) line per op.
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
        name="periodic.schedule",
        func="gobby.worker.periodic.runtime:periodic_schedule",
        params={"generation": Int(), "bound_natives": StrArray()},
    ),
    DomainOp(
        name="periodic.start",
        func="gobby.worker.periodic.runtime:periodic_start",
        params={"group": Str(), "attempt": Str(), "segment": Int(), "deadline_ms": Optional(Int())},
    ),
    DomainOp(
        name="periodic.poll",
        func="gobby.worker.periodic.runtime:periodic_poll",
        params={"group": Str(), "attempt": Str(), "segment": Int()},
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
