"""Composition root for daemon-owned terminal runtime services."""

from __future__ import annotations

import asyncio
import os
from typing import TYPE_CHECKING, Any

if TYPE_CHECKING:
    from gobby.config.app import DaemonConfig
    from gobby.runner import GobbyRunner
    from gobby.worker.terminal_focus import WorkerTerminalFocus


class _WakeWriteServices:
    manager: Any = None
    coordinator: Any = None
    focus: WorkerTerminalFocus | None = None


_WAKE_WRITE_SERVICES = _WakeWriteServices()


def wake_write_services() -> tuple[Any, Any]:
    if _WAKE_WRITE_SERVICES.manager is None or _WAKE_WRITE_SERVICES.coordinator is None:
        raise RuntimeError("wake write services are not bound")
    return _WAKE_WRITE_SERVICES.manager, _WAKE_WRITE_SERVICES.coordinator


def worker_terminal_focus() -> WorkerTerminalFocus | None:
    return _WAKE_WRITE_SERVICES.focus


def bind_wake_write_services(manager: Any, coordinator: Any) -> None:
    """Bind composition-root write services for daemon wake delivery."""
    _WAKE_WRITE_SERVICES.manager = manager
    _WAKE_WRITE_SERVICES.coordinator = coordinator
    _WAKE_WRITE_SERVICES.focus = None


