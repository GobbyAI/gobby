"""Placement lifecycle for agent panes: preflight, reserve, bind, settle and release."""

from __future__ import annotations

import asyncio
import logging
from collections.abc import Awaitable, Callable, Iterable, Iterator, Mapping
from contextlib import contextmanager, suppress
from dataclasses import dataclass
from typing import Literal

from psycopg.errors import DeadlockDetected, LockNotAvailable, UniqueViolation

from gobby.storage.hub.protocol import Transaction
from gobby.storage.sessions import SessionManager
from gobby.storage.terminals import TerminalManager
from gobby.storage.workspace_layout import MIN_PANE_ROWS, layout_pane_ids
from gobby.storage.workspaces import (
    LayoutChange,
    WorkspaceBusyError,
    WorkspaceManager,
    WorkspacePane,
    WorkspaceTab,
    WorkspaceTarget,
    _lock_tabs,
    mint_pane_id,
)
from gobby.terminals.actor_scope import ActorScopeError, resolve_actor_scope
from gobby.terminals.runtime import TerminalRuntimeRegistry
from gobby.terminals.termination import kill_terminal
from gobby.terminals.workspace_contract import (
    WorkspaceEvent,
    WorkspaceEventKind,
    WorkspaceOpError,
    _pane_of,
    _require_local,
    _workspace_of,
    storage_errors,
)

AgentPlacementErrorCode = Literal[
    "invalid_ref",
    "not_found",
    "forbidden",
    "invalid_op",
    "busy",
    "invalid_placement",
    "sandbox_required",
    "timeout",
]
# Answers the tab holding a spawned caller's own pane, or None. Given the insert's
# transaction, it locks the rows it decides from there, so its answer holds to commit.
SpawnerAdmission = Callable[[Transaction | None], str | None]

logger = logging.getLogger(__name__)
# Bound on each placement wait (preflight, workspace lock, row lock) when a spawn sets no timeout.
PLACEMENT_WAIT_SECONDS = 30.0
# PostgreSQL's largest timeout setting (signed 32-bit milliseconds).
_MAX_TIMEOUT_MS = 2**31 - 1

# Placement's split directions, mapped to the layout's storage axis.
_SPLIT_AXES = {"right": "horizontal", "down": "vertical", "balanced": "balanced"}
_PLACEMENT_FIELDS = {
    "tab": frozenset({"workspace", "title"}),
    "split": frozenset({"pane", "axis", "title"}),
}
_TITLED_SPLIT_FIELDS = frozenset({"workspace", "tab_title", "axis", "title"})
# Terminal states release kills; an orphaned row is left for its reaper.
_KILL_STATES = frozenset({"pending", "live"})
_SHARED_CODES: dict[str, AgentPlacementErrorCode] = {
    "invalid_ref": "invalid_ref",
    "not_found": "not_found",
    "forbidden": "forbidden",
    "invalid_op": "invalid_op",
    "busy": "busy",
}


class AgentPlacementError(Exception):
    """A placement refusal; ``code`` is the reply's machine-readable reason."""

    def __init__(self, code: AgentPlacementErrorCode, message: str | None = None) -> None:
        super().__init__(message or code)
        self.code: AgentPlacementErrorCode = code


@contextmanager
def _placement_errors() -> Iterator[None]:
    """Translate workspace op and storage failures into placement refusals."""
    try:
        with storage_errors():
            try:
                yield
            except WorkspaceBusyError as exc:
                raise WorkspaceOpError("busy", str(exc)) from exc
    except WorkspaceOpError as exc:
        raise AgentPlacementError(_SHARED_CODES.get(exc.code, "invalid_op"), str(exc)) from exc


def _invalid(message: str) -> AgentPlacementError:
    return AgentPlacementError("invalid_placement", message)


def _timed_out(message: str) -> AgentPlacementError:
    logger.warning("Placed spawn refused: %s", message)
    return AgentPlacementError("timeout", message)


