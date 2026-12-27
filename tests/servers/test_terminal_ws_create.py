"""Acceptance 2.5.11: web terminal_create uses the row-owning spawn primitive."""

from __future__ import annotations

import json
import threading
import uuid
from pathlib import Path
from types import SimpleNamespace
from typing import Any, cast
from unittest.mock import AsyncMock, MagicMock

import pytest

from gobby.servers.websocket.server import WebSocketServer
from gobby.servers.websocket.terminal_ws_create import TerminalCreateMixin
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.projects import GLOBAL_PROJECT_ID
from gobby.terminals.leases import TerminalLeaseRegistry
from gobby.terminals.runtime import TerminalRuntime
from gobby.terminals.web_spawn import WebSpawnResult, spawn_web_terminal
from tests.servers.terminal_fakes import MockWebSocket
from tests.servers.test_terminal_ws_golden import TERMINAL_ID as GOLDEN_TERMINAL_ID
from tests.servers.test_terminal_ws_golden import _server as _golden_server
from tests.storage.test_terminals import LOCAL_MACHINE_ID, _create_pending, _manager

pytestmark = pytest.mark.unit


@pytest.mark.asyncio
async def test_web_create_uses_row_owning_primitive(
    temp_db: HubDatabase, sample_project: dict[str, Any], monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr("gobby.utils.machine_id._cached_machine_id", LOCAL_MACHINE_ID)
    manager = _manager(temp_db)
    runtime = MagicMock()
    runtime.backend = "native"
    # A healthy host: spawn_refusal names no fail-closed reason.
    runtime.spawn_refusal = AsyncMock(return_value=None)
    runtime.reserve_observer = AsyncMock(
        return_value={"reservation_id": "rsv-1", "reserve_key": "reserve-1"}
    )
    runtime.prepare_spawn = AsyncMock(
        return_value=MagicMock(
            stored_locator={"host_terminal_id": "ht-1"},
            locator_key="native:epoch-1:ht-1",
            locator=MagicMock(frame_host_epoch="epoch-1"),
            host_terminal_id="ht-1",
            process=None,
            rows=24,
            cols=80,
            acknowledge_persist=MagicMock(),
        )
    )
    runtime.bind_observer = AsyncMock()
    runtime.commit_spawn = AsyncMock(
        return_value=MagicMock(locator=MagicMock(frame_host_epoch="epoch-1"))
    )
    runtime.terminate = AsyncMock()
    result = await spawn_web_terminal(
        manager=manager,
        runtime=runtime,
        project_id=sample_project["id"],
        session_id=None,
        rows=24,
        cols=80,
        cwd="/tmp",
        command=["zsh"],
    )
    assert result.success is True
    assert result.terminal_id is not None
    row = manager.get(result.terminal_id)
    assert row is not None
    assert row.ownership == "gobby"
    assert row.state == "live"
    assert row.backend == "native"
    assert (row.process or {}).get("host_terminal_id") == "ht-1"
    runtime.reserve_observer.assert_awaited_once()
    runtime.bind_observer.assert_awaited_once()
    listing = manager.list_by_project(sample_project["id"])
    assert row.id in {item.id for item in listing}

    runtime.prepare_spawn = AsyncMock(side_effect=Exception("backend boom"))
    failed = await spawn_web_terminal(
        manager=manager,
        runtime=runtime,
        project_id=sample_project["id"],
        session_id=None,
        rows=24,
        cols=80,
        cwd="/tmp",
        command=["zsh"],
    )
    assert failed.success is False
    assert failed.terminal_id is not None
    failed_row = manager.get(failed.terminal_id)
    assert failed_row is not None
    assert failed_row.state == "exited"


@pytest.mark.asyncio
async def test_native_create_saturates_then_expires(
    temp_db: HubDatabase, sample_project: dict[str, Any], monkeypatch: pytest.MonkeyPatch
) -> None:
    import ast
    from pathlib import Path
    from uuid import UUID

    from gobby.terminals.host_client import HostCommandError
    from gobby.terminals.runtime import PreparedSpawn, TerminalHandle, TerminalSpawnRequest

    monkeypatch.setattr("gobby.utils.machine_id._cached_machine_id", LOCAL_MACHINE_ID)
    manager = _manager(temp_db)
    prepares: list[str] = []
    entitlements = 0
    ceiling = 4

    class SaturatingRuntime:
        backend = "native"

        async def reserve_observer(self, terminal_id: UUID) -> dict[str, str]:
            nonlocal entitlements
            if entitlements >= ceiling:
                raise HostCommandError("capacity")
            entitlements += 1
            return {
                "reservation_id": f"rsv-{terminal_id}",
                "reserve_key": str(terminal_id),
            }

        async def prepare_spawn(self, request: TerminalSpawnRequest) -> PreparedSpawn:
            prepares.append(str(request.terminal_id))
            prepared = MagicMock()
            prepared.stored_locator = {"host_terminal_id": f"ht-{request.terminal_id}"}
            prepared.locator_key = f"native:epoch:ht-{request.terminal_id}"
            prepared.process = None
            prepared.host_terminal_id = f"ht-{request.terminal_id}"
            prepared.rows = request.rows
            prepared.cols = request.cols
            prepared.acknowledge_persist = MagicMock()
            prepared.acknowledge_observer = MagicMock()
            return prepared

        async def commit_spawn(self, prepared: PreparedSpawn) -> TerminalHandle:
            del prepared
            return MagicMock(locator=MagicMock(frame_host_epoch="epoch-1"))

        async def terminate(self, terminal: object, grace: float) -> None:
            del terminal, grace
            nonlocal entitlements
            entitlements = max(0, entitlements - 1)

    runtime = cast(TerminalRuntime, SaturatingRuntime())
    held: list[str] = []
    for _ in range(ceiling):
        result = await spawn_web_terminal(
            manager=manager,
            runtime=runtime,
            project_id=sample_project["id"],
            session_id=None,
            rows=24,
            cols=80,
            cwd="/tmp",
            command=["zsh"],
        )
        assert result.success is True
        assert result.terminal_id is not None
        held.append(result.terminal_id)
    overflow = await spawn_web_terminal(
        manager=manager,
        runtime=runtime,
        project_id=sample_project["id"],
        session_id=None,
        rows=24,
        cols=80,
        cwd="/tmp",
        command=["zsh"],
    )
    assert overflow.success is False
    assert "capacity" in (overflow.error or "") or "reserve" in (overflow.error or "")
    assert str(overflow.terminal_id) not in prepares
    entitlements = max(0, entitlements - 1)
    recovered = await spawn_web_terminal(
        manager=manager,
        runtime=runtime,
        project_id=sample_project["id"],
        session_id=None,
        rows=24,
        cols=80,
        cwd="/tmp",
        command=["zsh"],
    )
    assert recovered.success is True

    root = Path(__file__).resolve().parents[2]
    scan_paths = [
        root / "src/gobby/runner_broadcasting.py",
        root / "src/gobby/servers/websocket/terminal_ws.py",
        root / "src/gobby/mcp_proxy/tools/spawn_agent/_factory.py",
        root / "src/gobby/mcp_proxy/tools/spawn_agent/_implementation.py",
        root / "src/gobby/scheduler/executor.py",
    ]
    allowed = {
        root / "src/gobby/agents/spawn_executor_runtime.py",
        root / "src/gobby/agents/spawn_placed.py",
        root / "src/gobby/terminals/web_spawn.py",
    }
    for path in scan_paths:
        tree = ast.parse(path.read_text(encoding="utf-8"))
        hits = [
            node.lineno
            for node in ast.walk(tree)
            if isinstance(node, ast.Attribute) and node.attr == "reserve_observer"
        ]
        assert hits == [], f"reserve_observer at spawn ingress {path}: {hits}"
    for path in allowed:
        tree = ast.parse(path.read_text(encoding="utf-8"))
        hits = [
            node.lineno
            for node in ast.walk(tree)
            if isinstance(node, ast.Attribute) and node.attr == "reserve_observer"
        ]
        assert hits, f"expected reserve_observer in primitive {path}"


@pytest.mark.asyncio
async def test_create_without_a_project_lands_in_global_and_names_the_failure(
    temp_db: HubDatabase, monkeypatch: pytest.MonkeyPatch
) -> None:
    """The picker's machine-wide view sends no project; a refusal carries its reason (#21198)."""
    monkeypatch.setattr("gobby.utils.machine_id._cached_machine_id", LOCAL_MACHINE_ID)
    config = MagicMock()
    config.host = "localhost"
    config.port = 60888
    config.ping_interval = 30
    config.ping_timeout = 10
    config.max_message_size = 1024
    server = WebSocketServer(config, MagicMock(), AsyncMock(return_value="test-user"))
    server.lease_registry = TerminalLeaseRegistry(daemon_epoch="test-epoch")
    server.terminal_manager = _manager(temp_db)
    runtime = MagicMock()
    runtime.backend = "native"
    server.terminal_runtime_registry = MagicMock(resolve=MagicMock(return_value=runtime))
    created_id = str(uuid.uuid4())
    _create_pending(server.terminal_manager, GLOBAL_PROJECT_ID, terminal_id=created_id)
    spawn = AsyncMock(
        side_effect=[
            WebSpawnResult(False, "t-1", "backend boom"),
            WebSpawnResult(True, created_id),
        ]
    )
    monkeypatch.setattr("gobby.terminals.web_spawn.spawn_web_terminal", spawn)
    ws = MockWebSocket()
    server.clients[ws] = {}
    # Terminal creation uses the configured native runtime.
    request = {
        "type": "terminal_create",
        "rows": 24,
        "cols": 80,
        "command": ["zsh"],
    }

    await server._handle_terminal_create(ws, {**request, "request_id": "c-1"})
    await server._handle_terminal_create(ws, {**request, "request_id": "c-2"})

    assert [call.args for call in server.terminal_runtime_registry.resolve.call_args_list] == [
        ("native",),
        ("native",),
    ]
    assert [call.kwargs["runtime"] for call in spawn.await_args_list] == [runtime, runtime]
    assert [call.kwargs["project_id"] for call in spawn.await_args_list] == [
        GLOBAL_PROJECT_ID,
        GLOBAL_PROJECT_ID,
    ]
    failed, created, lifecycle = (json.loads(message) for message in ws.sent_messages)
    assert failed == {
        "type": "terminal_create_result",
        "request_id": "c-1",
        "success": False,
        "terminal_id": "t-1",
        "backend": "native",
        "code": "backend boom",
        "reason": "backend boom",
    }
    assert (created["success"], created["terminal_id"], created["reason"]) == (
        True,
        created_id,
        None,
    )
    assert lifecycle["type"] == "terminal_event"
    assert lifecycle["event"] == "created"
    assert lifecycle["terminal"]["terminal_id"] == created_id
    await server.lease_registry.shutdown_lifecycle_publication()


def _create_server(temp_db: HubDatabase) -> tuple[WebSocketServer, MagicMock]:
    config = MagicMock(
        host="localhost",
        port=60888,
        ping_interval=30,
        ping_timeout=10,
        max_message_size=1024,
    )
    server = WebSocketServer(config, MagicMock(), AsyncMock(return_value="test-user"))
    server.lease_registry = TerminalLeaseRegistry(daemon_epoch="test-epoch")
    server.terminal_manager = _manager(temp_db)
    runtime = MagicMock(backend="native")
    server.terminal_runtime_registry = MagicMock(resolve=MagicMock(return_value=runtime))
    return server, runtime


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("shell_source", "account_shell", "request_command", "expected"),
    [
        ("executable", True, None, "env"),
        (None, True, None, "account"),
        ("relative", True, None, "account"),
        ("missing", True, None, "account"),
        ("nonexecutable", True, None, "account"),
        ("relative", False, None, "/bin/sh"),
        ("missing", False, None, "/bin/sh"),
        (None, False, [], "/bin/sh"),
        ("executable", True, ["/bin/sh", "-i"], "explicit"),
    ],
)
async def test_create_defaults_to_a_trusted_usable_shell(
    temp_db: HubDatabase,
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
    shell_source: str | None,
    account_shell: bool,
    request_command: list[str] | None,
    expected: str,
) -> None:
    pwd = pytest.importorskip("pwd")
    server, _runtime = _create_server(temp_db)
    spawn = AsyncMock(return_value=WebSpawnResult(False, "terminal-1", "spawn_failed"))
    monkeypatch.setattr("gobby.terminals.web_spawn.spawn_web_terminal", spawn)
    websocket = MockWebSocket()
    server.clients[websocket] = {}

    paths = {name: tmp_path / name for name in ("env", "account", "nonexecutable", "missing")}
    for name in ("env", "account"):
        paths[name].symlink_to("/bin/sh")
    paths["nonexecutable"].touch(mode=0o600)
    if shell_source is None:
        monkeypatch.delenv("SHELL", raising=False)
    else:
        candidates = {"executable": str(paths["env"]), "relative": "sh"}
        monkeypatch.setenv("SHELL", candidates.get(shell_source) or str(paths[shell_source]))

    def account(_uid: int) -> SimpleNamespace:
        if not account_shell:
            raise KeyError("fixture has no passwd entry")
        return SimpleNamespace(pw_shell=str(paths["account"]))

    monkeypatch.setattr(pwd, "getpwuid", account)
    data: dict[str, Any] = {"request_id": "shell", "rows": 24, "cols": 80}
    if request_command is not None:
        data["command"] = request_command
    try:
        await server._handle_terminal_create(websocket, data)
        spawn.assert_awaited_once()
        command = (
            request_command if expected == "explicit" else [str(paths.get(expected, expected))]
        )
        assert spawn.await_args is not None
        assert spawn.await_args.kwargs["command"] == command
    finally:
        await server.lease_registry.shutdown_lifecycle_publication()


