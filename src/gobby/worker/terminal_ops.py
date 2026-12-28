"""Terminal ops a worker serves to the native terminal family.

The native family validates the request, checks machine ownership, answers the client and
publishes terminal events. Every domain module is imported
at call time, so importing this module loads no other gobby module.
"""

from __future__ import annotations

import asyncio
import logging
from typing import TYPE_CHECKING, Any, Literal

if TYPE_CHECKING:
    from gobby.agents.team_communications import RecipientPolicy
    from gobby.mcp_proxy.tools.sessions._terminal_send_keys_gate import (
        ComposerCleared,
        SendKeysRefusal,
    )
    from gobby.storage.terminals import Terminal
    from gobby.terminals.runtime import SnapshotResult, WriteOutcome
    from gobby.terminals.write_coordinator import WriteCoordinator, WriteRequest

logger = logging.getLogger(__name__)


async def terminal_inventory_processes(pids: dict[str, object]) -> dict[str, dict[str, str]]:
    """Resolve foreground commands and shell directories for host-verified process IDs."""
    from gobby.terminals.foreground import foreground_commands, shell_cwds

    verified = {
        terminal_id: pid
        for terminal_id, pid in pids.items()
        if isinstance(pid, int) and not isinstance(pid, bool) and pid > 0
    }
    commands = await asyncio.to_thread(foreground_commands, verified)
    cwds = await asyncio.to_thread(shell_cwds, verified)
    return {
        terminal_id: {
            **({"command": commands[terminal_id]} if terminal_id in commands else {}),
            **({"cwd": cwds[terminal_id]} if terminal_id in cwds else {}),
        }
        for terminal_id in commands.keys() | cwds.keys()
    }


def _runner() -> Any:
    from gobby.worker.gate import current_owner

    return current_owner()


async def workspace_spawns_in_flight(pane_ids: tuple[str, ...]) -> list[str]:
    """Return requested panes held by the runner's workspace manager."""
    manager = _runner().workspace_manager
    return [pane_id for pane_id in pane_ids if manager.is_spawn_in_flight(pane_id)]


async def terminal_spawns_in_doubt(terminal_ids: tuple[str, ...]) -> list[str]:
    """Return requested terminals held by the active in-doubt registry."""
    from gobby.terminals.in_doubt import in_doubt_spawns

    return [terminal_id for terminal_id in terminal_ids if in_doubt_spawns.holds(terminal_id)]


async def send_keys_target_refusal(
    session_id: str,
    terminal_context: dict[str, object] | None,
    clear_held: bool,
    composer_gate: bool,
) -> SendKeysRefusal | ComposerCleared | None:
    """Say why a session's terminal cannot take keys. Only ``None`` admits the write."""
    from gobby.mcp_proxy.tools.sessions import _terminal_send_keys_gate as gate

    runner = _runner()
    return await gate.send_keys_target_refusal(
        session_id,
        runner.terminal_manager,
        runner.terminal_runtime_registry,
        terminal_context=terminal_context,
        clear_held=clear_held,
        composer_gate=composer_gate,
    )


async def recipient_policy(sender_id: str, recipient_ids: tuple[str, ...]) -> RecipientPolicy:
    """Name the recipients whose definitions do not admit the sender."""
    from gobby.agents import team_communications

    return await asyncio.to_thread(
        team_communications.recipient_policy,
        _runner().session_manager.db,
        sender_id,
        recipient_ids,
    )


async def capture_terminal(terminal_id: str, lines: int) -> SnapshotResult | None:
    """Capture a terminal's last lines, or ``None`` when its row is gone."""
    from gobby.hub.remote_runtime import resolve_terminal_runtime

    runner = _runner()
    manager = runner.terminal_manager
    row = await asyncio.to_thread(manager.get, terminal_id)
    if row is None:
        return None
    runtime = resolve_terminal_runtime(runner.terminal_runtime_registry, row, manager.db)
    return await runtime.snapshot(row, lines)