@dataclass(frozen=True)
class AgentPlacement:
    """A validated ``placement`` input: a new tab, or a split beside a pane.

    A split names its pane by ``ref``, or, with ``tab_title``, splits beside the
    last pane, in reading order, of the one tab with that title in workspace ``ref``.
    """

    kind: Literal["tab", "split"]
    ref: str
    title: str
    axis: str | None = None
    columns: int = 80
    rows: int | None = None
    tab_title: str | None = None

    @classmethod
    def parse(cls, raw: object) -> AgentPlacement:
        """Validate ``{"tab": {workspace, title}}`` or ``{"split": {pane, axis, title}}``.

        A split may name ``workspace`` plus ``tab_title`` in place of ``pane``.
        """
        if not isinstance(raw, Mapping) or len(raw) != 1:
            raise _invalid("placement must be an object with exactly one of 'tab' or 'split'")
        [(kind, body)] = raw.items()
        fields = _PLACEMENT_FIELDS.get(kind) if isinstance(kind, str) else None
        if fields is None:
            raise _invalid(f"placement kind must be 'tab' or 'split', got {kind!r}")
        titled = kind == "split" and isinstance(body, Mapping) and "tab_title" in body
        if titled:
            fields = _TITLED_SPLIT_FIELDS
        allowed = fields | {"columns", "rows"} if kind == "split" else fields
        if not isinstance(body, Mapping) or not fields <= set(body) <= allowed:
            raise _invalid(f"placement.{kind} must have exactly the fields {sorted(fields)}")
        title, ref = body["title"], body["pane" if "pane" in fields else "workspace"]
        if not isinstance(title, str) or not title.strip():
            raise _invalid(f"placement.{kind}.title must be a non-blank string")
        if not isinstance(ref, str) or not ref.strip():
            raise _invalid(f"placement.{kind} must name its target")
        tab_title = body.get("tab_title")
        if titled and (not isinstance(tab_title, str) or not tab_title.strip()):
            raise _invalid("placement.split.tab_title must be a non-blank string")
        if kind == "tab":
            return cls(kind="tab", ref=ref, title=title)
        axis = body["axis"]
        stored = _SPLIT_AXES.get(axis) if isinstance(axis, str) else None
        if stored is None:
            raise _invalid(f"placement.split.axis must be one of {sorted(_SPLIT_AXES)}")
        columns = body.get("columns", 80)
        if (
            not isinstance(columns, int)
            or isinstance(columns, bool)
            or columns < 80
            or ("columns" in body and stored != "balanced")
        ):
            raise _invalid("placement.split.columns requires balanced axis and at least 80 columns")
        rows = body.get("rows")
        if stored == "balanced":
            if not isinstance(rows, int) or isinstance(rows, bool) or rows < MIN_PANE_ROWS:
                raise _invalid(
                    f"Balanced placement requires viewport rows (at least {MIN_PANE_ROWS})"
                )
        elif "rows" in body:
            raise _invalid("placement.split.rows requires balanced axis")
        return cls(
            kind="split",
            ref=ref,
            title=title,
            axis=stored,
            columns=columns,
            rows=rows,
            tab_title=tab_title,
        )


@dataclass(frozen=True)
class ResolvedPlacement:
    """A preflighted placement, with the rows it resolved as read."""

    placement: AgentPlacement
    workspace_id: str
    project_id: str
    node_ref: int
    workspace_ref: int
    beside_pane_id: str | None = None
    tab_id: str | None = None
    # Set when an autonomous caller was admitted through its own pane's tab. The insert
    # asks it again under the tab lock, so a stale preflight never places the seat.
    spawner_admission: SpawnerAdmission | None = None


@dataclass(frozen=True)
class ReservedPane:
    """An inserted, in-flight agent pane awaiting its terminal."""

    pane_id: str
    tab_id: str
    workspace_id: str
    pane_ref: str
    tab_ref: str
    kind: Literal["tab", "split"]
    tab: WorkspaceTab


