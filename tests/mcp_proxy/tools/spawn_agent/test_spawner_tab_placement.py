"""A spawned caller places a seat it may spawn into the tab holding its own pane, and nowhere else.

The admission is generic: the caller's installed definition must list the target among its
spawnable agents, and the caller's own live pane decides the one tab it may place into.
"""

from __future__ import annotations

import asyncio
import threading
import time
import uuid
from collections.abc import Callable, Iterator
from typing import Any
from unittest.mock import patch

import pytest

from gobby.agents.sandbox import SandboxConfig
from gobby.mcp_proxy.tools.spawn_agent._placement import PlacedLaunch, preflight_placement
from gobby.storage.definitions.agents import AgentDefinitionManager
from gobby.storage.session_models import Session
from gobby.storage.terminals import mint_terminal_id
from gobby.storage.workspaces import WorkspacePane
from gobby.terminals.workspace_agent_panes import AgentPlacementError
from tests.fixtures.agent_definitions import seat_definition_json, seed_seat
from tests.mcp_proxy.tools.spawn_agent import test_placement as spawn_placement
from tests.mcp_proxy.tools.spawn_agent.test_placement import placed as placed_fixture
from tests.terminals.test_workspace_agent_panes import LOCAL_MACHINE_ID

pytestmark = [pytest.mark.unit, pytest.mark.usefixtures("stub_srt_verifier")]
placed = placed_fixture

SPAWNER = "fixture-spawner"
TARGET = "fixture-worker"
OWN_TAB = "Spawner tab"


@pytest.fixture(autouse=True)
def _local_machine_identity(
    monkeypatch: pytest.MonkeyPatch, _mock_spawn_machine_id: None
) -> Iterator[None]:
    # Runs after the package conftest's stand-in spawn machine, so the local one wins.
    monkeypatch.setattr(
        "gobby.mcp_proxy.tools.spawn_agent._implementation.get_machine_id",
        lambda: LOCAL_MACHINE_ID,
    )
    with patch("gobby.utils.machine_id._cached_machine_id", LOCAL_MACHINE_ID):
        yield


def _spawned_caller(
    h: spawn_placement._Harness,
    definition: str,
    terminal_context: dict[str, Any] | None = None,
) -> Session:
    """A session spawned as ``definition``, with its running run bound to it."""
    caller_id = h.sessions.register_session(
        external_id=f"spawned-{uuid.uuid4()}",
        machine_id=LOCAL_MACHINE_ID,
        source="claude",
        project_id=h.project_id,
        parent_session_id=h.parent_id,
        agent_depth=1,
        terminal_context=terminal_context,
    )
    run = h.runs.create(
        parent_session_id=h.parent_id,
        provider="claude",
        prompt="Run the spawner.",
        agent_name=definition,
        child_session_id=caller_id,
    )
    started = h.runs.start(run.id)
    assert started is not None and started.status == "running"
    caller = h.sessions.update_terminal_pickup_metadata(caller_id, agent_run_id=run.id)
    assert caller is not None and caller.agent_run_id == run.id
    return caller


def _own_pane(h: spawn_placement._Harness, caller: Session, title: str) -> WorkspacePane:
    """A tab titled ``title`` whose pane holds the caller's own active terminal."""
    change = h.workspaces.create_tab(
        h.workspace.id, pane_id=str(uuid.uuid4()), project_id=h.project_id, title=title
    )
    terminal_id = mint_terminal_id()
    h.terminals.create_pending(
        terminal_id,
        h.project_id,
        "native",
        "gobby",
        terminal_id,
        machine_id=LOCAL_MACHINE_ID,
        session_id=caller.id,
    )
    pane = h.workspaces.set_pane_terminal(change.panes[0].id, terminal_id, owns_terminal=True)
    assert pane is not None
    return pane


def _split_into(h: spawn_placement._Harness, title: str) -> dict[str, Any]:
    return {
        "split": {
            "workspace": h.workspace.id,
            "tab_title": title,
            "axis": "right",
            "title": TARGET,
        }
    }


def _beside(pane_id: str) -> dict[str, Any]:
    return {"split": {"pane": pane_id, "axis": "right", "title": TARGET}}


async def _place(
    h: spawn_placement._Harness, caller: Session, placement: dict[str, Any]
) -> PlacedLaunch | dict[str, Any] | None:
    return await preflight_placement(
        placement,
        reserver=h.reserver,
        sandbox_config=SandboxConfig(enabled=True, backend="srt"),
        parent_session_id=caller.id,
        machine_id=LOCAL_MACHINE_ID,
        project_id=h.project_id,
        project_context_authoritative=True,
        session_manager=h.sessions,
        agent_name=TARGET,
    )


@pytest.mark.asyncio
async def test_spawned_caller_places_a_seat_it_may_spawn_into_its_own_tab(
    placed: spawn_placement._Harness,
) -> None:
    h = placed
    seed_seat(h.db, SPAWNER, spawnable_agents=[TARGET])
    caller = _spawned_caller(h, SPAWNER)
    own = _own_pane(h, caller, OWN_TAB)

    admitted = await _place(h, caller, _split_into(h, OWN_TAB))

    assert isinstance(admitted, PlacedLaunch), admitted
    assert admitted.resolved.tab_id == own.tab_id
    assert admitted.resolved.workspace_id == h.workspace.id
    assert h.events == []


