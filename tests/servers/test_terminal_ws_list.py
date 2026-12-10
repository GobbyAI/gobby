"""Terminal inventory is machine-wide, project-narrowed, and paged."""

from __future__ import annotations

import asyncio
import subprocess
import threading
import time
import uuid
from typing import Any
from unittest.mock import AsyncMock, MagicMock, patch

import pytest

from gobby.hub.caller_scope import bind_caller, reset_caller
from gobby.servers.browser_sessions import BrowserSession
from gobby.servers.websocket.server import WebSocketServer
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.projects import LocalProjectManager
from gobby.storage.terminals import TerminalManager, native_locator_key
from gobby.terminals.leases import TerminalLeaseRegistry
from gobby.utils.local_token import AgentApiTokenClaims
from tests.fixtures.isolated_checkout import patch_local_machine_id
from tests.servers.terminal_fakes import MockWebSocket
from tests.storage.test_terminals import LOCAL_MACHINE_ID, _create_pending
from tests.terminals.fakes import MachineOwnerRows

pytestmark = pytest.mark.unit

OWNER_USER_ID = "20000000-0000-4000-8000-000000000001"
OTHER_USER_ID = "20000000-0000-4000-8000-000000000002"


@pytest.fixture(autouse=True)
def _local_machine_identity(
    monkeypatch: pytest.MonkeyPatch,
    sample_project: dict[str, Any],
) -> None:
    patch_local_machine_id(monkeypatch, LOCAL_MACHINE_ID)


@pytest.fixture
def manager(temp_db: HubDatabase) -> TerminalManager:
    return TerminalManager(temp_db)


@pytest.fixture
def server(manager: TerminalManager) -> WebSocketServer:
    config = MagicMock()
    config.host = "localhost"
    config.port = 60888
    config.ping_interval = 30
    config.ping_timeout = 10
    config.max_message_size = 1024
    ws_server = WebSocketServer(config, MagicMock(), AsyncMock(return_value="test-user"))
    ws_server.lease_registry = TerminalLeaseRegistry()
    ws_server.terminal_manager = manager
    return ws_server


def seed_pane(manager: TerminalManager, project_id: str, pane_id: str, title: str) -> Any:
    pending = _create_pending(manager, project_id)
    live = manager.promote_to_live(
        pending.id,
        locator={"host_terminal_id": pane_id},
        locator_key=native_locator_key("list-epoch", pane_id),
        host_epoch="list-epoch",
        title=title,
    )
    assert live is not None
    return live


async def listed(server: WebSocketServer, request: dict[str, Any]) -> dict[str, Any]:
    ws = MockWebSocket()
    await server._handle_terminal_list(ws, {"type": "terminal_list", **request})
    return ws.last_message()


@pytest.mark.asyncio
async def test_list_without_a_project_is_machine_wide(
    server: WebSocketServer,
    manager: TerminalManager,
    sample_project: dict[str, Any],
    project_manager: LocalProjectManager,
) -> None:
    other = project_manager.create(name="other-project")
    here = seed_pane(manager, sample_project["id"], "%1", "75")
    elsewhere = seed_pane(manager, other.id, "%2", "100")
    page = await listed(server, {"request_id": "init"})

    assert page["type"] == "terminal_list"
    assert page["request_id"] == "init"
    assert page["next_cursor"] is None
    by_id = {item["terminal_id"]: item for item in page["items"]}
    assert set(by_id) == {here.id, elsewhere.id}
    assert by_id[here.id]["backend"] == "native"
    assert by_id[elsewhere.id]["backend"] == "native"
    assert "pane_command" not in by_id[here.id]