async def write_terminal(request: WriteRequest) -> WriteOutcome | dict[str, str]:
    """Write through the coordinator.

    A raised error reaches Rust as text alone, so the typed refusals are answered as data.
    """
    from gobby.terminals.runtime import TerminalWriteError
    from gobby.terminals.write_coordinator import IdempotencyConflictError

    coordinator: WriteCoordinator | None = _runner().write_coordinator
    if coordinator is None:
        return {
            "code": "terminal_target_unavailable",
            "error": "the terminal write coordinator is unavailable",
        }
    try:
        return await coordinator.write(request)
    except TerminalWriteError as exc:
        return {"code": "terminal_write_failed", "error": str(exc), "stage": exc.stage}
    except IdempotencyConflictError as exc:
        return {"code": exc.code, "error": str(exc)}


async def terminal_focus_changed(
    kind: Literal["refill_pending", "snapshot", "change"],
    epoch: str,
    generation: int,
    sequence: int,
    focused_terminals: tuple[str, ...] | None = None,
    terminal_id: str | None = None,
    focused: bool | None = None,
) -> bool:
    """Apply a Rust focus report received on the authenticated worker channel."""
    from uuid import UUID

    from gobby.runner_init.terminal_wiring import worker_terminal_focus

    focus = worker_terminal_focus()
    if focus is None:
        return False
    if kind == "change":
        if terminal_id is None or focused is None or focused_terminals is not None:
            return False
        try:
            terminal_id = str(UUID(terminal_id))
        except ValueError:
            return False
        return focus.change(epoch, generation, sequence, terminal_id, focused)
    if terminal_id is not None or focused is not None:
        return False
    if kind == "refill_pending":
        return focused_terminals is None and focus.begin_refill(epoch, generation, sequence)
    if focused_terminals is None:
        return False
    try:
        terminals = tuple(str(UUID(item)) for item in focused_terminals)
    except ValueError:
        return False
    return focus.replace(epoch, generation, sequence, terminals)


async def terminal_operator_write(
    terminal_id: str,
    attachment_id: str,
    action_key: str,
    kind: Literal["input", "paste"],
    payload: str,
    terminal: Terminal,
) -> dict[str, str | None]:
    """Dispatch one write already admitted by the native terminal family (D103)."""
    from gobby.terminals.runtime import Delivered, IndeterminateWrite, TerminalWriteError
    from gobby.terminals.write_coordinator import RuntimeUnavailableError, WriteRequest

    if terminal.id != terminal_id:
        return {"outcome": "refused", "reason": "terminal_mismatch"}
    coordinator: WriteCoordinator | None = _runner().write_coordinator
    if coordinator is None:
        return {"outcome": "refused", "reason": "runtime_unavailable"}

    request = WriteRequest(
        terminal_id=terminal_id,
        attachment_id=attachment_id,
        action_key=action_key,
        origin="operator",
        kind=kind,
        payload=payload,
        terminal=terminal,
    )
    async with coordinator.lease_registry.lock(terminal_id):
        # Rust owns attachment admission. The Python write lock and dispatch
        # still order the backend effect and account for human input.
        try:
            result = await coordinator._dispatch(request, terminal)
        except RuntimeUnavailableError:
            return {"outcome": "refused", "reason": "runtime_unavailable"}
        except TerminalWriteError as exc:
            if exc.stage != "partial":
                return {"outcome": "refused", "reason": "held"}
            reason = (
                f"indeterminate_partial_delivered:{exc.delivered_bytes}"
                if exc.delivered_bytes is not None
                else "indeterminate_backend"
            )
            return {"outcome": "indeterminate", "reason": reason}
        except (ConnectionError, OSError):
            return {"outcome": "indeterminate", "reason": "indeterminate_backend"}

        if isinstance(result, Delivered):
            await coordinator._release_quarantine_async(terminal)
            return {"outcome": "delivered", "reason": None}
        if isinstance(result, IndeterminateWrite):
            return {"outcome": "indeterminate", "reason": "indeterminate_backend"}
        return {"outcome": "refused", "reason": "held"}


