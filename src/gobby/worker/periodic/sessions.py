"""Periodic groups of the session lifecycle loops: the expiry pass, transcript processing and
the knowledge graph queue.

Each group runs one iteration of its ``SessionLifecycleManager`` loop on the owner's
long-lived manager, calling that loop's callees in the loop's order. The config is captured
once per attempt, as the loop captures it once per iteration, and the next delay is read
from that capture. Blocking storage callees run in a thread, so the worker keeps answering
polls while a pass runs.

A step's error scope is the ``try`` block that encloses it in the loop. An exception that
reaches that block skips the scope's later steps while the steps of other scopes still run,
and the attempt finishes not ok with the message. A callee the loop guards with its own
``try`` swallows what that ``try`` catches and logs it as the loop does.

A node starts the manager machine-local only, so there every shared-row step does nothing
and the knowledge graph queue is not built. On a hub the queue is built only when the
memory manager has a graph service as the groups are built, and each pass checks the
service again, as the loop does.
"""

from __future__ import annotations

import asyncio
import inspect
import logging
from collections.abc import Awaitable, Callable
from dataclasses import dataclass
from typing import Protocol, cast

import psycopg

from gobby.config.app import DaemonConfig
from gobby.config.bootstrap import BootstrapConfig
from gobby.config.persistence import MemoryDreamConfig
from gobby.sessions.handoff_shutdown import HANDOFF_IN_FLIGHT_MINUTES
from gobby.sessions.lifecycle import SessionLifecycleManager
from gobby.storage.codex_thread_hosts import prune_thread_hosts
from gobby.storage.hook_receipts import retire_expired_session_hook_effects
from gobby.storage.session_startup_marks import prune_startup_marks
from gobby.storage.sessions._constants import SESSION_REVIVAL_HORIZON_HOURS
from gobby.worker.periodic.runtime import GroupDef, StepBody, StepContext, StepDef
from gobby.worker.periodic.schedule import Immediate

logger = logging.getLogger(__name__)

MINUTE_MS = 60_000

# The loop's empty-session windows, which it passes as literals.
EMPTY_SESSION_EXPIRY_HOURS = 2
EMPTY_SESSION_PRUNE_AGE_HOURS = 1


class _Owner(Protocol):
    """The owner's long-lived instances the session groups bind to."""

    @property
    def lifecycle_manager(self) -> SessionLifecycleManager: ...

    @property
    def bootstrap_config(self) -> BootstrapConfig: ...


@dataclass(frozen=True, slots=True)
class _Pass:
    """One attempt's config capture."""

    active: DaemonConfig


Callee = Callable[[SessionLifecycleManager, DaemonConfig], Awaitable[None]]


@dataclass(frozen=True, slots=True)
class _Step:
    """One loop step: its callee, its error scope, whether its failure skips the scope's
    later steps, and whether a node skips it."""

    name: str
    callee: Callee
    scope: str
    skip_rest_on_error: bool = True
    hub_only: bool = True


# What the loop logs when an exception reaches each group's scope ``try``. The prompt-file
# cleanup has no ``try`` in the loop, so its exception ended the loop's task there.
_SCOPE_MESSAGES = {
    ("session-expire", "expire-pass"): "Error in expire loop",
    ("session-expire", "definition-purge"): "Error purging soft-deleted definitions",
    ("session-expire", "dream-purge"): "Error purging dream-hidden memories",
    ("session-expire", "prompt-files"): "Error cleaning up prompt files",
    ("session-process", "pass"): "Error in process loop",
    ("session-kg", "pass"): "Error in KG queue loop",
}


async def _idle_inactive_sessions(manager: SessionLifecycleManager, active: DaemonConfig) -> None:
    await asyncio.to_thread(
        manager.session_manager.idle_inactive_active_sessions,
        timeout_minutes=active.session_lifecycle.active_session_pause_minutes,
    )


async def _expire_orphaned_handoffs(manager: SessionLifecycleManager, active: DaemonConfig) -> None:
    await asyncio.to_thread(
        manager.session_manager.expire_orphaned_handoff_sessions,
        timeout_minutes=HANDOFF_IN_FLIGHT_MINUTES,
    )


