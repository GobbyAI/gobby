"""Supervise the gterm host process: adopt, spawn, health, and crash."""

from __future__ import annotations

import asyncio
import logging
import os
import secrets
import sys
import time
from collections.abc import Awaitable, Callable
from enum import Enum
from pathlib import Path
from typing import Any

from gobby.config.terminal_host import TerminalHostConfig
from gobby.config.terminals import ATTACH_HISTORY_LINES, TerminalConfig
from gobby.storage.terminals import TerminalManager
from gobby.terminals.composer_ledger import ComposerLedger
from gobby.terminals.host_client import (
    FAIL_CLOSED_HOST_REASONS,
    HelloResult,
    HostClient,
    HostCommandError,
    HostManagerStopped,
    HostUnavailableError,
    HostUnavailableReason,
    PingResult,
)
from gobby.terminals.host_control import HostControlError
from gobby.terminals.host_event_reader import InputActivitySink, arm_events
from gobby.terminals.host_events import HostEventStream
from gobby.terminals.host_identity import PidIdentity, is_live_gterm, pid_matches_ping
from gobby.terminals.host_launchd import Runner as LaunchctlRunner
from gobby.terminals.host_launchd import (
    bootout_exited_job,
    host_job_running,
    job_label,
    launch_or_none,
)
from gobby.terminals.host_protocol import (
    CONTROL_PROTOCOL_VERSION,
    CONTROL_TOKEN_FILE_NAME,
    HOST_LOG_NAME,
    control_socket_path,
    control_token_path,
    expand_socket_dir,
    frames_socket_path,
    read_pidfile,
    write_pidfile,
)
from gobby.terminals.host_reap import reap_recorded_process
from gobby.terminals.host_reconcile import ReconcileError, reconcile_host_inventory
from gobby.terminals.host_shutdown import HostShutdown
from gobby.terminals.host_upgrade import HostUpgradeCoordinator
from gobby.utils.machine_id import require_machine_id
from gobby.utils.native_bin import resolve_native_bin

logger = logging.getLogger(__name__)

Connector = Callable[[], Awaitable[Any]]
EventConnector = Callable[[int | None], Awaitable[HostEventStream]]
Spawner = Callable[[], Any]

# How long a spawned host has to answer its control socket, and how long a spawn
# waits on an undecided start, before either counts as host_start_timeout.
HOST_READY_DEADLINE_SECONDS = 2.5


class HostStartTimeoutError(ConnectionError):
    """A spawned host never answered its control socket within the ready deadline."""


class HostEpochRefusedError(HostControlError):
    """A verified live host whose epoch native rows on another machine already bind."""


def _start_failure_reason(exc: BaseException) -> HostUnavailableReason:
    if isinstance(exc, FileNotFoundError):
        return "gterm_missing"
    if isinstance(exc, HostStartTimeoutError):
        return "host_start_timeout"
    return "other"


class _Adopt(Enum):
    """Outcome of probing the control socket for a surviving host."""

    ADOPTED = "adopted"
    ABSENT = "absent"
    MISMATCH = "mismatch"