class AgentPaneReserver:
    """Owns the per-workspace insert locks for placed agent panes.

    Seats are told apart by ``project#session_ref``; a pane title never refuses a
    placement.
    """

    def __init__(
        self,
        *,
        workspaces: WorkspaceManager,
        terminals: TerminalManager,
        registry: TerminalRuntimeRegistry,
        sessions: SessionManager,
        publish: Callable[[WorkspaceEvent], Awaitable[object]],
        live_host_epoch: Callable[[], str | None] | None = None,
    ) -> None:
        self._workspaces = workspaces
        self._terminals = terminals
        self._registry = registry
        self._sessions = sessions
        self._publish = publish
        self._live_host_epoch = live_host_epoch
        self._locks: dict[str, asyncio.Lock] = {}

    @property
    def workspaces(self) -> WorkspaceManager:
        """The workspace store placements resolve against, for re-placing a resumed seat."""
        return self._workspaces

    def live_host_epoch(self) -> str | None:
        """The running terminal host's epoch, or None while it has not connected."""
        return self._live_host_epoch() if self._live_host_epoch is not None else None

    async def preflight(
        self,
        actor: str,
        project_id: str,
        placement: AgentPlacement,
        *,
        own_seat_resume: bool = False,
        spawner_admission: SpawnerAdmission | None = None,
    ) -> ResolvedPlacement:
        """Resolve and authorize ``placement`` read-only.

        ``own_seat_resume`` admits an autonomous caller only for its own team's seat resume.
        ``spawner_admission`` answers the tab holding an autonomous caller's own pane when
        it may spawn the seat, or None; such a seat is admitted only beside a pane of that
        tab, and the insert asks again under the tab lock.
        """
        return await asyncio.to_thread(
            self._preflight, actor, project_id, placement, own_seat_resume, spawner_admission
        )

    def _preflight(
        self,
        actor: str,
        project_id: str,
        placement: AgentPlacement,
        own_seat_resume: bool,
        spawner_admission: SpawnerAdmission | None,
    ) -> ResolvedPlacement:
        with _placement_errors():
            target = self._workspaces.resolve_reference(placement.ref)
            spawner_tab_id = spawner_admission(None) if spawner_admission is not None else None
            allow_autonomous = own_seat_resume or spawner_tab_id is not None
            try:
                scope = resolve_actor_scope(
                    self._sessions, actor, allow_autonomous=allow_autonomous
                )
            except ActorScopeError as exc:
                raise AgentPlacementError("forbidden", str(exc)) from exc
            if not scope.admits(project_id=project_id):
                raise AgentPlacementError("forbidden", f"Project {project_id} is out of scope")
            _require_local(target.node)
            beside_pane_id = tab_id = None
            if placement.kind == "tab":
                if spawner_tab_id is not None:
                    raise AgentPlacementError(
                        "forbidden", "A spawned caller places a seat only beside its own pane"
                    )
                workspace = _workspace_of(target, placement.ref)
            else:
                tab, beside = (
                    _pane_of(target, placement.ref)
                    if placement.tab_title is None
                    else self._titled_tab_last_pane(target, placement.ref, placement.tab_title)
                )
                if tab.project_id != project_id:
                    raise AgentPlacementError(
                        "forbidden", f"Pane {beside.id} belongs to another project"
                    )
                if spawner_tab_id is not None and tab.id != spawner_tab_id:
                    raise AgentPlacementError(
                        "forbidden",
                        f"A spawned caller places a seat only in tab {spawner_tab_id}, "
                        f"which holds its own pane, not in tab {tab.id}",
                    )
                workspace, beside_pane_id, tab_id = target.workspace, beside.id, tab.id
            if target.node.ref is None:
                raise AgentPlacementError("invalid_op", f"Node {target.node.id} has no ref")
        return ResolvedPlacement(
            placement=placement,
            workspace_id=workspace.id,
            project_id=project_id,
            node_ref=target.node.ref,
            workspace_ref=workspace.ref,
            beside_pane_id=beside_pane_id,
            tab_id=tab_id,
            spawner_admission=spawner_admission if spawner_tab_id is not None else None,
        )

    def _titled_tab_last_pane(
        self, target: WorkspaceTarget, reference: str, tab_title: str
    ) -> tuple[WorkspaceTab, WorkspacePane]:
        """Resolve the last pane, in reading order, of the one tab titled ``tab_title``.

        Placed agent panes never take focus, so focus never picks the split target.
        """
        workspace = _workspace_of(target, reference)
        tabs = [tab for tab in self._workspaces.list_tabs(workspace.id) if tab.title == tab_title]
        if len(tabs) != 1:
            raise WorkspaceOpError(
                "invalid_ref",
                f"Workspace {reference!r} needs exactly one tab titled {tab_title!r}; "
                f"{len(tabs)} tabs have that title",
            )
        last = layout_pane_ids(tabs[0].layout)[-1]
        return _pane_of(self._workspaces.resolve_reference(last), last)

    async def reserve(
        self,
        resolved: ResolvedPlacement,
        *,
        worktree_id: str | None,
        timeout: float = PLACEMENT_WAIT_SECONDS,
    ) -> ReservedPane:
        """Insert the unbound pane under the workspace lock; compensate on any failure.

        ``timeout`` bounds the wait for the workspace lock and each row-lock wait in the
        insert (see ``_insert``). The insert's own work is never cut short.
        """
        lock = self._locks.setdefault(resolved.workspace_id, asyncio.Lock())
        try:
            async with asyncio.timeout(timeout):
                await lock.acquire()
        except TimeoutError as exc:
            raise _timed_out(
                f"Placed spawn timed out after {timeout:g}s waiting for workspace "
                f"{resolved.workspace_id}"
            ) from exc
        try:
            pane_id = mint_pane_id()
            self._workspaces.mark_spawn_in_flight(pane_id)
            # asyncio.wait leaves the insert running when reserve is cancelled, like
            # shield, without shield's loop-handler report of a later insert failure.
            insert = asyncio.ensure_future(
                asyncio.to_thread(self._insert, resolved, pane_id, worktree_id, timeout)
            )
            with _placement_errors():
                try:
                    await asyncio.wait([insert])
                    tab, pane = insert.result()
                except BaseException as exc:
                    interrupted = await self._compensate(insert, pane_id, timeout)
                    if interrupted and not isinstance(exc, asyncio.CancelledError):
                        raise asyncio.CancelledError from exc
                    raise
        finally:
            lock.release()
        return ReservedPane(
            pane_id=pane.id,
            tab_id=tab.id,
            workspace_id=resolved.workspace_id,
            pane_ref=f"{resolved.node_ref}:{resolved.workspace_ref}:{tab.ref}:{pane.ref}",
            tab_ref=f"{resolved.node_ref}:{resolved.workspace_ref}:{tab.ref}",
            kind=resolved.placement.kind,
            tab=tab,
        )

    def _insert(
        self,
        resolved: ResolvedPlacement,
        pane_id: str,
        worktree_id: str | None,
        timeout: float,
    ) -> tuple[WorkspaceTab, WorkspacePane]:
        """Write the layout; a row lock held past ``timeout`` fails the write, not parks it."""
        return self._insert_layout(resolved, pane_id, worktree_id, timeout)

    @contextmanager
    def _bounded(self, timeout: float) -> Iterator[None]:
        """Run one placement write in its own transaction, under a row-lock timeout.

        Each write keeps its own commit, as an unbounded insert does: a failed rename never
        rolls back the pane row that the add already committed. A row lock held past
        ``timeout`` fails the write as a logged timeout instead of parking the placement.
        """
        try:
            # Only row-lock waits are bounded; the statement cap is PostgreSQL's largest
            # setting, so the write's own work is never cut short.
            with self._workspaces.db.bounded_transaction(
                statement_timeout_ms=_MAX_TIMEOUT_MS,
                lock_timeout_ms=max(1, round(timeout * 1000)),
            ):
                yield
        except LockNotAvailable as exc:
            raise _timed_out(
                f"Placed spawn timed out after {timeout:g}s waiting for a workspace row lock"
            ) from exc
        except DeadlockDetected as exc:
            raise AgentPlacementError(
                "busy", "Placed spawn lost a lock-order race with a concurrent write"
            ) from exc

    def _insert_layout(
        self,
        resolved: ResolvedPlacement,
        pane_id: str,
        worktree_id: str | None,
        timeout: float,
    ) -> tuple[WorkspaceTab, WorkspacePane]:
        placement = resolved.placement
        if placement.kind == "tab":
            with self._bounded(timeout):
                change = self._workspaces.create_tab(
                    resolved.workspace_id,
                    pane_id=pane_id,
                    project_id=resolved.project_id,
                    worktree_id=worktree_id,
                    title=placement.title,
                )
            return change.tabs[0], change.panes[0]
        if resolved.beside_pane_id is None or placement.axis is None:
            raise _invalid("a split placement needs its preflighted pane and axis")
        with self._bounded(timeout), self._workspaces.db.transaction() as conn:
            beside = resolved.beside_pane_id
            if placement.tab_title is not None and resolved.tab_id is not None:
                # The selected seat can end while provider preparation runs. Keep the
                # authorized tab locked while selecting its surviving split target.
                tab = _lock_tabs(conn, resolved.tab_id)[resolved.tab_id]
                if (
                    tab.workspace_id != resolved.workspace_id
                    or tab.project_id != resolved.project_id
                    or tab.title != placement.tab_title
                ):
                    raise AgentPlacementError("not_found", "Placement tab changed after preflight")
                target = self._workspaces.resolve_reference(resolved.workspace_id)
                _, pane = self._titled_tab_last_pane(
                    target, resolved.workspace_id, placement.tab_title
                )
                beside = pane.id
            if resolved.spawner_admission is not None:
                # Ask the spawner's admission again with its tab locked, in this transaction:
                # it locks the grant and binding rows it reads, so the grant and the caller's
                # own pane both still name the preflighted tab when the pane commits.
                if resolved.tab_id is None:
                    raise _invalid("a spawner's split placement needs its preflighted tab")
                if placement.tab_title is None:
                    _lock_tabs(conn, resolved.tab_id)
                if resolved.spawner_admission(conn) != resolved.tab_id:
                    raise AgentPlacementError(
                        "forbidden", "The spawner's admission no longer names this tab"
                    )
            change = self._workspaces.add_pane(
                pane_id,
                beside=beside,
                axis="vertical" if placement.axis == "balanced" else placement.axis,
                balance_columns=placement.columns if placement.axis == "balanced" else None,
                balance_rows=placement.rows,
                expected_workspace_id=resolved.workspace_id,
                expected_tab_id=resolved.tab_id,
                expected_project_id=resolved.project_id,
            )
        with self._bounded(timeout):
            pane = self._workspaces.rename_pane(pane_id, placement.title)
        return change.tabs[0], pane

    async def _compensate(
        self,
        insert: asyncio.Future[tuple[WorkspaceTab, WorkspacePane]],
        pane_id: str,
        timeout: float,
    ) -> bool:
        """Roll back to completion through any cancellation; True if one arrived."""
        cleanup = asyncio.ensure_future(self._abandon(insert, pane_id, timeout))
        interrupted = False
        while not cleanup.done():
            try:
                await asyncio.wait([cleanup])
            except asyncio.CancelledError:
                interrupted = True
        cleanup.result()
        return interrupted

    async def _abandon(
        self,
        insert: asyncio.Future[tuple[WorkspaceTab, WorkspacePane]],
        pane_id: str,
        timeout: float,
    ) -> None:
        """Wait for the insert to settle so no commit lands after the rollback."""
        try:
            await asyncio.wait([insert])
            if not insert.cancelled():
                # Retrieve a late insert failure so the loop never reports it as
                # unhandled; the rollback below is its whole handling.
                insert.exception()
            await self._remove(pane_id, timeout)
        finally:
            self._workspaces.clear_spawn_in_flight(pane_id)

    async def bind(
        self,
        reserved: ReservedPane,
        terminal_id: str,
        *,
        timeout: float = PLACEMENT_WAIT_SECONDS,
    ) -> WorkspacePane:
        """Bind the launch terminal and announce the pane; the in-flight mark stays."""
        try:
            pane = await asyncio.to_thread(
                self._set_terminal, reserved.pane_id, terminal_id, timeout
            )
        except UniqueViolation as exc:
            raise AgentPlacementError(
                "busy", f"Terminal {terminal_id} is held by another pane"
            ) from exc
        if pane is None:
            raise AgentPlacementError("not_found", f"Pane {reserved.pane_id} was removed")
        kind: WorkspaceEventKind = "tab.created" if reserved.kind == "tab" else "pane.added"
        await self._emit(kind, reserved.workspace_id, tabs=(reserved.tab,), panes=(pane,))
        return pane

    async def release(
        self,
        reserved: ReservedPane,
        *,
        terminal_id: str | None,
        timeout: float = PLACEMENT_WAIT_SECONDS,
    ) -> None:
        """Kill an active launch terminal, then remove the pane; never raises.

        A terminal whose kill failed, or that is orphaned, keeps the pane bound until
        the terminal settles.
        """
        try:
            if terminal_id is not None and await self._still_held(terminal_id):
                await self._keep(reserved.pane_id, terminal_id, timeout)
            else:
                await self._remove(reserved.pane_id, timeout)
        finally:
            self.settle(reserved)

    async def _still_held(self, terminal_id: str) -> bool:
        """Kill the launch terminal when active; True when it may still be running."""
        try:
            terminal = await asyncio.to_thread(self._terminals.get, terminal_id)
        except Exception:
            # An unreadable terminal may still be running: keep its pane.
            return True
        if terminal is None or terminal.state == "exited":
            return False
        if terminal.state not in _KILL_STATES:
            return True
        try:
            await kill_terminal(self._terminals, self._registry, terminal)
        except Exception:
            # Best effort: the pane is kept whether or not the mark lands.
            with suppress(Exception):
                await asyncio.to_thread(
                    self._terminals.mark_kill_failed,
                    terminal.id,
                    attempt_generation=terminal.attempt_generation,
                    attempt_started_at=terminal.attempt_started_at,
                )
            return True
        return False

    async def _keep(self, pane_id: str, terminal_id: str, timeout: float) -> None:
        """Bind the pane to its terminal; an unbound pane is residue the sweep prunes."""
        with suppress(Exception):
            await asyncio.to_thread(self._set_terminal, pane_id, terminal_id, timeout)

    def _set_terminal(self, pane_id: str, terminal_id: str, timeout: float) -> WorkspacePane | None:
        with self._bounded(timeout):
            return self._workspaces.set_pane_terminal(pane_id, terminal_id, owns_terminal=True)

    async def _remove(self, pane_id: str, timeout: float) -> None:
        """Remove an unbound pane under the row-lock bound; a failure leaves residue to sweep."""
        try:
            change = await asyncio.to_thread(self._remove_pane, pane_id, timeout)
        except Exception:
            return
        await self._publish_removal(change)

    def _remove_pane(self, pane_id: str, timeout: float) -> LayoutChange:
        with self._bounded(timeout):
            return self._workspaces.remove_pane(pane_id)

    async def close_empty_tab(
        self, tab_id: str, *, timeout: float = PLACEMENT_WAIT_SECONDS
    ) -> None:
        """Close a tab a resumed seat replaces. A tab already gone counts as replaced."""
        try:
            with _placement_errors():
                change = await asyncio.to_thread(self._close_tab, tab_id, timeout)
        except AgentPlacementError as exc:
            # not_found also covers a tab rehomed mid-close, whose row remains: only absence replaces.
            if exc.code == "not_found" and not await self._tab_remains(tab_id):
                return
            raise
        await self._publish_removal(change)

    def _close_tab(self, tab_id: str, timeout: float) -> LayoutChange:
        with self._bounded(timeout):
            return self._workspaces.close_tab(tab_id, expected_panes={})

    async def _tab_remains(self, tab_id: str) -> bool:
        """Whether the tab row still exists, in whatever workspace it now holds."""
        try:
            with _placement_errors():
                await asyncio.to_thread(self._workspaces.resolve_reference, tab_id)
        except AgentPlacementError as exc:
            if exc.code == "not_found":
                return False
            raise
        return True

    async def _publish_removal(self, change: LayoutChange) -> None:
        """Publish a committed removal; the row is already gone, so a failed publish is dropped."""
        with suppress(Exception):
            workspace_id = (change.tabs or change.removed_tabs)[0].workspace_id
            if change.removed_panes:
                await self._emit(
                    "pane.removed", workspace_id, tabs=change.tabs, panes=change.removed_panes
                )
            if change.removed_tabs:
                await self._emit("tab.removed", workspace_id, tabs=change.removed_tabs)

    async def _emit(
        self,
        kind: WorkspaceEventKind,
        workspace_id: str,
        *,
        tabs: Iterable[WorkspaceTab] = (),
        panes: Iterable[WorkspacePane] = (),
    ) -> None:
        await self._publish(
            WorkspaceEvent(
                kind=kind,
                workspace_id=workspace_id,
                workspace=None,
                tabs=[tab.to_dict() for tab in tabs],
                panes=[pane.to_dict() for pane in panes],
            )
        )

    def settle(self, reserved: ReservedPane) -> None:
        """Clear the pane's in-flight mark."""
        self._workspaces.clear_spawn_in_flight(reserved.pane_id)