async def _compact_workflow_prune(manager: SessionLifecycleManager, active: DaemonConfig) -> None:
    pruned = await asyncio.to_thread(
        manager.session_manager.prune_stale_compact_workflow_instances,
        retention_hours=SESSION_REVIVAL_HORIZON_HOURS,
    )
    if pruned:
        logger.info("Pruned %s stale compact workflow instances", pruned)


async def _expired_session_state(manager: SessionLifecycleManager, active: DaemonConfig) -> None:
    await asyncio.to_thread(manager.session_manager.cleanup_expired_session_state)


async def _expire_stale_sessions(manager: SessionLifecycleManager, active: DaemonConfig) -> None:
    await asyncio.to_thread(
        manager.session_manager.expire_stale_sessions,
        timeout_hours=active.session_lifecycle.stale_session_timeout_hours,
    )


async def _retire_hook_effects(manager: SessionLifecycleManager, active: DaemonConfig) -> None:
    try:
        await asyncio.to_thread(retire_expired_session_hook_effects, manager.session_manager.db)
    except Exception:
        logger.warning("Failed to retire hook effects for expired sessions", exc_info=True)


async def _prune_startup_marks(manager: SessionLifecycleManager, active: DaemonConfig) -> None:
    try:
        await asyncio.to_thread(prune_startup_marks, manager.session_manager.db)
    except psycopg.Error:
        logger.warning("Failed to prune unconsumed session startup marks", exc_info=True)


async def _prune_thread_hosts(manager: SessionLifecycleManager, active: DaemonConfig) -> None:
    try:
        await asyncio.to_thread(prune_thread_hosts, manager.session_manager.db)
    except psycopg.Error:
        logger.warning("Failed to prune stale Codex thread registrations", exc_info=True)


async def _expire_empty_sessions(manager: SessionLifecycleManager, active: DaemonConfig) -> None:
    await asyncio.to_thread(
        manager.session_manager.expire_empty_sessions, timeout_hours=EMPTY_SESSION_EXPIRY_HOURS
    )


async def _prune_empty_sessions(manager: SessionLifecycleManager, active: DaemonConfig) -> None:
    await asyncio.to_thread(
        manager.session_manager.prune_empty_sessions, min_age_hours=EMPTY_SESSION_PRUNE_AGE_HOURS
    )


async def _purge_soft_deleted_definitions(
    manager: SessionLifecycleManager, active: DaemonConfig
) -> None:
    await manager._purge_soft_deleted_definitions()


def _dream_purge_windows(config: MemoryDreamConfig) -> list[tuple[str, int]]:
    """Each dream-hidden action with its grace days, in the loop's order.

    The action is the name between ``purge_`` and ``_after_days`` of its config window.
    """
    windows = ("purge_delete_after_days", "purge_review_after_days")
    return [
        (window.removeprefix("purge_").removesuffix("_after_days"), getattr(config, window))
        for window in windows
    ]


async def _purge_dream_hidden(manager: SessionLifecycleManager, active: DaemonConfig) -> None:
    """Purge aged dream-hidden memories once per action, each action under its own ``try``."""
    purge_hidden = getattr(manager.memory_manager, "purge_dream_hidden", None)
    if not callable(purge_hidden):
        return
    for action, grace_days in _dream_purge_windows(active.memory.dream):
        try:
            result = purge_hidden(action, grace_days)
            if inspect.isawaitable(result):
                await result
        except Exception as e:
            logger.error("Failed to purge dream-hidden %s memories: %s", action, e)


async def _prune_dream_run_history(manager: SessionLifecycleManager, active: DaemonConfig) -> None:
    try:
        # Imported here, as the loop's callee imports it.
        from gobby.memory.dream.storage import MemoryDreamStore

        store = MemoryDreamStore(manager.db)
        await manager._run_memory_db(store.prune_runs, active.memory.dream.run_retention_days)
    except Exception as e:
        logger.error("Failed to prune dream run history: %s", e)


async def _cleanup_prompt_files(manager: SessionLifecycleManager, active: DaemonConfig) -> None:
    await asyncio.to_thread(manager._cleanup_prompt_files)


async def _process_transcripts(manager: SessionLifecycleManager, active: DaemonConfig) -> None:
    await manager._process_pending_transcripts(active)


async def _process_graph_queue(manager: SessionLifecycleManager, active: DaemonConfig) -> None:
    await manager._process_pending_graph_memories(active.knowledge_graph_queue)