async def resize_terminal(
    terminal_id: str,
    host_epoch: str | None,
    attempt_generation: int,
    rows: int,
    cols: int,
) -> dict[str, bool | str]:
    """Resize the exact terminal attempt. The native family persists accepted dimensions."""
    from gobby.terminals.host_client import HostCommandError
    from gobby.terminals.operator_lane import run_on_operator_lane
    from gobby.terminals.runtime import UnregisteredBackendError

    runner = _runner()
    manager = runner.terminal_manager
    if manager is None or runner.terminal_runtime_registry is None:
        return {"applied": False, "refusal": "runtime_unavailable"}
    async with manager.settle_lock(terminal_id):
        row = await run_on_operator_lane(manager.get, terminal_id)
        if (
            row is None
            or row.state != "live"
            or row.host_epoch != host_epoch
            or row.attempt_generation != attempt_generation
        ):
            return {"applied": False, "refusal": "stale_terminal"}
        try:
            runtime = runner.terminal_runtime_registry.resolve(row.backend)
            await runtime.resize(row, rows, cols)
        except UnregisteredBackendError:
            return {"applied": False, "refusal": "runtime_unavailable"}
        except HostCommandError as exc:
            return {"applied": False, "refusal": exc.error}
    return {"applied": True}


async def spawn_web_terminal(
    project_id: str,
    rows: int,
    cols: int,
    cwd: Any,
    command: tuple[str, ...],
    terminal_theme: dict[str, object] | None,
) -> dict[str, Any]:
    """Spawn a terminal that belongs to no session."""
    from gobby.terminals.lifetime import NATIVE_FIRST_BACKEND
    from gobby.terminals.web_spawn import spawn_web_terminal as spawn

    runner = _runner()
    try:
        runtime = runner.terminal_runtime_registry.resolve(NATIVE_FIRST_BACKEND)
    except Exception as exc:
        return {
            "success": False,
            "terminal_id": None,
            "error": "runtime_unavailable",
            "error_detail": str(exc) or "terminal runtime unavailable",
        }
    result = await spawn(
        manager=runner.terminal_manager,
        runtime=runtime,
        project_id=project_id,
        session_id=None,
        rows=rows,
        cols=cols,
        cwd=cwd,
        command=list(command),
        terminal_theme=terminal_theme,
    )
    if not result.success:
        logger.warning(
            "terminal spawn failed (backend=%s, terminal=%s): %s",
            runtime.backend,
            result.terminal_id,
            result.error,
        )
    return {
        "success": result.success,
        "terminal_id": result.terminal_id,
        "error": result.error,
        "error_detail": result.error_detail,
    }


async def terminate_terminal(terminal_id: str) -> dict[str, Any]:
    """Kill a terminal. ``error`` is the failure the client is told."""
    from gobby.terminals.termination import kill_terminal

    runner = _runner()
    manager = runner.terminal_manager
    row = await asyncio.to_thread(manager.get, terminal_id)
    if row is None:
        return {"killed": False, "error": None}
    try:
        settled = await kill_terminal(manager, runner.terminal_runtime_registry, row)
    except Exception as exc:
        logger.warning("terminal kill failed for %s", terminal_id, exc_info=True)
        return {"killed": False, "error": str(exc) or type(exc).__name__}
    return {"killed": settled is not None, "error": None}


def release_composer(*, session_id: str, caller_session_id: str | None) -> str | dict[str, str]:
    """Release the target through the current worker's terminal manager."""
    from gobby.terminals import composer_ledger

    try:
        return composer_ledger.release_composer(
            _runner().terminal_manager,
            session_id,
            caller_session_id=caller_session_id,
        )
    except composer_ledger.ComposerReleaseError as exc:
        return {"error_code": exc.code, "error": str(exc)}