@pytest.mark.asyncio
async def test_spawned_caller_cannot_place_into_another_seats_tab_or_a_new_tab(
    placed: spawn_placement._Harness,
) -> None:
    h = placed
    seed_seat(h.db, SPAWNER, spawnable_agents=[TARGET])
    caller = _spawned_caller(h, SPAWNER)
    _own_pane(h, caller, OWN_TAB)
    spawn_placement._held_seat(h, "Another seat", state="exited")
    panes = spawn_placement._panes(h)

    for placement in (
        _split_into(h, "Another seat"),
        {"tab": {"workspace": h.workspace.id, "title": "A new tab"}},
    ):
        refusal = await _place(h, caller, placement)
        assert isinstance(refusal, dict), (placement, refusal)
        assert refusal["placement_error"] == "forbidden", (placement, refusal)
    assert spawn_placement._panes(h) == panes
    assert h.events == []


@pytest.mark.asyncio
async def test_spawned_caller_cannot_place_into_a_foreign_tab_sharing_its_tab_title(
    placed: spawn_placement._Harness,
) -> None:
    """The tab identity decides, never the title: a same-titled foreign tab stays refused."""
    h = placed
    seed_seat(h.db, SPAWNER, spawnable_agents=[TARGET])
    caller = _spawned_caller(h, SPAWNER)
    own = _own_pane(h, caller, OWN_TAB)
    foreign = spawn_placement._held_seat(h, OWN_TAB, state="exited")
    assert foreign.tab_id != own.tab_id
    panes = spawn_placement._panes(h)

    refusal = await _place(h, caller, _beside(foreign.id))

    assert isinstance(refusal, dict), refusal
    assert refusal["placement_error"] == "forbidden", refusal
    assert spawn_placement._panes(h) == panes
    assert h.events == []


@pytest.mark.asyncio
async def test_reservation_refuses_once_the_callers_pane_has_left_the_tab(
    placed: spawn_placement._Harness,
) -> None:
    """The caller's pane is checked again under the reservation fence, not only at preflight."""
    h = placed
    seed_seat(h.db, SPAWNER, spawnable_agents=[TARGET])
    caller = _spawned_caller(h, SPAWNER)
    own = _own_pane(h, caller, OWN_TAB)
    admitted = await _place(h, caller, _beside(own.id))
    assert isinstance(admitted, PlacedLaunch), admitted
    assert own.terminal_id is not None
    h.terminals.fail_pending(own.terminal_id)
    panes = spawn_placement._panes(h)

    with pytest.raises(AgentPlacementError) as refused:
        await h.reserver.reserve(admitted.resolved, worktree_id=None)

    assert refused.value.code == "forbidden"
    assert spawn_placement._panes(h) == panes
    assert h.events == []


@pytest.mark.asyncio
async def test_reservation_refuses_once_the_spawners_definition_is_disabled(
    placed: spawn_placement._Harness,
) -> None:
    """The installed grant is read again under the reservation fence, not only at preflight."""
    h = placed
    seed_seat(h.db, SPAWNER, spawnable_agents=[TARGET])
    caller = _spawned_caller(h, SPAWNER)
    own = _own_pane(h, caller, OWN_TAB)
    admitted = await _place(h, caller, _beside(own.id))
    assert isinstance(admitted, PlacedLaunch), admitted
    definitions = AgentDefinitionManager(h.db)
    row = definitions.get_by_name(SPAWNER)
    assert row is not None
    definitions.update(row.id, enabled=False)
    panes = spawn_placement._panes(h)

    with pytest.raises(AgentPlacementError) as refused:
        await h.reserver.reserve(admitted.resolved, worktree_id=None)

    assert refused.value.code == "forbidden"
    assert spawn_placement._panes(h) == panes
    assert h.events == [] and h.launches == []


async def _reserve_while_held(
    h: spawn_placement._Harness, admitted: PlacedLaunch, write: Callable[[], object]
) -> tuple[bool, object]:
    """Reserve while ``write`` is applied but uncommitted, then commit it.

    Answers whether the reservation was blocked on a lock the held write owns, and still
    unfinished, when the write committed, and what the reservation returned or raised.
    """
    held, started, blocked, release = (threading.Event() for _ in range(4))

    def hold() -> None:
        # A separate thread keeps this transaction out of the reservation's context. The
        # holder watches for the wait on its own connection: the test pool has two, and the
        # holder and the reservation's insert take both.
        with h.db.transaction() as conn:
            write()
            held.set()
            if started.wait(5):
                deadline = time.monotonic() + 5
                while time.monotonic() < deadline and not release.is_set():
                    # pg_locks is read live on every statement, unlike pg_stat_activity.
                    row = conn.execute(
                        "SELECT count(*) AS waiting FROM pg_locks"
                        " WHERE NOT granted AND pg_backend_pid() = ANY(pg_blocking_pids(pid))"
                    ).fetchone()
                    if row is not None and int(row["waiting"]) > 0:
                        blocked.set()
                        break
                    time.sleep(0.05)
            assert release.wait(10), "Test did not release the held write"

    holder = asyncio.create_task(asyncio.to_thread(hold))
    reserve: asyncio.Task[Any] | None = None
    try:
        assert await asyncio.to_thread(held.wait, 5), "The held write did not apply"
        reserve = asyncio.create_task(h.reserver.reserve(admitted.resolved, worktree_id=None))
        started.set()
        waited = await asyncio.to_thread(blocked.wait, 6) and not reserve.done()
    finally:
        started.set()
        release.set()
        await holder
    assert reserve is not None
    outcomes: list[object] = await asyncio.gather(reserve, return_exceptions=True)
    return waited, outcomes[0]