class TerminalHostManager(HostShutdown):
    """Owns gterm lifecycle for one daemon composition root."""

    def __init__(
        self,
        *,
        config: TerminalHostConfig,
        terminal_config: TerminalConfig,
        terminal_manager: TerminalManager | None = None,
        run_manager: Any | None = None,
        connector: Connector | None = None,
        event_connector: EventConnector | None = None,
        spawner: Spawner | None = None,
        pid_identity: PidIdentity | None = None,
        attach_history_lines: int = ATTACH_HISTORY_LINES,
        launchctl_runner: LaunchctlRunner | None = None,
    ) -> None:
        self.config = config
        self.terminal_config = terminal_config
        # Scrollback depth restored when a viewer attaches.
        self.attach_history_lines = attach_history_lines
        self.terminal_manager = terminal_manager
        self.run_manager = run_manager
        self._connector = connector
        self._event_connector = event_connector
        self._spawner = spawner
        # None keeps the plain spawn; the daemon passes the launchd runner on macOS.
        self._launchctl_runner = launchctl_runner
        self._pid_identity = pid_identity or is_live_gterm
        self._client: Any | None = None
        self._frame_client: Any | None = None
        self._reconnect_task: asyncio.Task[None] | None = None
        self._process: Any | None = None
        self._health_task: asyncio.Task[None] | None = None
        self._event_task: asyncio.Task[None] | None = None
        self._event_stream: HostEventStream | None = None
        self._restart_task: asyncio.Task[str] | None = None
        self._restart_lock = asyncio.Lock()
        self._restart_generation = 0
        self._restart_failures = 0
        self._healthy_since: float | None = None
        self._sleep: Callable[[float], Awaitable[None]] = asyncio.sleep
        self._monotonic: Callable[[], float] = time.monotonic
        self.upgrade = HostUpgradeCoordinator(
            installed=self._installed_binary,
            health_interval=config.health_interval_seconds,
            monotonic=lambda: self._monotonic(),
        )
        self.enabled = config.enabled
        self.running = False
        self.adopted = False
        self.spawned_this_construction = False
        self.native_available = False
        self.host_epoch: str | None = None
        # The host's in-place upgrade generation from its latest ping; the web
        # relay reconnects only to a later one (None from hosts predating it).
        self.host_generation: int | None = None
        self.protocol_version: int | None = CONTROL_PROTOCOL_VERSION
        self.frame_protocol_version: int | None = None
        self.capabilities: tuple[str, ...] = ()
        self.host_pid: int | None = None
        self.restart_count = 0
        self.backoff_seconds = 0.0
        self.last_error: str | None = None
        # A surviving host we could reach but not adopt (protocol, token, or
        # pid identity disagreed). It stays alive and untouched; native launches
        # degrade until a health tick adopts it (#22002, #22337).
        self.host_mismatch: str | None = None
        # Typed cause of the latest failed start or adoption; the spawn path
        # reads this, never last_error. Cleared whenever a client is published.
        self.failure_reason: HostUnavailableReason | None = None
        # Set once `stop(drain_host=True)` took the host down, so the child
        # reaper no longer holds its pid back.
        self.host_drained = False
        self._stop_requested = False
        # Set once `start()` has finished, adopted, spawned, or degraded, so
        # attach paths that race daemon startup wait for a decided host
        # instead of handshaking against an unset epoch (#22002).
        self._startup_settled = asyncio.Event()
        self.observation_health: dict[str, dict[str, Any]] = {}
        self.last_event_epoch: str | None = None
        self.last_event_seq = 0
        self.input_activity_sink: InputActivitySink | None = None
        self.composer_ledger = ComposerLedger()

    @property
    def socket_dir(self) -> Path:
        return expand_socket_dir(self.config.socket_dir)

    def health_state(self) -> dict[str, Any]:
        live = 0
        orphaned = 0
        manager = self.terminal_manager
        epoch = self.host_epoch
        pid = self.host_pid
        running = self.running and isinstance(pid, int) and pid > 0 and self._pid_identity(pid)
        if manager is not None and epoch is not None:
            live = len(manager.list_live_by_epoch(epoch))
            orphaned = len(manager.list_orphaned_by_epoch(epoch))
        return {
            "enabled": self.enabled,
            "running": running,
            "adopted": self.adopted,
            "host_epoch": self.host_epoch,
            "protocol_version": self.protocol_version,
            "frame_protocol_version": self.frame_protocol_version,
            "capabilities": list(self.capabilities),
            "restart_count": self.restart_count,
            "backoff_seconds": self.backoff_seconds,
            "live_terminals": live,
            "orphaned_terminals": orphaned,
            "last_error": self.last_error,
            "host_mismatch": self.host_mismatch,
            "failure_reason": self.failure_reason,
        }

    def ensure_control_token(self) -> str:
        path = control_token_path(self.socket_dir)
        if path.is_file():
            return path.read_text(encoding="utf-8").strip()
        token = secrets.token_urlsafe(32)
        self._write_token(token)
        return token

    def rotate_control_token(self) -> str:
        token = secrets.token_urlsafe(32)
        self._write_token(token)
        return token

    def _write_token(self, token: str) -> None:
        from gobby.terminals.host_protocol import atomic_replace_text

        atomic_replace_text(control_token_path(self.socket_dir), token, 0o600)

    async def start(self) -> None:
        async with self._restart_lock:
            self._stop_requested = False
            self.host_drained = False
        try:
            await self._start_host()
        finally:
            self._startup_settled.set()

    async def wait_startup_settled(self, timeout: float) -> bool:
        """True once ``start()`` has decided the host; False if that takes longer."""
        try:
            await asyncio.wait_for(self._startup_settled.wait(), timeout)
        except TimeoutError:
            return False
        # An in-place upgrade holds attaches the way a start does.
        return not self.upgrade.is_open

    async def spawn_refusal(self) -> HostUnavailableReason | None:
        """The fail-closed reason a spawn must refuse with now, or None to proceed."""
        self._check_socket_paths()
        # A published client is a usable host even while the first start's
        # reconcile is still running; only an undecided start waits.
        if self._client is None:
            try:
                await asyncio.wait_for(self._startup_settled.wait(), HOST_READY_DEADLINE_SECONDS)
            except TimeoutError:
                if self._client is None:
                    return "host_start_timeout"
        if self._client is not None:
            return None
        reason = self.failure_reason
        return reason if reason in FAIL_CLOSED_HOST_REASONS else None

    async def _start_host(self) -> None:
        if not self.enabled:
            self.native_available = False
            return
        try:
            outcome = await self._try_adopt()
            if outcome is _Adopt.ADOPTED:
                await self._activate_adopted()
                return
            if outcome is _Adopt.MISMATCH:
                # Never race a live host: no second spawn, no token rotation.
                # The health loop re-probes it on its interval and adopts once
                # pidfile, ping, and live identity agree again (#22337).
                # _try_adopt recorded the typed reason for the refusal.
                self.running = False
                self.native_available = False
                self._arm_health()
                return
            await self._spawn_and_connect()
            self.native_available = True
            self.running = True
            self.last_error = None
            await self.reconcile()
            arm_events(self)
            self._arm_health()
        except Exception as exc:
            self.running = False
            self.native_available = False
            self.last_error = (
                exc.detail or str(exc) if isinstance(exc, HostUnavailableError) else str(exc)
            )
            self.failure_reason = _start_failure_reason(exc)
            logger.warning("gterm host unavailable; native launches degraded: %s", self.last_error)
            # A failed start is retried on the health interval instead of
            # staying degraded until the next daemon restart (#22425).
            self._arm_health()

    async def _activate_adopted(self) -> None:
        """Bring an adopted host into service; shared by start and retry."""
        self.native_available = True
        self.running = True
        self.last_error = None
        self.failure_reason = None
        await self.reconcile()
        self._healthy_since = self._monotonic()
        arm_events(self)
        self._arm_health()

    async def _retry_adoption(self) -> None:
        """Re-probe a host that was alive but unadoptable at start (#22337).

        Runs on the health interval with no client held. Adopts the host in
        place once it matches; never spawns and never rotates the token.
        """
        try:
            if await self._try_adopt() is _Adopt.ADOPTED:
                logger.info("adopted gterm host pid %s after earlier mismatch", self.host_pid)
                await self._activate_adopted()
        except Exception as exc:
            self.last_error = str(exc)
            self.failure_reason = "other"

    def begin_shutdown(self) -> None:
        """Fence new hosts immediately, keeping existing connections until stop()."""
        self._stop_requested = True

    async def stop(self, *, drain_host: bool = False) -> None:
        """Detach from the host; drain it only on explicit opt-in.

        The default leaves the gterm host and every terminal it owns running so
        the next daemon adopts them. Only explicit ``drain_host`` takes the
        host down too.
        """
        self.begin_shutdown()
        async with self._restart_lock:
            self._restart_generation += 1
            restart_task = self._restart_task
            self._restart_task = None
            if restart_task is not None:
                restart_task.cancel()
        if restart_task is not None:
            try:
                await restart_task
            except (asyncio.CancelledError, HostManagerStopped):
                pass
        await self.stop_producers()
        if not drain_host:
            await self.close_clients()
            return
        self.host_drained = True
        await self._drain_host()
        if self._launchctl_runner is not None:
            # launchd keeps a finished job's record; a running one is never touched.
            await asyncio.to_thread(
                bootout_exited_job,
                job_label(self.socket_dir),
                runner=self._launchctl_runner,
                uid=os.getuid(),
            )
        await self.close_clients()
        self.running = False
        self.host_pid = None

    async def ensure_restart(self) -> str:
        """Return one shared restart epoch, fenced against teardown and drain."""
        # Never restart over a host that is exec'ing itself in place.
        await self.upgrade.wait_closed()
        async with self._restart_lock:
            if self._stop_requested or self.host_drained or not self.enabled:
                raise HostManagerStopped("gterm host manager stopped")
            task = self._restart_task
            if task is None or task.done():
                self._restart_generation += 1
                generation = self._restart_generation
                task = asyncio.create_task(
                    self._restart_host(generation),
                    name="gterm-host-restart",
                )
                self._restart_task = task
        return await asyncio.shield(task)

    async def _restart_host(self, generation: int) -> str:
        current = asyncio.current_task()
        try:
            while self._restart_failures < self.config.restart_max_attempts:
                delay = self.backoff_seconds or 1.0
                await self._sleep(delay)
                async with self._restart_lock:
                    if (
                        self._stop_requested
                        or self.host_drained
                        or self._restart_task is not current
                        or self._restart_generation != generation
                    ):
                        raise HostManagerStopped("gterm host manager stopped")
                try:
                    candidate = await self._spawn_candidate()
                except asyncio.CancelledError:
                    raise
                except Exception as exc:
                    self._restart_failures += 1
                    self.backoff_seconds = min(
                        delay * 2,
                        self.config.restart_backoff_ceiling_seconds,
                    )
                    self.last_error = str(exc)
                    self.failure_reason = _start_failure_reason(exc)
                    continue

                client, hello, ping = candidate
                async with self._restart_lock:
                    publish = (
                        not self._stop_requested
                        and not self.host_drained
                        and self._restart_task is current
                        and self._restart_generation == generation
                    )
                    if publish:
                        self._publish_spawned_client(client, hello, ping)
                        self.backoff_seconds = delay
                        self._healthy_since = self._monotonic()
                if not publish:
                    await self._close_client(client)
                    raise HostManagerStopped("gterm host manager stopped")
                self.native_available = True
                self.running = True
                self.last_error = None
                await self.reconcile()
                return str(self.host_epoch or "")

            self.running = False
            self.native_available = False
            raise HostManagerStopped("gterm host restart attempts exhausted")
        except asyncio.CancelledError as exc:
            if self._stop_requested or self.host_drained:
                raise HostManagerStopped("gterm host manager stopped") from exc
            raise
        finally:
            async with self._restart_lock:
                if self._restart_task is current and self._restart_generation == generation:
                    self._restart_task = None

    def preserved_host_pid(self) -> int | None:
        """Identity-checked host pid the shutdown reaper must leave alone."""
        if self.host_drained:
            return None
        pid = self.host_pid or read_pidfile(self.socket_dir)
        if pid and self._pid_identity(pid):
            return pid
        return None

    async def stop_producers(self) -> None:
        tasks = [self._health_task, self._event_task, self._reconnect_task]
        self._health_task = None
        self._event_task = None
        self._reconnect_task = None
        for task in tasks:
            if task is None:
                continue
            task.cancel()
            try:
                await task
            except (asyncio.CancelledError, Exception):
                pass

    async def rollback_host(self) -> None:
        if self.spawned_this_construction and not self.adopted:
            await self._host_shutdown()
            self._reap_process()
        # Adopted hosts stay up.

    async def close_clients(self) -> None:
        client = self._client
        frame = self._frame_client
        event_stream = self._event_stream
        self._client = None
        self._frame_client = None
        self._event_stream = None
        self._reconnect_task = None
        for item in (client, frame):
            if item is None:
                continue
            close = getattr(item, "close", None)
            if callable(close):
                result = close()
                if asyncio.iscoroutine(result):
                    await result
        if event_stream is not None:
            await event_stream.aclose()

    async def handle_host_death(self) -> None:
        epoch = self.host_epoch
        manager = self.terminal_manager
        self.running = False
        self.native_available = False
        self._healthy_since = None
        if manager is not None:
            machine_id = require_machine_id()
            rows = [
                row for row in manager.list_live_by_machine(machine_id) if row.backend == "native"
            ]
            for row in rows:
                if epoch is not None and row.host_epoch not in {None, epoch}:
                    manager.mark_orphaned(row.id)
                    self._interrupt(row.agent_run_id)
                    if row.process:
                        await self.reap_recorded_process(row.process)
                    continue
                if row.state == "live":
                    manager.mark_orphaned(row.id)
                    self._interrupt(row.agent_run_id)
                if row.process:
                    await self.reap_recorded_process(row.process)
        if self._stop_requested or self.host_drained:
            return
        await self.ensure_restart()

    async def reap_recorded_process(self, process: Any) -> None:
        if not isinstance(process, dict):
            return
        await asyncio.to_thread(
            reap_recorded_process,
            process,
            grace_seconds=self.config.shutdown_grace_seconds,
        )

    async def handle_spawn_prepared(self, event: dict[str, Any]) -> None:
        manager = self.terminal_manager
        if manager is None:
            return
        terminal_id = str(event["terminal_id"])
        spawn_key = str(event["spawn_key"])
        pending = manager.get(terminal_id)
        if pending is None:
            return
        recorded = manager.record_process(
            terminal_id,
            {
                "host_terminal_id": str(event["host_terminal_id"]),
                "pgid": event["pgid"],
                "start_time": event["start_time"],
            },
            attempt_generation=pending.attempt_generation,
            attempt_started_at=pending.attempt_started_at,
        )
        if recorded is None:
            return
        client = self._client
        if client is None:
            # A connection this daemon just opened is unauthenticated, and the
            # host refuses `spawn_commit` on one; handshake before commanding,
            # and publish the client only once it is usable (#22232).
            client = await self._connect()
            await self._handshake(client)
            self._client = client
        await client.spawn_commit(terminal_id, spawn_key, self.config.commit_deadline_ms)

    async def reconcile(
        self,
        *,
        host_rows: list[Any] | None = None,
        host_epoch: str | None = None,
        settle_indeterminate: bool = False,
    ) -> None:
        manager = self.terminal_manager
        if manager is None or self.upgrade.is_open:
            return
        client = self._client
        epoch = host_epoch if host_epoch is not None else (self.host_epoch or "")
        machine_id = require_machine_id()
        rows: list[Any] = [] if host_rows is None else host_rows
        if host_rows is None and client is not None:
            try:
                rows = list(await client.list_terminals())
            except Exception as exc:
                self.last_error = str(exc)
                return

        async def kill(host_terminal_id: str) -> None:
            if client is None:
                return
            await client.kill(host_terminal_id)

        try:
            error = await reconcile_host_inventory(
                terminal_manager=manager,
                machine_id=machine_id,
                host_epoch=epoch,
                host_rows=rows,
                spawn_in_doubt_seconds=self.terminal_config.spawn_in_doubt_seconds,
                run_manager=self.run_manager,
                kill=kill,
                unknown_grace_seconds=self.config.shutdown_grace_seconds,
                settle_indeterminate=settle_indeterminate,
            )
        except ReconcileError as exc:
            logger.warning("host inventory reconcile skipped invalid identity: %s", exc)
            self.last_error = str(exc)
            self._record_observation_health(rows)
            return
        if error:
            self.last_error = error
        self._record_observation_health(rows)

    def _record_observation_health(self, host_rows: list[Any]) -> None:
        manager = self.terminal_manager
        if manager is None:
            return
        for row in host_rows:
            state = str(getattr(row, "observation_state", "live") or "live")
            reason = getattr(row, "observation_reason", None)
            generation = int(getattr(row, "observation_generation", 1) or 1)
            terminal_id = str(row.terminal_id)
            self.observation_health[terminal_id] = {
                "observation_state": state,
                "observation_reason": reason,
                "observation_generation": generation,
            }
            if state in {"stale", "orphaned_observation"}:
                continue
            if state == "live":
                continue

    def note_confirmed_absence(self, terminal_id: str) -> None:
        manager = self.terminal_manager
        if manager is None:
            return
        manager.mark_exited(terminal_id)
        self.observation_health.pop(terminal_id, None)

    async def _try_adopt(self) -> _Adopt:
        """Probe the control socket; adopt a matching host, never disturb one."""
        socket_path = control_socket_path(self.socket_dir)
        if self._connector is None and not socket_path.exists():
            return _Adopt.ABSENT
        try:
            client = await self._connect()
        except (OSError, ConnectionError, HostUnavailableError) as exc:
            # Nobody is listening: a stale socket file, not a live host.
            # `HostClient.connect` wraps the refused connection in
            # `HostUnavailableError` (a RuntimeError), so the probe failure has
            # to be caught by type here or a stale socket aborts the spawn and
            # leaves native launches degraded until a restart (#22425).
            self.last_error = str(exc)
            return _Adopt.ABSENT
        previous_mismatch = self.host_mismatch
        self.host_mismatch = None
        try:
            hello, ping = await self._handshake(client)
            if not pid_matches_ping(
                socket_dir=self.socket_dir,
                host_pid=ping.host_pid,
                identity=self._pid_identity,
            ):
                raise HostControlError(
                    f"host pid {ping.host_pid} does not match the pidfile or a live gterm"
                )
            # Only a host that passed every check above can be refused by epoch,
            # matching the Rust supervisor's adoption matrix (plan 1.2.2).
            epoch = ping.host_epoch or hello.host_epoch
            if self._epoch_bound_elsewhere(epoch):
                raise HostEpochRefusedError(f"host epoch {epoch} is bound to another machine")
        except (
            OSError,
            HostControlError,
            HostCommandError,
            PermissionError,
            ConnectionError,
        ) as exc:
            await self._close_client(client)
            self.host_mismatch = str(exc)
            self.last_error = str(exc)
            refused = isinstance(exc, HostEpochRefusedError)
            self.failure_reason = "epoch_refused" if refused else "other"
            if self.host_mismatch != previous_mismatch:
                logger.warning(
                    "gterm host at %s is alive but not adoptable (%s); leaving it and its "
                    "terminals running. Adoption is retried every %ss; `gobby restart` "
                    "re-probes immediately.",
                    socket_path,
                    exc,
                    self.config.health_interval_seconds,
                )
            return _Adopt.MISMATCH
        except BaseException:
            # The epoch read can fail at the database; never leak the probe.
            await self._close_client(client)
            raise
        self._client = client
        self.host_epoch = ping.host_epoch or hello.host_epoch
        self.host_generation = ping.generation
        self.host_pid = ping.host_pid
        self.protocol_version = int(hello.protocol_version)
        self.frame_protocol_version = hello.frame_protocol_version
        self.capabilities = tuple(hello.capabilities)
        self.adopted = True
        self.spawned_this_construction = False
        await self.upgrade.observe(client, ping, self.capabilities)
        return _Adopt.ADOPTED

    def _epoch_bound_elsewhere(self, epoch: str | None) -> bool:
        if self.terminal_manager is None or not epoch:
            return False
        machines = self.terminal_manager.native_epoch_machine_ids(epoch)
        return bool(machines - {require_machine_id()})

    async def _spawn_and_connect(self) -> None:
        client, hello, ping = await self._spawn_candidate()
        self._publish_spawned_client(client, hello, ping)

    def _check_socket_paths(self) -> None:
        limit = 107 if sys.platform.startswith("linux") else 103
        for path in (control_socket_path(self.socket_dir), frames_socket_path(self.socket_dir)):
            length = len(os.fsencode(path))
            if length > limit:
                raise HostUnavailableError(
                    f"gterm socket path {path} is too long ({length} bytes; "
                    f"AF_UNIX sun_path limit {limit} bytes); "
                    "set terminal_host.socket_dir to a shorter directory"
                )

    async def _spawn_candidate(self) -> tuple[Any, Any, Any]:
        if self._stop_requested or self.host_drained:
            raise HostManagerStopped("gterm host manager stopped")
        self._check_socket_paths()
        # A host spawned earlier that is still running may be starting. It reads
        # the token file once at startup and binds with that token, so rotating
        # now would lock the daemon out of it: wait on its socket instead.
        spawned_running = self._process is not None and self._process.poll() is None
        if not spawned_running and not host_job_running(self.socket_dir, self._launchctl_runner):
            # Nothing spawned earlier is running, so a fresh token cannot lock
            # out a live host.
            if control_token_path(self.socket_dir).exists():
                self.rotate_control_token()
            else:
                self.ensure_control_token()
            process = self._spawn_host_process()
            self._process = process
            pid = int(getattr(process, "pid", 0) or 0)
            if pid:
                write_pidfile(self.socket_dir, pid)
        token = self.ensure_control_token()
        client = await self._wait_for_client()
        hello = await client.hello(CONTROL_PROTOCOL_VERSION, token)
        ping = await client.ping()
        return client, hello, ping

    def _publish_spawned_client(self, client: Any, hello: Any, ping: Any) -> None:
        self._client = client
        self.host_epoch = ping.host_epoch or hello.host_epoch
        self.host_generation = ping.generation
        self.host_pid = ping.host_pid
        self.protocol_version = int(hello.protocol_version)
        self.frame_protocol_version = hello.frame_protocol_version
        self.capabilities = tuple(hello.capabilities)
        self.adopted = False
        self.spawned_this_construction = True
        self.restart_count += 1
        self.failure_reason = None
        self._healthy_since = self._monotonic()

    def _installed_binary(self) -> str | None:
        """The gterm a spawn launches and an upgrade execs into."""
        return self.config.binary_path or resolve_native_bin("gterm")

    def _spawn_host_process(self) -> Any:
        if self._spawner is not None:
            spawned = self._spawner()
            if spawned is None:
                raise FileNotFoundError("gterm")
            return spawned
        binary = self._installed_binary()
        if not binary:
            raise FileNotFoundError("gterm")
        log_dir = self.socket_dir / "logs"
        log_dir.mkdir(parents=True, exist_ok=True)
        log_path = log_dir / HOST_LOG_NAME
        env = os.environ.copy()
        # The supervisor descriptor belongs to the daemon.
        env.pop("GOBBY_SUPERVISOR_FD", None)
        # A new host's shells are independent of the seat that launched the daemon.
        env.pop("GOBBY_PANE_ID", None)
        env.pop("GOBBY_PANE_REF", None)
        env["GTERM_LOG_FILE"] = str(log_path)
        total = self.config.max_attachments_total
        total_args = [] if total is None else ["--max-attachments-total", str(total)]
        argv = [
            binary,
            "host",
            "--socket-dir",
            str(self.socket_dir),
            *total_args,
            "--max-attachments-per-terminal",
            str(self.config.max_attachments_per_terminal),
            "--native-scrollback-max-lines",
            str(self.config.native_scrollback_max_lines),
            "--native-scrollback-max-bytes",
            str(self.config.native_scrollback_max_bytes),
        ]
        if self._launchctl_runner is not None:
            job = launch_or_none(
                socket_dir=self.socket_dir,
                argv=argv,
                env=env,
                log_path=log_path,
                cwd=Path.cwd(),
                runner=self._launchctl_runner,
            )
            if job is not None:
                return job
        with log_path.open("a", encoding="utf-8") as log_file:
            return __import__("subprocess").Popen(  # nosec B603
                argv,
                stdin=__import__("subprocess").DEVNULL,
                stdout=log_file,
                stderr=log_file,
                start_new_session=True,
                env=env,
            )

    async def _wait_for_client(self) -> Any:
        deadline = asyncio.get_running_loop().time() + HOST_READY_DEADLINE_SECONDS
        last_error: Exception | None = None
        while asyncio.get_running_loop().time() < deadline:
            try:
                return await self._connect()
            except Exception as exc:
                last_error = exc
                await asyncio.sleep(0.05)
        raise HostStartTimeoutError(f"gterm control socket never appeared: {last_error}")

    async def _connect(self) -> Any:
        if self._connector is not None:
            return await self._connector()
        return await HostClient.connect(
            control_socket_path(self.socket_dir),
            write_ack_timeout_seconds=self.config.write_ack_timeout_seconds,
        )

    async def _handshake(self, client: Any) -> tuple[Any, Any]:
        """Authenticate a fresh control connection and probe it.

        The host answers every verb but ``hello`` with ``unauthenticated`` and
        hangs up, so a connection this daemon just opened is useless until this
        runs. Returns the hello and ping payloads.
        """
        token = self.ensure_control_token()
        hello = await client.hello(CONTROL_PROTOCOL_VERSION, token)
        if int(hello.protocol_version) < CONTROL_PROTOCOL_VERSION:
            raise HostControlError(
                f"host speaks control protocol {hello.protocol_version}, "
                f"daemon needs {CONTROL_PROTOCOL_VERSION}"
            )
        return hello, await client.ping()

    async def _close_client(self, client: Any) -> None:
        close = getattr(client, "close", None)
        if callable(close):
            result = close()
            if asyncio.iscoroutine(result):
                await result

    def _interrupt(self, run_id: str | None) -> None:
        if not run_id or self.run_manager is None:
            return
        cancel = getattr(self.run_manager, "cancel", None)
        if callable(cancel):
            cancel(run_id, terminal_reason="daemon_stop")

    def set_input_activity_sink(self, sink: InputActivitySink | None) -> None:
        """Receive every accepted direct-input write the host reports.

        The sink runs on the event reader, so it must stay cheap: it observes
        turn interrupts and lifts write quarantines, never per-key row reads.
        """
        self.input_activity_sink = sink

    def _arm_health(self) -> None:
        try:
            loop = asyncio.get_running_loop()
        except RuntimeError:
            return
        if self._health_task is not None:
            return
        self._health_task = loop.create_task(self._health_loop(), name="gterm-host-health")

    def _record_healthy_ping(self) -> None:
        self.last_error = None
        now = self._monotonic()
        if self._healthy_since is None:
            self._healthy_since = now
            return
        if now - self._healthy_since >= 60.0:
            self.backoff_seconds = 0.0
            self._restart_failures = 0

    def _adopt_client(self, client: Any, hello: HelloResult, ping: PingResult) -> None:
        """Make a freshly probed connection current; its hello and ping count as healthy."""
        self._client = client
        self.host_epoch = ping.host_epoch or hello.host_epoch
        self.host_generation = ping.generation
        self.host_pid = ping.host_pid
        self.capabilities = tuple(hello.capabilities)
        self.protocol_version = int(hello.protocol_version)
        self.frame_protocol_version = hello.frame_protocol_version
        self.failure_reason = None
        self._record_healthy_ping()

    async def _health_loop(self) -> None:
        interval = self.config.health_interval_seconds
        while not self._stop_requested:
            delay = interval
            await self._sleep(delay)
            if self._stop_requested:
                return
            client = self._client
            if client is None:
                if self.host_mismatch is not None:
                    await self._retry_adoption()
                elif not self.running:
                    # A start that never produced a host (stale socket, spawn
                    # failure): re-probe and spawn from here so recovery does
                    # not need a daemon restart (#22425).
                    await self._start_host()
                continue
            if self.upgrade.expired():
                fresh = await self.upgrade.settle_expired(self._fresh_probe)
                if fresh is None:
                    if await self._host_death_continues():
                        continue
                    return
                # Adopt before the await: the window is already closed, so a
                # relay waiting on it must find the fresh generation.
                self._adopt_client(*fresh)
                await self._close_client(client)
                continue
            try:
                ping = await client.ping()
                self.host_pid = ping.host_pid
                self.host_epoch = ping.host_epoch
                self.host_generation = ping.generation
                await self.upgrade.observe(client, ping, self.capabilities)
                await self.reconcile()
                self._record_healthy_ping()
            except Exception as exc:
                self.last_error = str(exc)
                self._healthy_since = None
                pid = self.host_pid
                if isinstance(pid, int) and pid > 0 and self._pid_identity(pid):
                    logger.warning("gterm control probe failed; reconnecting live host: %s", exc)
                    try:
                        await self._close_client(client)
                        replacement, hello, ping = await self._fresh_probe()
                        self._adopt_client(replacement, hello, ping)
                        await self.upgrade.observe(replacement, ping, self.capabilities)
                    except Exception as reconnect_exc:
                        self.last_error = str(reconnect_exc)
                        # Mid-upgrade the host restores and refuses connects for a while.
                        if self.upgrade.is_open or await self._host_death_continues():
                            continue
                        return
                    continue
                if self.upgrade.is_open or await self._host_death_continues():
                    continue
                return

    async def _host_death_continues(self) -> bool:
        """Run host death; True while the health loop should keep probing."""
        try:
            await self.handle_host_death()
        except HostManagerStopped:
            return False
        return self.running

    async def _fresh_probe(self) -> tuple[Any, Any, Any]:
        """A new authenticated connection and its hello and ping."""
        client = await self._connect()
        try:
            hello, ping = await self._handshake(client)
        except BaseException:
            await self._close_client(client)
            raise
        return client, hello, ping


# Re-export for tests that import the filename from host_protocol via manager.
__all__ = ["CONTROL_TOKEN_FILE_NAME", "TerminalHostManager"]
