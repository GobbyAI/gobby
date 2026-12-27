"""Workspace ops shared by every surface (plan gclient-workspaces 2.1).

The WebSocket, MCP, and CLI surfaces call these ops with an ``actor`` they
derived (``operator`` or ``session:<id>``); this module never inspects a token.
Every op sweeps its workspace's dead panes first, raises ``WorkspaceOpError``
carrying one of six codes, and publishes a ``WorkspaceEvent`` for each
mutation. Ops that kill, spawn into, adopt, or write a terminal check the
actor's scope (``gobby.terminals.actor_scope``); row-only ops are open to any
actor. The only process-local state, the in-flight spawn guard, lives on the
shared ``WorkspaceManager``, so each surface may build its own ``WorkspaceOps``.
Because that guard is per daemon, ops refuse another node's rows with
``invalid_op`` before sweeping them.
"""

from __future__ import annotations

import asyncio
import logging
import os
import time
from collections.abc import Awaitable, Callable, Iterable, Mapping
from typing import Any, TypeVar

from psycopg import Error as PsycopgError
from psycopg.errors import UniqueViolation

from gobby.agents.detection.registry import DetectionManifestRegistry
from gobby.storage.machines import Machine
from gobby.storage.sessions import SessionManager
from gobby.storage.terminals import Terminal, TerminalManager
from gobby.storage.workspace_address import resolve_launch_workspace
from gobby.storage.workspaces import (
    DEFAULT_WORKSPACE_NAME,
    InvalidWorkspaceOpError,
    LayoutChange,
    Workspace,
    WorkspaceBusyError,
    WorkspaceManager,
    WorkspaceNotFoundError,
    WorkspacePane,
    WorkspaceTab,
    WorkspaceTarget,
    mint_pane_id,
)
from gobby.telemetry.query_timing import observe_queries
from gobby.terminals.actor_scope import OPERATOR_ACTOR
from gobby.terminals.lifetime import lifetime_for_role
from gobby.terminals.operator_lane import run_on_operator_lane, run_on_workspace_inventory_lane
from gobby.terminals.runtime import (
    TerminalRuntimeRegistry,
)
from gobby.terminals.termination import kill_terminal
from gobby.terminals.web_spawn import spawn_web_terminal
from gobby.terminals.workspace_contract import (
    WorkspaceEvent,
    WorkspaceEventKind,
    WorkspaceOpError,
    WorkspaceSnapshot,
    _identity_env,
    _pane_of,
    _require_local,
    _tab_of,
    _workspace_of,
    storage_errors,
)
from gobby.terminals.workspace_pane_access import ShellSpawn, WorkspacePaneAccess
from gobby.terminals.workspace_pane_io import WorkspacePaneIOMixin
from gobby.terminals.write_coordinator import WriteCoordinator

logger = logging.getLogger(__name__)


def _published_seq(result: object) -> int | None:
    if isinstance(result, bool) or not isinstance(result, int | Mapping):
        return None
    if isinstance(result, int):
        return result
    seq = result.get("seq")
    if isinstance(seq, bool) or not isinstance(seq, int):
        return None
    return seq


_T = TypeVar("_T")

PANE_ROWS, PANE_COLS = 24, 80
PANE_SPAWN_TIMEOUT_SECONDS = 30.0
SLOW_WORKSPACE_SNAPSHOT_SECONDS = 1.0
# An orphaned terminal's process may still run, so closing its pane retries the kill.
_KILLABLE_STATES = frozenset({"pending", "live", "orphaned"})


def _default_pane_shell() -> str:
    """Resolve the daemon account's shell for a new workspace pane."""
    if os.name == "nt":
        return "zsh"

    import pwd

    def usable(path: str) -> bool:
        return os.path.isabs(path) and os.path.isfile(path) and os.access(path, os.X_OK)

    shell = os.environ.get("SHELL", "")
    if usable(shell):
        return shell
    try:
        shell = pwd.getpwuid(os.getuid()).pw_shell
    except KeyError:
        return "/bin/sh"
    return shell if usable(shell) else "/bin/sh"


def _spawn_size(rows: int | None, cols: int | None) -> tuple[int, int]:
    """The PTY size a new pane spawns at: the client's viewport, else the default."""
    if rows is None and cols is None:
        return PANE_ROWS, PANE_COLS
    if rows is None or cols is None or rows < 1 or cols < 1:
        raise WorkspaceOpError("invalid_op", "rows and cols must be positive and given together")
    return rows, cols