@pytest.mark.asyncio
async def test_reservation_waits_out_a_concurrent_terminal_deactivation_and_refuses(
    placed: spawn_placement._Harness,
) -> None:
    """A deactivation in flight at the insert is serialized with the decision, never read past."""
    h = placed
    seed_seat(h.db, SPAWNER, spawnable_agents=[TARGET])
    caller = _spawned_caller(h, SPAWNER)
    own = _own_pane(h, caller, OWN_TAB)
    admitted = await _place(h, caller, _beside(own.id))
    assert isinstance(admitted, PlacedLaunch), admitted
    terminal_id = own.terminal_id
    assert terminal_id is not None
    panes = spawn_placement._panes(h)

    waited, outcome = await _reserve_while_held(
        h, admitted, lambda: h.terminals.fail_pending(terminal_id)
    )

    assert waited, f"The reservation read past an uncommitted deactivation: {outcome!r}"
    assert isinstance(outcome, AgentPlacementError), outcome
    assert outcome.code == "forbidden"
    assert spawn_placement._panes(h) == panes
    assert h.events == [] and h.launches == []


@pytest.mark.asyncio
async def test_reservation_waits_out_a_concurrent_shadowing_definition_and_refuses(
    placed: spawn_placement._Harness,
) -> None:
    """A project definition shadowing the global grant is serialized with the decision."""
    h = placed
    seed_seat(h.db, SPAWNER, spawnable_agents=[TARGET])
    caller = _spawned_caller(h, SPAWNER)
    own = _own_pane(h, caller, OWN_TAB)
    admitted = await _place(h, caller, _beside(own.id))
    assert isinstance(admitted, PlacedLaunch), admitted
    panes = spawn_placement._panes(h)

    waited, outcome = await _reserve_while_held(
        h,
        admitted,
        lambda: AgentDefinitionManager(h.db).create(
            name=SPAWNER,
            source="custom",
            project_id=h.project_id,
            definition_json=seat_definition_json(SPAWNER, spawnable_agents=[]),
        ),
    )

    assert waited, f"The reservation read past an uncommitted shadowing definition: {outcome!r}"
    assert isinstance(outcome, AgentPlacementError), outcome
    assert outcome.code == "forbidden"
    assert spawn_placement._panes(h) == panes
    assert h.events == [] and h.launches == []


@pytest.mark.asyncio
async def test_a_terminal_context_hint_alone_grants_no_tab(
    placed: spawn_placement._Harness,
) -> None:
    """Only a terminal bound to the caller proves its pane; a self-reported pane ref does not."""
    h = placed
    seed_seat(h.db, SPAWNER, spawnable_agents=[TARGET])
    hinted = spawn_placement._held_seat(h, OWN_TAB, state="pending")
    caller = _spawned_caller(h, SPAWNER, terminal_context={"gobby_pane_ref": hinted.id})
    panes = spawn_placement._panes(h)

    refusal = await _place(h, caller, _beside(hinted.id))

    assert isinstance(refusal, dict), refusal
    assert refusal["placement_error"] == "forbidden", refusal
    assert spawn_placement._panes(h) == panes
    assert h.events == []


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("spawnable", "has_pane"),
    [
        pytest.param(["fixture-other"], True, id="target-not-spawnable"),
        pytest.param([TARGET], False, id="caller-has-no-pane"),
    ],
)
async def test_spawned_caller_without_both_grant_and_pane_places_nothing(
    placed: spawn_placement._Harness, spawnable: list[str], has_pane: bool
) -> None:
    h = placed
    seed_seat(h.db, SPAWNER, spawnable_agents=spawnable)
    caller = _spawned_caller(h, SPAWNER)
    if has_pane:
        _own_pane(h, caller, OWN_TAB)
    else:
        spawn_placement._held_seat(h, OWN_TAB, state="exited")
    panes = spawn_placement._panes(h)

    refusal = await _place(h, caller, _split_into(h, OWN_TAB))

    assert isinstance(refusal, dict), refusal
    assert refusal["placement_error"] == "forbidden", refusal
    assert spawn_placement._panes(h) == panes
    assert h.events == []