@pytest.mark.asyncio
async def test_list_with_a_project_keeps_that_project_and_unscoped_terminals(
    server: WebSocketServer,
    manager: TerminalManager,
    sample_project: dict[str, Any],
    project_manager: LocalProjectManager,
) -> None:
    other = project_manager.create(name="other-project")
    unscoped = project_manager.create(name="unscoped")
    mine = seed_pane(manager, sample_project["id"], "%1", "mine")
    seed_pane(manager, other.id, "%2", "theirs")
    shared = seed_pane(manager, unscoped.id, "%3", "shared")

    with patch("gobby.servers.websocket.terminal_ws.GLOBAL_PROJECT_ID", unscoped.id):
        page = await listed(server, {"request_id": "init", "project_id": sample_project["id"]})

    assert {item["terminal_id"] for item in page["items"]} == {mine.id, shared.id}


@pytest.mark.asyncio
@pytest.mark.parametrize("confined", [True, False])
async def test_confined_terminal_list_excludes_global_project(
    server: WebSocketServer,
    manager: TerminalManager,
    sample_project: dict[str, Any],
    project_manager: LocalProjectManager,
    confined: bool,
) -> None:
    unscoped = project_manager.create(name="unscoped")
    mine = seed_pane(manager, sample_project["id"], "%1", "mine")
    shared = seed_pane(manager, unscoped.id, "%2", "shared")
    socket = MockWebSocket()
    claims = AgentApiTokenClaims(
        "bound-session",
        sample_project["id"],
        LOCAL_MACHINE_ID,
        1,
        int(time.time()) + 3600,
        agent_run_id="run",
    )
    vars(socket)["browser_session"] = (
        BrowserSession(OWNER_USER_ID, claims, time.time() + 3600) if confined else None
    )
    with patch("gobby.servers.websocket.terminal_ws.GLOBAL_PROJECT_ID", unscoped.id):
        await server._handle_terminal_list(socket, {"project_id": sample_project["id"]})
    expected = {mine.id} if confined else {mine.id, shared.id}
    assert {item["terminal_id"] for item in socket.last_message()["items"]} == expected


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("confined", "own_project", "refused"),
    [(True, False, True), (True, True, False), (False, False, False)],
)
async def test_attach_reaches_only_a_terminal_the_caller_could_list(
    server: WebSocketServer,
    manager: TerminalManager,
    sample_project: dict[str, Any],
    project_manager: LocalProjectManager,
    confined: bool,
    own_project: bool,
    refused: bool,
) -> None:
    """A confined browser attaches only inside its project, as its list shows (D106)."""
    other = project_manager.create(name="other")
    row = seed_pane(manager, sample_project["id"] if own_project else other.id, "%1", "pane")
    socket = MockWebSocket()
    claims = AgentApiTokenClaims(
        "bound-session",
        sample_project["id"],
        LOCAL_MACHINE_ID,
        1,
        int(time.time()) + 3600,
        agent_run_id="run",
    )
    vars(socket)["browser_session"] = (
        BrowserSession(OWNER_USER_ID, claims, time.time() + 3600) if confined else None
    )
    registry = server._leases()
    with patch.object(registry, "attach", wraps=registry.attach) as attach:
        await server._handle_terminal_attach(
            socket, {"request_id": "r", "terminal_id": row.id, "frame_delivery": "proxy"}
        )
    if refused:
        attach.assert_not_called()
        reply = socket.last_message()
        assert reply["type"] == "terminal_attach_result"
        assert reply["success"] is False
        assert reply["code"] == "terminal_out_of_scope"
        assert reply["terminal_id"] == row.id
    else:
        attach.assert_called_once()


@pytest.mark.asyncio
async def test_list_pages_through_the_cursor_it_hands_out(
    server: WebSocketServer, manager: TerminalManager, sample_project: dict[str, Any]
) -> None:
    rows = [seed_pane(manager, sample_project["id"], f"%{n}", str(n)) for n in range(3)]

    first = await listed(server, {"request_id": "init", "limit": 2})
    assert [item["terminal_id"] for item in first["items"]] == [rows[0].id, rows[1].id]
    assert first["next_cursor"]
    second = await listed(
        server, {"request_id": "page", "limit": 2, "cursor": first["next_cursor"]}
    )
    assert [item["terminal_id"] for item in second["items"]] == [rows[2].id]
    assert second["next_cursor"] is None
    broken = await listed(server, {"request_id": "bad", "cursor": "not-a-cursor"})

    assert broken == {"type": "terminal_error", "code": "invalid_cursor", "request_id": "bad"}