class WorkspaceOps(WorkspacePaneIOMixin):
    """Execute ``workspace.*``, ``tab.*``, and ``pane.*`` ops for every surface."""

    def __init__(
        self,
        *,
        workspaces: WorkspaceManager,
        terminals: TerminalManager,
        registry: TerminalRuntimeRegistry,
        coordinator: WriteCoordinator,
        sessions: SessionManager,
        publish: Callable[[WorkspaceEvent], Awaitable[object]],
    ) -> None:
        self._workspaces = workspaces
        self._terminals = terminals
        self._registry = registry
        self._coordinator = coordinator
        self._sessions = sessions
        self._publish = publish
        self._publish_fence = asyncio.Lock()
        self._detection_registry = DetectionManifestRegistry(workspaces.db)
        self._pane_access = WorkspacePaneAccess(
            workspaces=workspaces, terminals=terminals, registry=registry, sessions=sessions
        )

    # -- workspaces ---------------------------------------------------------

    async def workspace_create(
        self, actor: str, name: str = DEFAULT_WORKSPACE_NAME, *, node: str | None = None
    ) -> Workspace:
        """Return the node's workspace named ``name``, creating it when missing."""
        machine = await self._db(self._workspaces.resolve_node, node)
        _require_local(machine)
        workspace, created = await self._db_guarded(self._workspaces.create, machine.id, name)
        if created:
            await self._emit("workspace.created", workspace.id, workspace=workspace)
        await self._sweep(workspace.id)
        return workspace

    async def workspace_list(self, actor: str, *, node: str | None = None) -> tuple[Workspace, ...]:
        """Every workspace on the node, lowest ref first."""
        del actor
        return await run_on_operator_lane(self._list_workspaces, node)

    def _list_workspaces(self, node: str | None) -> tuple[Workspace, ...]:
        with storage_errors():
            machine = self._workspaces.resolve_node(node)
            _require_local(machine)
            return tuple(self._workspaces.list_for_node(machine.id))

    def _rename_workspace(self, workspace_id: str, name: str) -> Workspace:
        with storage_errors():
            return self._workspaces.rename(workspace_id, name)

    async def workspace_rename(
        self, actor: str, workspace: str, name: str, *, node: str | None = None
    ) -> Workspace:
        target = _workspace_of(await self._enter(workspace, node), workspace)
        renamed = await run_on_operator_lane(self._rename_workspace, target.id, name)
        await self._emit("workspace.renamed", renamed.id, workspace=renamed)
        return renamed

    async def workspace_close(
        self, actor: str, workspace: str, *, node: str | None = None
    ) -> Workspace:
        """Close every tab and the workspace, then kill the owned live terminals."""
        target = _workspace_of(await self._enter(workspace, node), workspace)
        panes = await self._db(self._workspaces.list_panes, target.id)
        doomed = await self._db(self._closing, actor, panes)
        closed = await self._db_guarded(
            self._workspaces.close,
            target.id,
            refuse_in_flight=True,
            expected_panes={pane.id: pane.terminal_id for pane in panes},
        )
        await self._emit("workspace.closed", closed.id, workspace=closed)
        await self._kill(doomed)
        return closed

    async def workspace_set_focus_hints(
        self,
        actor: str,
        workspace: str,
        *,
        project_id: str | None,
        tab: str | None,
        pane: str | None,
        node: str | None = None,
    ) -> tuple[Workspace, WorkspaceTab | None]:
        target = _workspace_of(await self._enter(workspace, node), workspace)
        tab_id = None if tab is None else _tab_of(await self._db(self._resolve, tab, node), tab).id
        pane_id = (
            None
            if pane is None
            else _pane_of(await self._db(self._resolve, pane, node), pane)[1].id
        )
        return await self._store_focus("focus_hints", target.id, project_id, tab_id, pane_id)

    async def workspace_select(
        self,
        actor: str,
        workspace: str,
        tab: str,
        *,
        pane: str | None = None,
        node: str | None = None,
    ) -> tuple[Workspace, WorkspaceTab | None]:
        """Focus ``tab`` (on ``pane``, else its own focused pane) for every window.

        Unlike a window persisting its own focus, the ``focus_requested`` event
        asks each attached window to show it.
        """
        target = _workspace_of(await self._enter(workspace, node), workspace)
        selected = _tab_of(await self._db(self._resolve, tab, node), tab)
        pane_id = (
            selected.focused_pane_id
            if pane is None
            else _pane_of(await self._db(self._resolve, pane, node), pane)[1].id
        )
        return await self._store_focus(
            "focus_requested", target.id, selected.project_id, selected.id, pane_id
        )

    async def _store_focus(
        self,
        kind: WorkspaceEventKind,
        workspace_id: str,
        project_id: str | None,
        tab_id: str | None,
        pane_id: str | None,
    ) -> tuple[Workspace, WorkspaceTab | None]:
        hinted, focused = await self._db_guarded(
            self._workspaces.set_focus_hints,
            workspace_id,
            project_id=project_id,
            tab_id=tab_id,
            pane_id=pane_id,
        )
        await self._emit(
            kind, hinted.id, workspace=hinted, tabs=() if focused is None else (focused,)
        )
        return hinted, focused

    async def workspace_snapshot(
        self,
        actor: str,
        workspace: str | None = None,
        *,
        node: str | None = None,
        project_id: str | None = None,
        sweep_dead_panes: bool = True,
    ) -> WorkspaceSnapshot:
        """Sweep and read a whole workspace; absent, the node's default, created on first use.

        A registered ``project_id`` with no explicit workspace resolves that
        project's default workspace instead of the projectless scratch. The rows
        are read on the same thread as the sweep. Sweep removals are published
        before the fence opens, and ``lifecycle_seq`` is that last removal so a
        workspace publish waiting on the fence stays above the watermark.
        With ``sweep_dead_panes=False``, read an explicit existing workspace without
        pruning panes, publishing removals, or creating a default workspace.
        """
        started = time.monotonic()
        if not sweep_dead_panes and workspace is None:
            raise WorkspaceOpError(
                "invalid_op", "Read-only snapshots require an explicit workspace"
            )
        query_seconds = pool_seconds = 0.0
        query_count = pool_acquires = 0

        def observe_query(seconds: float) -> None:
            nonlocal query_seconds, query_count
            query_seconds += seconds
            query_count += 1

        def observe_pool_acquire(seconds: float) -> None:
            nonlocal pool_seconds, pool_acquires
            pool_seconds += seconds
            pool_acquires += 1

        with observe_queries(observe_query, pool_acquire_observer=observe_pool_acquire):
            if workspace is None and project_id is None:
                workspace = (await self.workspace_create(actor, node=node)).id
            elif workspace is None:
                machine = await self._db(self._workspaces.resolve_node, node)
                _require_local(machine)
                resolved, created = await self._db_guarded(
                    resolve_launch_workspace,
                    self._workspaces,
                    machine.id,
                    workspace=None,
                    project_id=project_id,
                )
                if created:
                    await self._emit("workspace.created", resolved.id, workspace=resolved)
                workspace = resolved.id
            fence_start = time.monotonic()
            storage_timing: dict[str, float] = {}
            async with self._publish_fence:
                fence_acquired = time.monotonic()
                read = (
                    run_on_workspace_inventory_lane
                    if actor != OPERATOR_ACTOR and not sweep_dead_panes
                    else self._db
                )
                snapshot, change = await read(
                    self._snapshot_storage,
                    workspace,
                    node,
                    storage_timing,
                    sweep_dead_panes=sweep_dead_panes,
                )
                storage_done = time.monotonic()
                seq = (
                    await self._publish_removal(snapshot.workspace.id, change, fenced=False)
                    if sweep_dead_panes
                    else None
                )
                published = time.monotonic()
        if published - started >= SLOW_WORKSPACE_SNAPSHOT_SECONDS:
            worker_started = storage_timing["worker_started"]
            worker_finished = storage_timing["worker_finished"]
            logger.warning(
                "Slow workspace snapshot | workspace_id=%s total_ms=%.1f resolve_ms=%.1f "
                "fence_wait_ms=%.1f worker_wait_ms=%.1f worker_ms=%.1f "
                "worker_return_ms=%.1f target_ms=%.1f sweep_ms=%.1f "
                "tabs_ms=%.1f panes_ms=%.1f publish_ms=%.1f removed_panes=%d "
                "query_ms=%.1f query_count=%d pool_wait_ms=%.1f pool_acquires=%d",
                snapshot.workspace.id,
                (published - started) * 1000,
                (fence_start - started) * 1000,
                (fence_acquired - fence_start) * 1000,
                (worker_started - fence_acquired) * 1000,
                (worker_finished - worker_started) * 1000,
                (storage_done - worker_finished) * 1000,
                storage_timing["target"],
                storage_timing["sweep"],
                storage_timing["tabs"],
                storage_timing["panes"],
                (published - storage_done) * 1000,
                len(change.removed_panes),
                query_seconds * 1000,
                query_count,
                pool_seconds * 1000,
                pool_acquires,
            )
        if seq is None:
            return snapshot
        return WorkspaceSnapshot(
            node=snapshot.node,
            workspace=snapshot.workspace,
            tabs=snapshot.tabs,
            panes=snapshot.panes,
            lifecycle_seq=seq,
        )

    # -- tabs ---------------------------------------------------------------

    async def tab_create(
        self,
        actor: str,
        workspace: str,
        project_id: str,
        *,
        worktree_id: str | None = None,
        title: str | None = None,
        role: str | None = None,
        terminal_id: str | None = None,
        cwd: str | None = None,
        node: str | None = None,
        terminal_theme: dict[str, object] | None = None,
        rows: int | None = None,
        cols: int | None = None,
    ) -> LayoutChange:
        """Make a tab whose first pane spawns a shell in the checkout or adopts ``terminal_id``.

        ``terminal_theme`` is the requesting client's colours for a spawned shell. ``rows``
        and ``cols`` size that shell to the client's viewport; give both or neither.
        """
        if role == "":
            raise WorkspaceOpError("invalid_op", "Pane role must be non-empty")
        spawn_rows, spawn_cols = _spawn_size(rows, cols)
        target = await self._enter(workspace, node)
        home = _workspace_of(target, workspace)
        source = await self._db(
            self._pane_access.source, actor, home, project_id, worktree_id, terminal_id, cwd
        )
        pane_id = mint_pane_id()
        await self._db(self._workspaces.mark_spawn_in_flight, pane_id)
        try:
            change = await self._db_guarded(
                self._workspaces.create_tab,
                home.id,
                pane_id=pane_id,
                project_id=project_id,
                worktree_id=worktree_id,
                title=title,
                role=role,
            )
            pane = await self._fill(
                target.node,
                home,
                change.tabs[0],
                change.panes[0],
                source,
                terminal_theme,
                rows=spawn_rows,
                cols=spawn_cols,
            )
        finally:
            await self._db(self._workspaces.clear_spawn_in_flight, pane_id)
        await self._emit("tab.created", home.id, tabs=change.tabs, panes=(pane,))
        return LayoutChange(panes=(pane,), tabs=change.tabs)

    async def tab_rename(
        self, actor: str, tab: str, title: str | None, *, node: str | None = None
    ) -> WorkspaceTab:
        target = _tab_of(await self._enter(tab, node), tab)
        renamed = await self._db_guarded(self._workspaces.rename_tab, target.id, title)
        await self._emit("tab.renamed", renamed.workspace_id, tabs=(renamed,))
        return renamed

    async def tab_move(
        self,
        actor: str,
        tab: str,
        position: int,
        *,
        workspace: str | None = None,
        node: str | None = None,
    ) -> LayoutChange:
        """Move a tab to ``position`` in its own workspace or in ``workspace``."""
        target = await self._enter(tab, node)
        moving = _tab_of(target, tab)
        source = target.workspace.id
        destination = (
            source
            if workspace is None
            else _workspace_of(await self._db(self._resolve, workspace, node), workspace).id
        )
        change = await self._db_guarded(
            self._workspaces.move_tab,
            moving.id,
            workspace_id=destination,
            position=position,
            refuse_in_flight=True,
        )
        await self._emit("tab.moved", destination, tabs=change.tabs)
        if destination != source:
            moved = [row for row in change.tabs if row.id == moving.id]
            await self._emit("tab.moved", source, tabs=moved)
        return change

    async def tab_reorder(
        self, actor: str, workspace: str, order: list[str], *, node: str | None = None
    ) -> LayoutChange:
        """Put a workspace's tabs in ``order``, which names each of its tabs once."""
        target = _workspace_of(await self._enter(workspace, node), workspace)
        change = await self._db_guarded(self._workspaces.reorder_tabs, target.id, order)
        await self._emit("tab.moved", target.id, tabs=change.tabs)
        return change

    async def tab_close(self, actor: str, tab: str, *, node: str | None = None) -> LayoutChange:
        """Close a tab with its panes, then kill the owned live terminals."""
        target = await self._enter(tab, node)
        closing = _tab_of(target, tab)
        panes = await self._db(self._workspaces.list_panes, target.workspace.id)
        own = [row for row in panes if row.tab_id == closing.id]
        doomed = await self._db(self._closing, actor, own)
        change = await self._db_guarded(
            self._workspaces.close_tab,
            closing.id,
            refuse_in_flight=True,
            expected_panes={pane.id: pane.terminal_id for pane in own},
        )
        await self._emit(
            "tab.closed",
            target.workspace.id,
            tabs=change.removed_tabs,
            panes=change.removed_panes,
        )
        await self._kill(doomed)
        return change

    # -- pane layout ----------------------------------------------------------

    async def pane_split(
        self,
        actor: str,
        pane: str,
        axis: str,
        *,
        role: str | None = None,
        terminal_id: str | None = None,
        cwd: str | None = None,
        node: str | None = None,
        terminal_theme: dict[str, object] | None = None,
        rows: int | None = None,
        cols: int | None = None,
    ) -> LayoutChange:
        """Split ``pane`` with a new pane that spawns a shell or adopts ``terminal_id``.

        The pane row is inserted (terminal NULL, guarded as in flight) before the
        spawn; a failed spawn removes it again and raises ``terminal_failed``.
        ``rows`` and ``cols`` size a spawned shell to its viewport; give both or neither.
        """
        if role == "":
            raise WorkspaceOpError("invalid_op", "Pane role must be non-empty")
        spawn_rows, spawn_cols = _spawn_size(rows, cols)
        target = await self._enter(pane, node)
        tab, beside = _pane_of(target, pane)
        source = await self._db(
            self._pane_access.source,
            actor,
            target.workspace,
            tab.project_id,
            tab.worktree_id,
            terminal_id,
            cwd,
        )
        pane_id = mint_pane_id()
        await self._db(self._workspaces.mark_spawn_in_flight, pane_id)
        try:
            change = await self._db_guarded(
                self._workspaces.add_pane,
                pane_id,
                beside=beside.id,
                axis=axis,
                role=role,
                expected_workspace_id=target.workspace.id,
                expected_tab_id=tab.id,
                expected_project_id=tab.project_id,
            )
            added = await self._fill(
                target.node,
                target.workspace,
                change.tabs[0],
                change.panes[0],
                source,
                terminal_theme,
                rows=spawn_rows,
                cols=spawn_cols,
            )
        finally:
            await self._db(self._workspaces.clear_spawn_in_flight, pane_id)
        await self._emit("pane.added", target.workspace.id, tabs=change.tabs, panes=(added,))
        return LayoutChange(panes=(added,), tabs=change.tabs)

    async def pane_swap(
        self, actor: str, pane: str, other: str, *, node: str | None = None
    ) -> WorkspaceTab:
        first = _pane_of(await self._enter(pane, node), pane)[1]
        second = _pane_of(await self._db(self._resolve, other, node), other)[1]
        tab = await self._db_guarded(
            self._workspaces.swap_panes, first.id, second.id, refuse_in_flight=True
        )
        await self._emit("pane.swapped", tab.workspace_id, tabs=(tab,))
        return tab

    async def pane_move(
        self,
        actor: str,
        pane: str,
        tab: str,
        *,
        beside: str | None = None,
        axis: str = "horizontal",
        node: str | None = None,
    ) -> LayoutChange:
        """Move a pane beside ``beside`` in ``tab``; its source split collapses.

        Each workspace's event carries only its own tabs; both carry the moved pane,
        as ``tab.move`` hands the source workspace the tab that left it. A destination
        in another project is refused as ``invalid_move``.
        """
        target = await self._enter(pane, node)
        source, moving = _pane_of(target, pane)
        destination = _tab_of(await self._db(self._resolve, tab, node), tab)
        if destination.project_id != source.project_id:
            raise WorkspaceOpError("invalid_move", "destination belongs to another project")
        beside_id = (
            None
            if beside is None
            else _pane_of(await self._db(self._resolve, beside, node), beside)[1].id
        )
        change = await self._db_guarded(
            self._workspaces.move_pane,
            moving.id,
            tab_id=destination.id,
            beside=beside_id,
            axis=axis,
            refuse_in_flight=True,
        )
        for workspace_id in dict.fromkeys((destination.workspace_id, target.workspace.id)):
            own_tabs = [row for row in change.tabs if row.workspace_id == workspace_id]
            await self._emit("pane.moved", workspace_id, tabs=own_tabs, panes=change.panes)
        if change.removed_tabs:
            await self._emit("tab.removed", target.workspace.id, tabs=change.removed_tabs)
        return change

    async def tab_rebalance(
        self,
        actor: str,
        tab: str,
        columns: int = 80,
        rows: int | None = None,
        *,
        node: str | None = None,
        workspace: str | None = None,
        arrangement: str = "balanced",
    ) -> WorkspaceTab:
        if workspace is None:
            target = _tab_of(await self._enter(tab, node), tab)
        else:
            target = await self._titled_tab(workspace, node, tab)
        updated = await self._db_guarded(
            self._workspaces.rebalance_tab, target.id, columns, rows, arrangement
        )
        await self._emit("pane.resized", updated.workspace_id, tabs=(updated,))
        return updated

    async def _titled_tab(self, workspace: str, node: str | None, title: str) -> WorkspaceTab:
        """Resolve the one tab of ``workspace`` titled ``title``."""
        found = _workspace_of(await self._enter(workspace, node), workspace)
        listed = await self._db(self._workspaces.list_tabs, found.id)
        tabs = [tab for tab in listed if tab.title == title]
        if len(tabs) != 1:
            raise WorkspaceOpError(
                "invalid_ref",
                f"Workspace {workspace!r} needs exactly one tab titled {title!r}; "
                f"{len(tabs)} tabs have that title",
            )
        return tabs[0]

    async def pane_resize(
        self, actor: str, pane: str, ratio: float, *, node: str | None = None
    ) -> WorkspaceTab:
        target = _pane_of(await self._enter(pane, node), pane)[1]
        tab = await self._db_guarded(self._workspaces.set_ratio, target.id, ratio)
        await self._emit("pane.resized", tab.workspace_id, tabs=(tab,))
        return tab

    async def pane_rename(
        self, actor: str, pane: str, label: str | None, *, node: str | None = None
    ) -> WorkspacePane:
        target = await self._enter(pane, node)
        renamed = await self._db_guarded(
            self._workspaces.rename_pane,
            _pane_of(target, pane)[1].id,
            label,
        )
        await self._emit("pane.renamed", target.workspace.id, panes=(renamed,))
        return renamed

    async def _publish_pane_label(self, pane_id: str) -> None:
        """Publish the current pane row after an automatic label reset commits."""
        # The runner broadcaster calls this helper, which stays out of the WS operation inventory.
        async with self._publish_fence:
            try:
                target = await self._db(self._resolve, pane_id, None)
            except WorkspaceOpError as exc:
                if exc.code == "not_found":
                    return
                raise
            if target.pane is not None:
                await self._emit(
                    "pane.renamed", target.workspace.id, panes=(target.pane,), fenced=False
                )

    async def pane_close(self, actor: str, pane: str, *, node: str | None = None) -> LayoutChange:
        """Remove a pane; kill its terminal when it owns a pending, live or orphaned one.

        An adopted terminal is released. A pane whose terminal already exited is
        pruned by the entry sweep, which is then the whole op.
        """
        target = await self._db(self._resolve, pane, node)
        pane_id = _pane_of(target, pane)[1].id
        swept = await self._sweep(target.workspace.id)
        if any(row.id == pane_id for row in swept.removed_panes):
            return swept
        closing = _pane_of(await self._db(self._resolve, pane, node), pane)[1]
        doomed = await self._db(self._closing, actor, [closing])
        change = await self._db_guarded(
            self._workspaces.remove_pane, closing.id, refuse_in_flight=True
        )
        await self._publish_removal(target.workspace.id, change)
        await self._kill(doomed)
        return change

    # -- internals ------------------------------------------------------------

    async def _db(self, fn: Callable[..., _T], /, *args: Any, **kwargs: Any) -> _T:
        """Run one blocking call off the event-loop thread."""
        return await run_on_operator_lane(fn, *args, **kwargs)

    async def _db_guarded(self, fn: Callable[..., _T], /, *args: Any, **kwargs: Any) -> _T:
        """Run one storage call off the loop and translate storage failures."""

        def run() -> _T:
            with storage_errors():
                try:
                    return fn(*args, **kwargs)
                except WorkspaceBusyError as exc:
                    raise WorkspaceOpError("busy", str(exc)) from exc

        return await run_on_operator_lane(run)

    def _resolve(self, reference: str, node: str | None) -> WorkspaceTarget:
        """Resolve a row this node may act on, refusing another node's before any sweep."""
        with storage_errors():
            target = self._workspaces.resolve_reference(reference, node=node)
        _require_local(target.node)
        return target

    async def _enter(self, reference: str, node: str | None) -> WorkspaceTarget:
        """Resolve ``reference`` and sweep its workspace, re-resolving after a prune."""
        target = await run_on_operator_lane(self._resolve, reference, node)
        if (await self._sweep(target.workspace.id)).removed_panes:
            target = await run_on_operator_lane(self._resolve, reference, node)
        return target

    async def _sweep(self, workspace_id: str) -> LayoutChange:
        change = await run_on_operator_lane(self._sweep_storage, workspace_id)
        await self._publish_removal(workspace_id, change)
        return change

    def _sweep_storage(self, workspace_id: str) -> LayoutChange:
        with storage_errors():
            return self._workspaces.sweep_dead_panes(workspace_id)

    def _snapshot_storage(
        self,
        reference: str,
        node: str | None,
        timing: dict[str, float],
        *,
        sweep_dead_panes: bool = True,
    ) -> tuple[WorkspaceSnapshot, LayoutChange]:
        """Reuse one connection, holding any requested sweep locks through the reads."""
        started = time.monotonic()
        with storage_errors(), self._workspaces.db.transaction():
            target = self._resolve(reference, node)
            resolved = time.monotonic()
            change = (
                self._sweep_storage(target.workspace.id) if sweep_dead_panes else LayoutChange()
            )
            swept = time.monotonic()
            if change.removed_panes:
                target = self._resolve(reference, node)
            home = self._workspaces.get(_workspace_of(target, reference).id)
            if home is None:
                raise WorkspaceNotFoundError(f"Workspace {reference!r} not found")
            target_done = time.monotonic()
            tabs = tuple(self._workspaces.list_tabs(home.id))
            tabs_done = time.monotonic()
            panes = tuple(self._workspaces.list_panes(home.id))
            panes_done = time.monotonic()
            snapshot = WorkspaceSnapshot(
                node=target.node,
                workspace=home,
                tabs=tabs,
                panes=panes,
            )
        timing.update(
            worker_started=started,
            target=(resolved - started + target_done - swept) * 1000,
            sweep=(swept - resolved) * 1000,
            tabs=(tabs_done - target_done) * 1000,
            panes=(panes_done - tabs_done) * 1000,
        )
        timing["worker_finished"] = time.monotonic()
        return snapshot, change

    async def _publish_removal(
        self, workspace_id: str, change: LayoutChange, *, fenced: bool = True
    ) -> int | None:
        seq: int | None = None
        if change.removed_panes:
            seq = await self._emit(
                "pane.removed",
                workspace_id,
                tabs=change.tabs,
                panes=change.removed_panes,
                fenced=fenced,
            )
        if change.removed_tabs:
            removed = await self._emit(
                "tab.removed", workspace_id, tabs=change.removed_tabs, fenced=fenced
            )
            if removed is not None:
                seq = removed
        return seq

    async def _emit(
        self,
        kind: WorkspaceEventKind,
        workspace_id: str,
        *,
        workspace: Workspace | None = None,
        tabs: Iterable[WorkspaceTab] = (),
        panes: Iterable[WorkspacePane] = (),
        fenced: bool = True,
    ) -> int | None:
        if not fenced:
            return await self._publish_now(kind, workspace_id, workspace, tabs, panes)
        async with self._publish_fence:
            return await self._publish_now(kind, workspace_id, workspace, tabs, panes)

    async def _publish_now(
        self,
        kind: WorkspaceEventKind,
        workspace_id: str,
        workspace: Workspace | None,
        tabs: Iterable[WorkspaceTab],
        panes: Iterable[WorkspacePane],
    ) -> int | None:
        result = await self._publish(
            WorkspaceEvent(
                kind=kind,
                workspace_id=workspace_id,
                workspace=None if workspace is None else workspace.to_dict(),
                tabs=[tab.to_dict() for tab in tabs],
                panes=[pane.to_dict() for pane in panes],
            )
        )
        return _published_seq(result)

    async def _fill(
        self,
        node: Machine,
        workspace: Workspace,
        tab: WorkspaceTab,
        pane: WorkspacePane,
        source: ShellSpawn | Terminal,
        terminal_theme: dict[str, object] | None = None,
        *,
        rows: int = PANE_ROWS,
        cols: int = PANE_COLS,
    ) -> WorkspacePane:
        """Bind a freshly inserted pane to its adopted or newly spawned terminal."""
        if isinstance(source, Terminal):
            try:
                bound = await self._db(
                    self._workspaces.set_pane_terminal, pane.id, source.id, owns_terminal=False
                )
            except UniqueViolation as exc:
                await self._roll_back(pane.id)
                await self._db(self._pane_access.refuse_held, source.id)
                raise WorkspaceOpError(
                    "busy", f"Terminal {source.id} is held by another pane"
                ) from exc
        else:
            try:
                result = await spawn_web_terminal(
                    manager=self._terminals,
                    runtime=source.runtime,
                    project_id=tab.project_id,
                    session_id=None,
                    rows=rows,
                    cols=cols,
                    cwd=source.cwd,
                    command=[_default_pane_shell()],
                    env=_identity_env(node, workspace, tab, pane),
                    # Bounds the host spawn, so a wedged host cannot hold the pane
                    # in flight (and every close of its workspace busy) forever.
                    timeout_seconds=PANE_SPAWN_TIMEOUT_SECONDS,
                    terminal_theme=terminal_theme,
                    lifetime=lifetime_for_role(pane.role),
                )
            except Exception as exc:
                await self._roll_back(pane.id)
                raise WorkspaceOpError("terminal_failed", f"Pane spawn raised: {exc}") from exc
            terminal_id = result.terminal_id
            if not result.success or terminal_id is None:
                await self._roll_back(pane.id)
                reason = ": ".join(part for part in (result.error, result.error_detail) if part)
                raise WorkspaceOpError("terminal_failed", f"Pane spawn failed: {reason}")
            try:
                bound = await self._db(
                    self._workspaces.set_pane_terminal,
                    pane.id,
                    terminal_id,
                    owns_terminal=True,
                )
            except Exception as exc:
                try:
                    await self._roll_back(pane.id)
                finally:
                    minted = await self._db(self._terminals.get, terminal_id)
                    if minted is not None:
                        await self._kill([minted])
                raise WorkspaceOpError("terminal_failed", f"Pane bind raised: {exc}") from exc
            minted = None if bound is not None else await self._db(self._terminals.get, terminal_id)
            if minted is not None:
                await self._kill([minted])
        if bound is None:
            raise WorkspaceOpError("not_found", f"Pane {pane.id} was removed before it was bound")
        return bound

    async def _roll_back(self, pane_id: str) -> None:
        """Delete an unbound pane and restore the layout of the tab now holding it.

        A concurrent move of the pane also reports not-found, so that is retried
        once; a pane still unbound afterwards is out of flight and the next sweep
        prunes it.
        """
        for _attempt in range(2):
            try:
                change = await self._db(self._workspaces.remove_pane, pane_id)
            except WorkspaceNotFoundError:
                continue
            except (PsycopgError, InvalidWorkspaceOpError) as exc:
                raise WorkspaceOpError(
                    "terminal_failed", f"Unbound pane {pane_id} could not be rolled back: {exc}"
                ) from exc
            home = (change.tabs or change.removed_tabs)[0].workspace_id
            await self._publish_removal(home, change)
            return

    def _closing(self, actor: str, panes: Iterable[WorkspacePane]) -> list[Terminal]:
        """Scope-check every terminal a close would kill; storage refuses in-flight panes."""
        doomed: list[Terminal] = []
        for pane in panes:
            if pane.terminal_id is None:
                continue
            terminal = self._terminals.get(pane.terminal_id)
            if terminal is not None and terminal.state in _KILLABLE_STATES:
                doomed.append(terminal)
        if doomed:
            scope = self._pane_access.scope(actor)
            for terminal in doomed:
                self._pane_access.require_admitted(scope, terminal)
        return doomed

    async def _kill(self, terminals: Iterable[Terminal]) -> None:
        """Kill terminals whose pane rows are already gone.

        A failed kill, or a refusal because the id is held in doubt, marks a live row
        orphaned: it stays listed and ``terminal_kill`` retries it, where a live row
        behind no pane would be unreachable. A pending row stays pending for its owner.
        """
        for terminal in terminals:
            try:
                await kill_terminal(self._terminals, self._registry, terminal)
            except Exception:
                logger.warning(
                    "Failed to kill pane terminal %s; marking the kill failed",
                    terminal.id,
                    exc_info=True,
                )
                await self._db(
                    self._terminals.mark_kill_failed,
                    terminal.id,
                    attempt_generation=terminal.attempt_generation,
                    attempt_started_at=terminal.attempt_started_at,
                )

    async def _pane_terminal(
        self, actor: str, pane: str, node: str | None
    ) -> tuple[WorkspacePane, Terminal]:
        """The pane and the in-scope terminal behind it."""
        scope = await self._db(self._pane_access.scope, actor)
        row = _pane_of(await self._enter(pane, node), pane)[1]
        terminal = (
            None
            if row.terminal_id is None
            else await self._db(self._terminals.get, row.terminal_id)
        )
        if terminal is None:
            if await self._db(self._workspaces.is_spawn_in_flight, row.id):
                raise WorkspaceOpError("busy", f"Pane {row.id} is still spawning its terminal")
            raise WorkspaceOpError("not_found", f"Pane {row.id} has no terminal")
        self._pane_access.require_admitted(scope, terminal)
        return row, terminal