def init_terminal_wiring(runner: GobbyRunner, config: DaemonConfig) -> None:
    """Build each runner-owned terminal service exactly once."""
    from gobby.config.terminal_host import TerminalHostConfig
    from gobby.runner_backend import require_latched_terminal_route
    from gobby.storage.agents import LocalAgentRunManager
    from gobby.storage.terminals import TerminalManager
    from gobby.storage.workspaces import WorkspaceManager
    from gobby.terminals import TerminalRuntimeRegistry, host_launchd
    from gobby.terminals.composer_ledger import (
        bind_composer_ledger,
        composer_ledger_path,
        load_ledger,
    )
    from gobby.terminals.composer_lock import bind_composer_coordinator
    from gobby.terminals.host_manager import TerminalHostManager
    from gobby.terminals.leases import TerminalLeaseRegistry
    from gobby.terminals.native_runtime import HostManagerControl, NativeTerminalRuntime
    from gobby.terminals.services import TerminalServices
    from gobby.terminals.sync_bridge import TerminalEffectBridge
    from gobby.terminals.write_coordinator import WriteCoordinator
    from gobby.utils.machine_id import require_machine_id
    from gobby.worker.terminal_focus import NATIVE_FOCUS_BINDING_ENV, WorkerTerminalFocus

    native_focus_binding = os.environ.pop(NATIVE_FOCUS_BINDING_ENV, None)
    runner.terminal_manager = TerminalManager(runner.database)
    runner.terminal_config = config.terminals
    host_config = getattr(config, "terminal_host", None) or TerminalHostConfig()
    runner.terminal_host_config = host_config
    runner.workspace_manager = WorkspaceManager(runner.database)
    bootstrap = getattr(runner, "bootstrap_config", None)
    if bootstrap is not None:
        require_latched_terminal_route(bootstrap)
    if (
        bootstrap is not None
        and bootstrap.front_door.enabled
        and bootstrap.front_door.routes.get("terminal_ws") == "native"
    ):
        # gdaemon owns Native control, leases and writes, so Python starts no host supervisor.
        runner.terminal_host_manager = None
        runner.lease_registry = None
        runner.frame_client = None
        runner.write_coordinator = None
        runner.terminal_effect_bridge = None
        runner.terminal_services = None
        runner.terminal_runtime_registry = TerminalRuntimeRegistry()
        bind_wake_write_services(None, None)
        bind_composer_coordinator(None)
        runner.wake_dispatcher.set_terminal_manager(runner.terminal_manager)
        runner.wake_dispatcher.set_terminal_runtime_registry(runner.terminal_runtime_registry)
        if runner.agent_runner is not None:
            runner.agent_runner.terminal_manager = runner.terminal_manager
            runner.agent_runner.terminal_runtime_registry = runner.terminal_runtime_registry
            runner.agent_runner.terminal_config = runner.terminal_config
            runner.agent_runner.write_coordinator = None
            runner.agent_runner.terminal_services = None
        return

    runner.lease_registry = TerminalLeaseRegistry()
    runner.terminal_manager.clear_orphaned_attachment_writes(
        require_machine_id(), runner.lease_registry.daemon_epoch
    )
    runner.terminal_host_manager = TerminalHostManager(
        config=host_config,
        terminal_config=config.terminals,
        terminal_manager=runner.terminal_manager,
        run_manager=LocalAgentRunManager(runner.database),
        attach_history_lines=config.terminals.attach_history_lines,
        launchctl_runner=host_launchd.runner_for(host_config),
    )
    # One composer ledger: host input, daemon writes, and spawns all feed it.
    ledger_file = composer_ledger_path()
    composer_ledger = load_ledger(ledger_file)
    composer_ledger.submit_wait = lambda: (
        runner.config_runtime.capture().snapshot.active.hooks.composer_submit_wait_seconds
    )
    runner.terminal_host_manager.composer_ledger = composer_ledger
    bind_composer_ledger(composer_ledger)

    terminal_runtime_registry = TerminalRuntimeRegistry()
    native_runtime = NativeTerminalRuntime(
        HostManagerControl(runner.terminal_host_manager),
        terminal_manager=runner.terminal_manager,
        spawn_in_doubt_seconds=config.terminals.spawn_in_doubt_seconds,
        composer_ledger=composer_ledger,
        composer_ledger_file=ledger_file,
    )
    terminal_runtime_registry.register(native_runtime)

    runner.frame_client = getattr(runner.terminal_host_manager, "_frame_client", None)
    runner.terminal_runtime_registry = terminal_runtime_registry
    runner.write_coordinator = WriteCoordinator(
        runner.terminal_manager,
        terminal_runtime_registry,
        lease_registry=runner.lease_registry,
        composer_ledger=composer_ledger,
    )
    bind_wake_write_services(runner.terminal_manager, runner.write_coordinator)
    bind_composer_coordinator(runner.write_coordinator)
    runner.wake_dispatcher.set_terminal_manager(runner.terminal_manager)
    runner.wake_dispatcher.set_terminal_runtime_registry(runner.terminal_runtime_registry)
    if native_focus_binding is None:
        runner.wake_dispatcher.set_lease_registry(runner.lease_registry)
        runner.lease_registry.set_focus_observer(runner.wake_dispatcher.release_focus_hold)
    else:
        epoch, _, generation = native_focus_binding.partition(":")
        if (
            not epoch
            or not generation.isascii()
            or not generation.isdecimal()
            or len(generation) > 20
        ):
            raise RuntimeError("invalid native viewer focus binding")
        focus = WorkerTerminalFocus(
            epoch,
            int(generation),
            runner.lease_registry.focus_held,
            runner.wake_dispatcher.release_focus_hold,
        )
        _WAKE_WRITE_SERVICES.focus = focus
        runner.wake_dispatcher.set_lease_registry(focus)
        runner.lease_registry.set_focus_observer(focus.local_focus_lost)
    runner.terminal_services = TerminalServices(
        manager=runner.terminal_manager,
        registry=runner.terminal_runtime_registry,
        coordinator=runner.write_coordinator,
    )

    try:
        loop = asyncio.get_running_loop()
    except RuntimeError:
        loop = None
    runner.terminal_effect_bridge = (
        None
        if loop is None
        else TerminalEffectBridge(
            loop,
            runner.write_coordinator,
            timeout_seconds=config.terminals.hook_write_timeout_seconds,
            shutdown_timeout_seconds=config.terminals.hook_write_shutdown_timeout_seconds,
        )
    )
    if runner.agent_runner is not None:
        runner.agent_runner.terminal_manager = runner.terminal_manager
        runner.agent_runner.terminal_runtime_registry = runner.terminal_runtime_registry
        runner.agent_runner.terminal_config = runner.terminal_config
        runner.agent_runner.write_coordinator = runner.write_coordinator
        runner.agent_runner.terminal_services = runner.terminal_services