@pytest.mark.asyncio
async def test_list_keeps_the_event_loop_free_while_the_database_answers(
    server: WebSocketServer, manager: TerminalManager, monkeypatch: pytest.MonkeyPatch
) -> None:
    """The page query runs off the loop, so a slow database delays this reply
    rather than every other connection's keystrokes (#22543)."""
    query_started = threading.Event()
    release_query = threading.Event()
    page_query = manager.list_page

    def list_page_once_released(*args: Any, **kwargs: Any) -> Any:
        query_started.set()
        release_query.wait(timeout=5)
        return page_query(*args, **kwargs)

    monkeypatch.setattr(manager, "list_page", list_page_once_released)
    reply = asyncio.create_task(listed(server, {"request_id": "init"}))
    assert await asyncio.to_thread(query_started.wait, 5), "the page query never ran"
    assert not reply.done(), "the page query held the event loop"
    release_query.set()
    page = await reply

    assert page["type"] == "terminal_list"
    assert page["items"] == []


async def test_list_without_a_terminal_manager_is_empty(server: WebSocketServer) -> None:
    server.terminal_manager = None
    page = await listed(server, {"request_id": uuid.uuid4().hex})
    assert (page["items"], page["next_cursor"]) == ([], None)


@pytest.mark.asyncio
async def test_list_states_filter_admits_orphaned_rows(
    server: WebSocketServer, manager: TerminalManager, sample_project: dict[str, Any]
) -> None:
    live = seed_pane(manager, sample_project["id"], "%1", "live")
    orphan = seed_pane(manager, sample_project["id"], "%2", "orphan")
    assert manager.mark_orphaned(orphan.id) is not None

    default = await listed(server, {"request_id": "default"})
    widened = await listed(server, {"request_id": "wide", "states": ["live", "orphaned"]})

    assert [item["terminal_id"] for item in default["items"]] == [live.id]
    assert {item["terminal_id"]: item["state"] for item in widened["items"]} == {
        live.id: "live",
        orphan.id: "orphaned",
    }
    assert all(item["updated_at"] for item in widened["items"])


@pytest.mark.asyncio
async def test_list_rejects_unknown_states(server: WebSocketServer) -> None:
    for states in (["live", "zombie"], [], "live", [7]):
        page = await listed(server, {"request_id": "bad", "states": states})
        assert page == {"type": "terminal_error", "code": "invalid_states", "request_id": "bad"}


@pytest.mark.asyncio
async def test_list_names_the_native_foreground_command(
    server: WebSocketServer,
    manager: TerminalManager,
    sample_project: dict[str, Any],
) -> None:
    pane = seed_pane(manager, sample_project["id"], "%1", "75")
    native = _create_pending(manager, sample_project["id"], backend="native")
    recorded = manager.record_process(
        native.id,
        {"host_terminal_id": "ht-9", "pgid": 4242, "start_time": 1.0, "shell": "zsh"},
        attempt_generation=native.attempt_generation,
        attempt_started_at=native.attempt_started_at,
    )
    assert recorded is not None
    promoted = manager.promote_to_live(
        native.id,
        locator={"host_terminal_id": "ht-9"},
        locator_key="native:epoch-1:ht-9",
        host_epoch="epoch-1",
    )
    assert promoted is not None
    table = "4242 5150 -zsh\n5150 5150 /usr/local/bin/nvim\n"
    ps = MagicMock(
        return_value=subprocess.CompletedProcess(args=["ps"], returncode=0, stdout=table, stderr="")
    )

    process = MagicMock()
    process.return_value.cwd.return_value = "/srv/app"
    process.return_value.exe.return_value = "/usr/local/bin/nvim"

    with (
        patch("gobby.terminals.foreground.spawn.run", ps),
        patch("gobby.terminals.foreground.psutil.Process", process),
    ):
        page = await listed(server, {"request_id": "commands"})

    by_id = {item["terminal_id"]: item for item in page["items"]}
    # Rows without live host metadata are listed without querying a terminal.
    assert by_id[pane.id]["command"] is None
    assert by_id[promoted.id]["command"] == "nvim"
    assert by_id[pane.id]["cwd"] is None
    assert by_id[promoted.id]["cwd"] == "/srv/app"
    # The foreground process names the command by its on-disk executable; the shell gives the cwd.
    assert [entry.args for entry in process.call_args_list] == [(5150,), (4242,)]