@pytest.mark.asyncio
async def test_create_result_code_is_bounded(
    temp_db: HubDatabase,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    assert "_handle_terminal_create" in TerminalCreateMixin.__dict__
    assert "_handle_terminal_kill" in TerminalCreateMixin.__dict__
    server, _runtime = _create_server(temp_db)
    monkeypatch.setattr(
        "gobby.terminals.web_spawn.spawn_web_terminal",
        AsyncMock(return_value=WebSpawnResult(False, "terminal-1", "x" * 200, "detail")),
    )
    websocket = MockWebSocket()
    server.clients[websocket] = {}

    await server._handle_terminal_create(
        websocket,
        {"request_id": "bounded", "rows": 24, "cols": 80, "command": ["zsh"]},
    )

    message = json.loads(websocket.sent_messages[0])
    assert message["code"] == "x" * 128
    assert message["reason"] == "detail"
    await server.lease_registry.shutdown_lifecycle_publication()


@pytest.mark.asyncio
async def test_create_and_kill_dispatch_bind_terminal_create_mixin(
    temp_db: HubDatabase,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    server, _runtime = _create_server(temp_db)
    websocket = MockWebSocket()
    server.clients[websocket] = {}
    missing_terminal_id = str(uuid.uuid4())

    await server._handle_message(
        websocket,
        json.dumps(
            {
                "type": "terminal_kill",
                "request_id": "kill",
                "terminal_id": missing_terminal_id,
            }
        ),
    )

    assert getattr(server._dispatch_table["terminal_create"], "__func__", None) is (
        TerminalCreateMixin._handle_terminal_create
    )
    assert getattr(server._dispatch_table["terminal_kill"], "__func__", None) is (
        TerminalCreateMixin._handle_terminal_kill
    )
    assert websocket.last_message()["code"] == "terminal_not_live"
    await server.lease_registry.shutdown_lifecycle_publication()


@pytest.mark.asyncio
async def test_create_result_carries_host_code_and_detail(
    temp_db: HubDatabase,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    server, _runtime = _create_server(temp_db)
    monkeypatch.setattr(
        "gobby.terminals.web_spawn.spawn_web_terminal",
        AsyncMock(
            return_value=WebSpawnResult(
                False,
                "terminal-1",
                "exec_failed:ENOENT",
                "exec: No such file or directory",
            )
        ),
    )
    websocket = MockWebSocket()
    server.clients[websocket] = {}

    await server._handle_terminal_create(
        websocket,
        {"request_id": "exec", "rows": 24, "cols": 80, "command": ["missing"]},
    )

    message = json.loads(websocket.sent_messages[0])
    assert message["code"] == "exec_failed:ENOENT"
    assert message["reason"] == "exec: No such file or directory"
    await server.lease_registry.shutdown_lifecycle_publication()


@pytest.mark.asyncio
async def test_create_forwards_the_client_theme_object_only(
    temp_db: HubDatabase,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    server, _runtime = _create_server(temp_db)
    spawn = AsyncMock(return_value=WebSpawnResult(False, "terminal-1", "spawn_failed"))
    monkeypatch.setattr("gobby.terminals.web_spawn.spawn_web_terminal", spawn)
    websocket = MockWebSocket()
    server.clients[websocket] = {}
    theme = {"background": {"r": 250, "g": 251, "b": 252}, "palette": []}

    for sent, forwarded in ((theme, theme), ("dark", None), (None, None)):
        await server._handle_terminal_create(
            websocket,
            {"request_id": "theme", "rows": 24, "cols": 80, "terminal_theme": sent},
        )
        assert spawn.await_args is not None
        assert spawn.await_args.kwargs["terminal_theme"] == forwarded
    await server.lease_registry.shutdown_lifecycle_publication()


@pytest.mark.asyncio
async def test_create_and_kill_run_storage_on_the_executor(
    temp_db: HubDatabase,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """D1a.4: the create and kill handlers read terminal rows on a worker thread."""
    server, _runtime = _create_server(temp_db)
    manager = _manager(temp_db)
    server.terminal_manager = manager
    created_id = str(uuid.uuid4())
    _create_pending(manager, GLOBAL_PROJECT_ID, terminal_id=created_id)
    monkeypatch.setattr(
        "gobby.terminals.web_spawn.spawn_web_terminal",
        AsyncMock(return_value=WebSpawnResult(True, created_id)),
    )
    read_threads: list[int] = []
    read_row = manager.get

    def recording_get(terminal_id: str) -> Any:
        read_threads.append(threading.get_ident())
        return read_row(terminal_id)

    monkeypatch.setattr(manager, "get", recording_get)
    monkeypatch.setattr(server, "broadcast_terminal_event", AsyncMock())
    websocket = MockWebSocket()
    server.clients[websocket] = {}
    loop_thread = threading.get_ident()

    await server._handle_terminal_create(
        websocket, {"type": "terminal_create", "request_id": "c", "rows": 24, "cols": 80}
    )
    await server._handle_terminal_kill(
        websocket, {"type": "terminal_kill", "request_id": "k", "terminal_id": str(uuid.uuid4())}
    )

    assert websocket.messages_of_type("terminal_create_result")[-1]["success"] is True
    assert websocket.last_message()["code"] == "terminal_not_live"
    assert len(read_threads) == 2
    assert all(thread != loop_thread for thread in read_threads)
    await server.lease_registry.shutdown_lifecycle_publication()

    # A live kill reaches kill_terminal, whose reread and mark_exited are storage too.
    live_server, live_manager, live_runtime = _golden_server(backend="native")
    live_manager.row.state = "live"
    cast(Any, live_runtime).terminate = AsyncMock()
    cast(Any, live_server).broadcast_terminal_event = AsyncMock()
    storage_calls: list[tuple[str, int]] = []
    live_get, live_mark_exited = live_manager.get, live_manager.mark_exited

    def recording_live_get(terminal_id: str) -> Any:
        storage_calls.append(("get", threading.get_ident()))
        return live_get(terminal_id)

    def recording_mark_exited(terminal_id: str) -> Any:
        storage_calls.append(("mark_exited", threading.get_ident()))
        return live_mark_exited(terminal_id)

    monkeypatch.setattr(live_manager, "get", recording_live_get)
    monkeypatch.setattr(live_manager, "mark_exited", recording_mark_exited)
    live_socket = MockWebSocket()

    await TerminalCreateMixin._handle_terminal_kill(
        live_server,
        live_socket,
        {"type": "terminal_kill", "request_id": "live", "terminal_id": GOLDEN_TERMINAL_ID},
    )

    assert live_socket.last_message()["success"] is True
    assert live_manager.row.state == "exited"
    assert {name for name, _ in storage_calls} == {"get", "mark_exited"}
    assert all(thread != loop_thread for _, thread in storage_calls)