EXPIRE_STEPS = (
    _Step("idle-inactive-sessions", _idle_inactive_sessions, "expire-pass"),
    _Step("expire-orphaned-handoffs", _expire_orphaned_handoffs, "expire-pass"),
    _Step("compact-workflow-prune", _compact_workflow_prune, "expire-pass"),
    _Step("expired-session-state", _expired_session_state, "expire-pass"),
    _Step("expire-stale-sessions", _expire_stale_sessions, "expire-pass"),
    _Step("retire-hook-effects", _retire_hook_effects, "expire-pass", skip_rest_on_error=False),
    _Step("prune-startup-marks", _prune_startup_marks, "expire-pass"),
    _Step("prune-thread-hosts", _prune_thread_hosts, "expire-pass"),
    _Step("expire-empty-sessions", _expire_empty_sessions, "expire-pass"),
    _Step("prune-empty-sessions", _prune_empty_sessions, "expire-pass"),
    _Step(
        "soft-deleted-definition-purge",
        _purge_soft_deleted_definitions,
        "definition-purge",
        skip_rest_on_error=False,
    ),
    _Step("dream-hidden-purge", _purge_dream_hidden, "dream-purge", skip_rest_on_error=False),
    _Step(
        "dream-run-history-prune", _prune_dream_run_history, "dream-purge", skip_rest_on_error=False
    ),
    _Step(
        "prompt-file-cleanup",
        _cleanup_prompt_files,
        "prompt-files",
        skip_rest_on_error=False,
        hub_only=False,
    ),
)
PROCESS_STEPS = (
    _Step(
        "transcript-processing",
        _process_transcripts,
        "pass",
        skip_rest_on_error=False,
        hub_only=False,
    ),
)
GRAPH_QUEUE_STEPS = (_Step("graph-queue", _process_graph_queue, "pass", skip_rest_on_error=False),)


def _attempt_pass(context: StepContext) -> _Pass:
    if not isinstance(context.capture, _Pass):
        raise TypeError(f"{context.group} has no session config capture: {context.capture!r}")
    return context.capture


def _body(step: _Step, manager: SessionLifecycleManager, *, node: bool) -> StepBody:
    """``step`` on ``manager``: nothing on a node when hub-only. The runtime skips the step
    once its scope has failed."""

    async def run(context: StepContext) -> None:
        attempt = _attempt_pass(context)
        if node and step.hub_only:
            return
        try:
            await step.callee(manager, attempt.active)
        except Exception as e:
            logger.error("%s: %s", _SCOPE_MESSAGES[(context.group, step.scope)], e)
            raise

    return run


def _group(
    name: str,
    steps: tuple[_Step, ...],
    manager: SessionLifecycleManager,
    interval_minutes: Callable[[DaemonConfig], float],
    *,
    node: bool,
) -> GroupDef:
    async def capture() -> object:
        return _Pass(active=manager._capture_active())

    def next_delay_ms(captured: object) -> int:
        return round(interval_minutes(cast(_Pass, captured).active) * MINUTE_MS)

    return GroupDef(
        name=name,
        steps=tuple(
            StepDef(
                name=step.name,
                body=_body(step, manager, node=node),
                skip_rest_on_error=step.skip_rest_on_error,
                error_scope=step.scope,
            )
            for step in steps
        ),
        first_run=Immediate(),
        capture=capture,
        next_delay_ms=next_delay_ms,
    )


def groups(owner: object) -> tuple[GroupDef, ...]:
    """This module's groups, bound to ``owner``'s long-lived instances."""
    bound = cast(_Owner, owner)
    manager = bound.lifecycle_manager
    node = bound.bootstrap_config.run_mode() == "node"
    built = [
        _group(
            "session-expire",
            EXPIRE_STEPS,
            manager,
            lambda active: active.session_lifecycle.expire_check_interval_minutes,
            node=node,
        ),
        _group(
            "session-process",
            PROCESS_STEPS,
            manager,
            lambda active: active.session_lifecycle.transcript_processing_interval_minutes,
            node=node,
        ),
    ]
    memory_manager = manager.memory_manager
    if not node and memory_manager and getattr(memory_manager, "kg_service", None):
        built.append(
            _group(
                "session-kg",
                GRAPH_QUEUE_STEPS,
                manager,
                lambda active: active.knowledge_graph_queue.interval_minutes,
                node=node,
            )
        )
    return tuple(built)