async def test_list_falls_back_to_the_spawn_shell_for_a_native_row(
    server: WebSocketServer,
    manager: TerminalManager,
    sample_project: dict[str, Any],
) -> None:
    native = _create_pending(manager, sample_project["id"], backend="native")
    recorded = manager.record_process(
        native.id,
        {"host_terminal_id": "ht-9", "pgid": 4242, "start_time": 1.0, "shell": "zsh"},
        attempt_generation=native.attempt_generation,
        attempt_started_at=native.attempt_started_at,
    )
    assert recorded is not None
    promoted = manager.promote_to_live(
        native.id,
        locator={"host_terminal_id": "ht-9"},
        locator_key="native:epoch-1:ht-9",
        host_epoch="epoch-1",
    )
    assert promoted is not None
    # The process table no longer lists the shell, so no live foreground resolves.
    ps = MagicMock(
        return_value=subprocess.CompletedProcess(
            args=["ps"], returncode=0, stdout="1 0 /sbin/launchd\n", stderr=""
        )
    )

    with (
        patch("gobby.terminals.foreground.subprocess.run", ps),
    ):
        page = await listed(server, {"request_id": "spawn-shell"})

    by_id = {item["terminal_id"]: item for item in page["items"]}
    assert by_id[promoted.id]["command"] == "zsh"


@pytest.mark.asyncio
async def test_terminal_list_exposes_backend(
    server: WebSocketServer,
    manager: TerminalManager,
    sample_project: dict[str, Any],
) -> None:
    first = seed_pane(manager, sample_project["id"], "host-3", "first-pane")
    native = _create_pending(manager, sample_project["id"], backend="native")
    promoted = manager.promote_to_live(
        native.id,
        locator={"host_terminal_id": "ht-3"},
        locator_key="native:epoch-1:ht-3",
        host_epoch="epoch-1",
    )
    assert promoted is not None
    stored = {row.id: row.backend for row in (first, promoted)}
    assert sorted(stored.values()) == ["native", "native"]

    page = await listed(server, {"request_id": "backends"})

    # Each terminal.list row names the backend its stored terminal row records.
    assert {item["terminal_id"]: item["backend"] for item in page["items"]} == stored


@pytest.mark.asyncio
async def test_non_owner_cannot_list_machine_holder_ids(
    server: WebSocketServer,
    manager: TerminalManager,
    sample_project: dict[str, Any],
) -> None:
    """Holder ids reach only the machine's owner; a non-owner gets no inventory at all."""
    held = seed_pane(manager, sample_project["id"], "%1", "held")
    owners = MachineOwnerRows({LOCAL_MACHINE_ID: OWNER_USER_ID})
    token = bind_caller(OWNER_USER_ID, owners)
    try:
        await server._leases().attach(
            held.id,
            attachment_id="holder-id",
            websocket=MockWebSocket(),
            terminal=held,
            viewer="web",
        )
        granted = await server._leases().take_control(held.id, "holder-id")
        assert granted.granted
        owner_page = await listed(server, {"request_id": "owner"})
    finally:
        reset_caller(token)
    by_id = {item["terminal_id"]: item for item in owner_page["items"]}
    assert by_id[held.id]["lease_holder"]["attachment_id"] == "holder-id"

    token = bind_caller(OTHER_USER_ID, owners)
    try:
        page = await listed(server, {"request_id": "other"})
    finally:
        reset_caller(token)
    assert page["items"] == []
    assert "holder-id" not in str(page)
