"""In-process recordings of the terminal and workspace WebSocket answers no golden file pins.

``tests/fixtures/terminal_ws_golden`` pins each message's happy path and a few refusals, and a
recording daemon can send one frame per case with operator credentials only. The refusals that
need an attachment this connection does not own, a second viewer holding the lease, a runtime
or terminal manager that is missing or refuses, a caller whose machine ownership cannot be
proved, a confined browser connection, or a workspace op the dispatcher refuses before any
storage call are recorded here instead. Each case drives the real ``WebSocketServer``
dispatcher over a fake terminal manager, runtime and workspace ops, as the golden corpus does.
The list paging, states filter and page bound cases list a fake manager's several rows past a
machine ownership check that succeeds. The op-held busy case has a second connection start an
op the fake holds open until the case releases it after its own frames.

Each recording is one JSON document in ``INPROCESS_DIR``, named after its case:

- ``name`` and ``ledger_key``;
- ``frames``: the client frames sent, in order;
- ``replies``: for each frame, the messages the connection received, each as the UTF-8 text of
  ``gobby.terminals.ws_protocol.encode_message``, so they compare as the golden files do; a
  reply that encoder refuses is written in the same canonical form (``canonical_text``);
- ``peer_replies``: the messages a second connection of the case received, when it has one,
  for each frame and then, when that connection holds an op, once the case releases it;
- ``op_calls``: the workspace ops the fake recorded, as ``[method, arguments]``.

Ids, epochs and times are the fixed values of the fakes, so a fresh recording equals the
committed one.
"""

from __future__ import annotations

import asyncio
import json
from collections.abc import Awaitable, Callable, Sequence
from contextlib import ExitStack
from dataclasses import dataclass, field, replace
from datetime import datetime, timedelta
from pathlib import Path
from types import SimpleNamespace
from typing import Any
from unittest.mock import AsyncMock, MagicMock, patch

import psycopg

from gobby.hub.node_client import NodeCommandError
from gobby.servers.browser_sessions import BrowserSession
from gobby.servers.websocket.server import WebSocketServer
from gobby.terminals.workspace_contract import WorkspaceOpError
from gobby.terminals.workspace_ops import WorkspaceOps
from gobby.terminals.ws_protocol import (
    TERMINAL_LIST_MAX_ENCODED_BYTES,
    SafeIntegerOverflowError,
    encode_message,
)
from gobby.utils.local_token import AgentApiTokenClaims
from tests.servers import test_terminal_ws_golden as golden
from tests.servers.terminal_fakes import MockWebSocket

INPROCESS_DIR = Path(__file__).parent / "terminal_ws_gaps"


def _key(message: str) -> str:
    return f"WS message {message}"


ATTACH = _key("terminal_attach")
DETACH = _key("terminal_detach")
LIST = _key("terminal_list")
CREATE = _key("terminal_create")
KILL = _key("terminal_kill")
RESIZE = _key("terminal_resize")
VIEWPORT = _key("terminal_set_viewport")
SCROLL = _key("terminal_set_scroll_offset")
THEME = _key("terminal_set_theme")
TAKE = _key("terminal_take_control")
RELEASE = _key("terminal_release_control")
FOCUS = _key("terminal_focus")
INPUT = _key("terminal_input")
PASTE = _key("terminal_paste")
WORKSPACE_ATTACH = _key("workspace_attach")
WORKSPACE_SNAPSHOT = _key("workspace_snapshot")
WORKSPACE_OP = _key("workspace_op")
LEDGER_KEYS: dict[str, str] = {
    "attach_unknown_terminal": ATTACH,
    "attach_missing_terminal_id": ATTACH,
    "attach_invalid_encoding": ATTACH,
    "attach_exited_row": ATTACH,
    "attach_orphaned_row": ATTACH,
    "attach_machine_not_owned": ATTACH,
    "attach_ownership_unavailable": ATTACH,
    "detach_unowned": DETACH,
    "list_invalid_cursor": LIST,
    "list_invalid_states": LIST,
    "list_not_owned": LIST,
    "list_no_manager": LIST,
    "create_invalid_dimensions": CREATE,
    "create_runtime_unavailable": CREATE,
    "create_manager_unavailable": CREATE,
    "kill_not_live": KILL,
    "kill_host_refusal": KILL,
    "resize_unowned": RESIZE,
    "resize_invalid_dimensions": RESIZE,
    "viewport_unowned": VIEWPORT,
    "viewport_invalid_dimensions": VIEWPORT,
    "scroll_offset_unowned": SCROLL,
    "theme_unowned": THEME,
    "theme_not_relayed": THEME,
    "take_control_unowned": TAKE,
    "take_control_held": TAKE,
    "take_control_takeover": TAKE,
    "release_control_unowned": RELEASE,
    "release_control_not_holder": RELEASE,
    "focus_unowned": FOCUS,
    "focus_owned": FOCUS,
    "input_no_attachment": INPUT,
    "input_unowned": INPUT,
    "input_not_holder": INPUT,
    "paste_unowned": PASTE,
    "confined_input_refused": INPUT,
    "confined_list_other_project": LIST,
    "confined_workspace_op_refused": WORKSPACE_OP,
    "workspace_op_unknown_op": WORKSPACE_OP,
    "workspace_op_unknown_field": WORKSPACE_OP,
    "workspace_op_missing_field": WORKSPACE_OP,
    "workspace_op_field_type": WORKSPACE_OP,
    "workspace_op_not_configured": WORKSPACE_OP,
    "workspace_op_not_found": WORKSPACE_OP,
    "workspace_snapshot_not_found": WORKSPACE_SNAPSHOT,
    "workspace_attach_not_configured": WORKSPACE_ATTACH,
    "list_first_page": LIST,
    "list_next_page": LIST,
    "list_states_match": LIST,
    "list_page_too_large": LIST,
    "workspace_op_busy_held": WORKSPACE_OP,
}
CASE_NAMES = tuple(LEDGER_KEYS)

TERMINAL = golden.TERMINAL_ID
ATTACHMENT = golden.ATTACHMENT_ID
PEER_ATTACHMENT = "dddddddd-0000-4000-8000-000000000001"
UNKNOWN = "0b5f0000-0000-4000-8000-00000000e404"
CONFINED_SESSION = "0b5f0000-0000-4000-8000-00000000c0f1"
NOT_FOUND = f"No workspace, tab, or pane has id {UNKNOWN}"
# The machine ownership check the attach and list handlers run for the caller.
OWNERSHIP_CHECK = "gobby.servers.websocket.terminal_ws.require_machine_owned"
# The machine id the list handler reads before that check.
MACHINE_ID_READ = "gobby.servers.websocket.terminal_ws.require_machine_id"
# The listed rows after the golden row: a live one a second later and an exited one after it.
SECOND_TERMINAL = "0b5f0000-0000-4000-8000-0000000000b2"
EXITED_TERMINAL = "0b5f0000-0000-4000-8000-0000000000c3"
# The cursor a one-row first page answers: the golden row's creation time and id.
FIRST_PAGE_CURSOR = f"{golden.FIXTURE_TIME.isoformat()}|{TERMINAL}"
# The reason the fake ops give a pane op while another op on that pane is held open, in the
# words the workspace storage guard uses for a pane whose spawn is in flight.
HELD_REASON = "Pane {pane} has a spawn in flight; retry"
# A bound on waiting for the held op to start, so a broken fake fails instead of hanging.
HOLD_START_SECONDS = 10.0


class _Socket(MockWebSocket):
    """A recorded connection; a confined case gives it a signed browser session."""

    browser_session: BrowserSession | None = None


@dataclass
class _Fixture:
    """What a case's setup adds to the connection under test: a second viewer and fake ops."""

    peer: MockWebSocket | None = None
    ops: MagicMock | None = None
    ownership_error: Exception | None = None
    owned: bool = False
    held: asyncio.Task[None] | None = None
    release: asyncio.Event | None = None


class _PagedManager(golden._GoldenManager):
    """The golden manager listing several rows by creation time and id, as the store pages."""

    def __init__(self, rows: Sequence[golden._GoldenRow]) -> None:
        super().__init__(rows[0])
        self.rows = list(rows)

    def list_page(
        self,
        _project_ids: object,
        *,
        limit: int,
        **kwargs: object,
    ) -> tuple[list[golden._GoldenRow], bool]:
        states = kwargs.get("states")
        listed = set(states) if isinstance(states, (list, tuple, set, frozenset)) else set()
        matching = sorted(
            (row for row in self.rows if row.state in listed),
            key=lambda row: (row.created_at, row.id),
        )
        cursor_created_at = kwargs.get("cursor_created_at")
        if isinstance(cursor_created_at, datetime):
            after = (cursor_created_at, str(kwargs.get("cursor_id") or ""))
            matching = [row for row in matching if (row.created_at, row.id) > after]
        return matching[:limit], len(matching) > limit


@dataclass
class _Harness:
    server: WebSocketServer
    manager: Any
    runtime: Any
    websocket: _Socket
    fixture: _Fixture = field(default_factory=_Fixture)


Setup = Callable[[_Harness], Awaitable[None]]


async def _attach(harness: _Harness, websocket: MockWebSocket, attachment_id: str) -> None:
    await harness.server.lease_registry.attach(
        TERMINAL, attachment_id=attachment_id, websocket=websocket, viewer="web"
    )


async def _plain(_harness: _Harness) -> None:
    return None


def _owned() -> Setup:
    async def setup(harness: _Harness) -> None:
        await _attach(harness, harness.websocket, ATTACHMENT)

    return setup


def _row_state(state: str) -> Setup:
    async def setup(harness: _Harness) -> None:
        harness.manager.row.state = state

    return setup


def _ownership_refused(error: Exception) -> Setup:
    async def setup(harness: _Harness) -> None:
        harness.fixture.ownership_error = error

    return setup


def _no_runtime() -> Setup:
    async def setup(harness: _Harness) -> None:
        def refuse(_backend: object) -> object:
            raise RuntimeError("synthetic runtime missing")

        harness.server.terminal_runtime_registry = SimpleNamespace(resolve=refuse)

    return setup


def _no_manager() -> Setup:
    async def setup(harness: _Harness) -> None:
        harness.server.terminal_manager = None

    return setup


def _kill_refused() -> Setup:
    async def setup(harness: _Harness) -> None:
        async def refuse(_row: object, _grace_seconds: float) -> None:
            raise RuntimeError("synthetic host refusal")

        harness.runtime.terminate = refuse
        harness.runtime.session_present = AsyncMock(return_value=True)

    return setup


def _held_by_peer() -> Setup:
    async def setup(harness: _Harness) -> None:
        peer = MockWebSocket()
        harness.server.clients[peer] = {}
        await _attach(harness, peer, PEER_ATTACHMENT)
        await harness.server.lease_registry.take_control(TERMINAL, PEER_ATTACHMENT)
        await _attach(harness, harness.websocket, ATTACHMENT)
        harness.fixture.peer = peer

    return setup


def _with_ops(**effects: Exception) -> Setup:
    async def setup(harness: _Harness) -> None:
        ops = MagicMock(spec=WorkspaceOps)
        for method in ("pane_split", "pane_close", "tab_create", "workspace_snapshot"):
            setattr(ops, method, AsyncMock(side_effect=effects.get(method)))
        harness.server.workspace_ops = ops
        harness.fixture.ops = ops

    return setup


def _confined(then: Setup = _plain) -> Setup:
    async def setup(harness: _Harness) -> None:
        claims = AgentApiTokenClaims(
            session_id=CONFINED_SESSION,
            project_id=golden.PROJECT_ID,
            machine_id=golden.MACHINE_ID,
            iat=0,
            exp=0,
        )
        harness.websocket.browser_session = BrowserSession(
            user_id="test-user", claims=claims, expires_at=0
        )
        await then(harness)

    return setup


def _three_rows() -> list[golden._GoldenRow]:
    first = golden._GoldenRow()
    second = replace(first, id=SECOND_TERMINAL, created_at=first.created_at + timedelta(seconds=1))
    exited = replace(
        first,
        id=EXITED_TERMINAL,
        state="exited",
        created_at=first.created_at + timedelta(seconds=2),
    )
    return [first, second, exited]


def _listed(rows: Callable[[], list[golden._GoldenRow]]) -> Setup:
    async def setup(harness: _Harness) -> None:
        harness.server.terminal_manager = _PagedManager(rows())
        harness.fixture.owned = True

    return setup


def _oversized_row() -> list[golden._GoldenRow]:
    return [replace(golden._GoldenRow(), title="x" * (TERMINAL_LIST_MAX_ENCODED_BYTES + 1))]


def _op_held_by_peer() -> Setup:
    async def setup(harness: _Harness) -> None:
        started, release = asyncio.Event(), asyncio.Event()

        async def split(_actor: object, *, pane: str, **_kwargs: object) -> None:
            started.set()
            await release.wait()

        async def close(_actor: object, *, pane: str, **_kwargs: object) -> None:
            if started.is_set() and not release.is_set():
                raise WorkspaceOpError("busy", HELD_REASON.format(pane=pane))

        ops = MagicMock(spec=WorkspaceOps)
        ops.pane_split = AsyncMock(side_effect=split)
        ops.pane_close = AsyncMock(side_effect=close)
        harness.server.workspace_ops = ops
        harness.fixture.ops = ops
        peer = MockWebSocket()
        harness.server.clients[peer] = {}
        harness.fixture.peer = peer
        harness.fixture.release = release
        frame = json.dumps(_workspace_op("pane.split", **_SPLIT))
        harness.fixture.held = asyncio.create_task(harness.server._handle_message(peer, frame))
        await asyncio.wait_for(started.wait(), HOLD_START_SECONDS)

    return setup


def _attach_frame(**fields: Any) -> dict[str, Any]:
    return {"type": "terminal_attach", "request_id": "r1", **fields}


def _held(message: str, **fields: Any) -> dict[str, Any]:
    return {"type": message, "terminal_id": TERMINAL, "attachment_id": ATTACHMENT, **fields}


def _create(rows: int) -> dict[str, Any]:
    return {
        "type": "terminal_create",
        "project_id": golden.PROJECT_ID,
        "rows": rows,
        "cols": 80,
        "request_id": "r1",
    }


def _workspace_op(op: str, **fields: Any) -> dict[str, Any]:
    return {"type": "workspace_op", "op": op, "request_id": "r1", **fields}


_INPUT = {"data": "x", "client_write_seq": 1}
_SPLIT = {"pane": "p", "axis": "horizontal"}
_NOT_OWNED = NodeCommandError("machine_not_owned", stage="none")
CASES: dict[str, tuple[list[dict[str, Any]], Setup]] = {
    "attach_unknown_terminal": ([_attach_frame(terminal_id=UNKNOWN)], _plain),
    "attach_missing_terminal_id": ([_attach_frame()], _plain),
    "attach_invalid_encoding": (
        [_attach_frame(terminal_id=TERMINAL, encoding="synthetic")],
        _plain,
    ),
    "attach_exited_row": ([_attach_frame(terminal_id=TERMINAL)], _row_state("exited")),
    "attach_orphaned_row": ([_attach_frame(terminal_id=TERMINAL)], _row_state("orphaned")),
    "attach_machine_not_owned": (
        [_attach_frame(terminal_id=TERMINAL)],
        _ownership_refused(_NOT_OWNED),
    ),
    "attach_ownership_unavailable": (
        [_attach_frame(terminal_id=TERMINAL)],
        _ownership_refused(psycopg.OperationalError("synthetic ownership read failure")),
    ),
    "detach_unowned": ([_held("terminal_detach", request_id="r1")], _plain),
    "list_invalid_cursor": (
        [{"type": "terminal_list", "cursor": "synthetic", "request_id": "r1"}],
        _plain,
    ),
    "list_invalid_states": (
        [{"type": "terminal_list", "states": ["synthetic"], "request_id": "r1"}],
        _plain,
    ),
    "list_not_owned": (
        [{"type": "terminal_list", "request_id": "r1"}],
        _ownership_refused(_NOT_OWNED),
    ),
    "list_no_manager": ([{"type": "terminal_list", "request_id": "r1"}], _no_manager()),
    "create_invalid_dimensions": ([_create(0)], _plain),
    "create_runtime_unavailable": ([_create(24)], _no_runtime()),
    "create_manager_unavailable": ([_create(24)], _no_manager()),
    "kill_not_live": (
        [{"type": "terminal_kill", "terminal_id": TERMINAL, "request_id": "r1"}],
        _row_state("exited"),
    ),
    "kill_host_refusal": (
        [{"type": "terminal_kill", "terminal_id": TERMINAL, "request_id": "r1"}],
        _kill_refused(),
    ),
    "resize_unowned": ([_held("terminal_resize", rows=30, cols=100)], _plain),
    "resize_invalid_dimensions": ([_held("terminal_resize", rows=0, cols=100)], _owned()),
    "viewport_unowned": ([_held("terminal_set_viewport", rows=30, cols=100)], _plain),
    "viewport_invalid_dimensions": (
        [_held("terminal_set_viewport", rows=-1, cols=100)],
        _owned(),
    ),
    "scroll_offset_unowned": ([_held("terminal_set_scroll_offset", offset=3)], _plain),
    "theme_unowned": ([_held("terminal_set_theme", theme={})], _plain),
    "theme_not_relayed": ([_held("terminal_set_theme", theme={})], _owned()),
    "take_control_unowned": ([_held("terminal_take_control")], _plain),
    "take_control_held": ([_held("terminal_take_control")], _held_by_peer()),
    "take_control_takeover": (
        [_held("terminal_take_control", takeover=True)],
        _held_by_peer(),
    ),
    "release_control_unowned": ([_held("terminal_release_control")], _plain),
    "release_control_not_holder": ([_held("terminal_release_control")], _held_by_peer()),
    "focus_unowned": ([_held("terminal_focus", focused=True)], _plain),
    "focus_owned": ([_held("terminal_focus", focused=True)], _owned()),
    "input_no_attachment": (
        [{"type": "terminal_input", "terminal_id": TERMINAL, **_INPUT}],
        _plain,
    ),
    "input_unowned": ([_held("terminal_input", **_INPUT)], _plain),
    "input_not_holder": ([_held("terminal_input", **_INPUT)], _held_by_peer()),
    "paste_unowned": (
        [_held("terminal_paste", text="x", client_write_seq=1)],
        _plain,
    ),
    "confined_input_refused": ([_held("terminal_input", **_INPUT)], _confined()),
    "confined_list_other_project": (
        [{"type": "terminal_list", "project_id": UNKNOWN, "request_id": "r1"}],
        _confined(),
    ),
    "confined_workspace_op_refused": ([_workspace_op("tab.create")], _confined(_with_ops())),
    "workspace_op_unknown_op": ([_workspace_op("synthetic.op")], _with_ops()),
    "workspace_op_unknown_field": (
        [_workspace_op("pane.split", **_SPLIT, synthetic=1)],
        _with_ops(),
    ),
    "workspace_op_missing_field": (
        [_workspace_op("pane.split", axis="horizontal")],
        _with_ops(),
    ),
    "workspace_op_field_type": (
        [_workspace_op("pane.split", pane=7, axis="horizontal")],
        _with_ops(),
    ),
    "workspace_op_not_configured": ([_workspace_op("pane.split", **_SPLIT)], _plain),
    "workspace_op_not_found": (
        [_workspace_op("pane.close", pane=UNKNOWN)],
        _with_ops(pane_close=WorkspaceOpError("not_found", NOT_FOUND)),
    ),
    "workspace_snapshot_not_found": (
        [{"type": "workspace_snapshot", "workspace": UNKNOWN, "request_id": "r1"}],
        _with_ops(workspace_snapshot=WorkspaceOpError("not_found", NOT_FOUND)),
    ),
    "workspace_attach_not_configured": (
        [{"type": "workspace_attach", "request_id": "r1"}],
        _plain,
    ),
    "list_first_page": (
        [{"type": "terminal_list", "limit": 1, "request_id": "r1"}],
        _listed(_three_rows),
    ),
    "list_next_page": (
        [
            {
                "type": "terminal_list",
                "limit": 1,
                "cursor": FIRST_PAGE_CURSOR,
                "request_id": "r1",
            }
        ],
        _listed(_three_rows),
    ),
    "list_states_match": (
        [{"type": "terminal_list", "states": ["exited"], "request_id": "r1"}],
        _listed(_three_rows),
    ),
    "list_page_too_large": (
        [{"type": "terminal_list", "request_id": "r1"}],
        _listed(_oversized_row),
    ),
    "workspace_op_busy_held": ([_workspace_op("pane.close", pane="p")], _op_held_by_peer()),
}


def recorded_cases() -> dict[str, dict[str, Any]]:
    """The committed in-process recordings, by case name."""
    if not INPROCESS_DIR.is_dir():
        return {}
    cases: dict[str, dict[str, Any]] = {}
    for path in sorted(INPROCESS_DIR.glob("*.json")):
        document: dict[str, Any] = json.loads(path.read_text())
        cases[str(document.get("name", path.stem))] = document
    return cases


def canonical_text(message: dict[str, Any]) -> str:
    """The text ``encode_message`` writes for ``message``, without its safe-integer check.

    ``encode_message`` refuses a null counter, and the dispatcher sends one in its unowned
    control refusal, so that reply is kept in the same key order and spacing as every other.
    """
    try:
        return encode_message(message).decode("utf-8")
    except SafeIntegerOverflowError:
        dumped = json.dumps(message, ensure_ascii=False, separators=(",", ":"), sort_keys=True)
        return dumped + "\n"


def _encoded(messages: list[str]) -> list[str]:
    return [canonical_text(json.loads(message)) for message in messages]


def _op_calls(ops: MagicMock | None) -> list[list[Any]]:
    if ops is None:
        return []
    return [
        [call[0], {"args": list(call.args), "kwargs": dict(call.kwargs)}]
        for call in ops.method_calls
    ]


def _patches(fixture: _Fixture) -> ExitStack:
    """The ownership patches a case's setup asked for: a refusal, a success, or none."""
    stack = ExitStack()
    if fixture.ownership_error is not None:
        stack.enter_context(patch(OWNERSHIP_CHECK, side_effect=fixture.ownership_error))
    elif fixture.owned:
        stack.enter_context(patch(OWNERSHIP_CHECK, return_value=None))
        stack.enter_context(patch(MACHINE_ID_READ, return_value=golden.MACHINE_ID))
    return stack


async def _release_held(fixture: _Fixture, peer_replies: list[list[str]]) -> None:
    """Release the op a second connection holds and keep what it then received."""
    if fixture.release is None or fixture.held is None or fixture.peer is None:
        return
    sent = len(fixture.peer.sent_messages)
    fixture.release.set()
    await fixture.held
    peer_replies.append(_encoded(fixture.peer.sent_messages[sent:]))


async def _run(name: str, harness: _Harness) -> dict[str, Any]:
    frames, setup = CASES[name]
    await setup(harness)
    replies: list[list[str]] = []
    peer_replies: list[list[str]] = []
    peer = harness.fixture.peer
    with _patches(harness.fixture):
        for frame in frames:
            sent = len(harness.websocket.sent_messages)
            peer_sent = 0 if peer is None else len(peer.sent_messages)
            await harness.server._handle_message(harness.websocket, json.dumps(frame))
            replies.append(_encoded(harness.websocket.sent_messages[sent:]))
            if peer is not None:
                peer_replies.append(_encoded(peer.sent_messages[peer_sent:]))
        await _release_held(harness.fixture, peer_replies)
    document: dict[str, Any] = {
        "name": name,
        "ledger_key": LEDGER_KEYS[name],
        "frames": frames,
        "replies": replies,
    }
    if peer is not None:
        document["peer_replies"] = peer_replies
    document["op_calls"] = _op_calls(harness.fixture.ops)
    loaded: dict[str, Any] = json.loads(json.dumps(document))
    return loaded


async def record_case(name: str) -> dict[str, Any]:
    """Record one named case over a fresh in-process server and its fakes."""
    server, manager, runtime = golden._server()
    server.workspace_ops = None
    websocket = _Socket()
    server.clients[websocket] = {}
    harness = _Harness(server=server, manager=manager, runtime=runtime, websocket=websocket)
    try:
        return await _run(name, harness)
    finally:
        held = harness.fixture.held
        if harness.fixture.release is not None:
            harness.fixture.release.set()
        if held is not None and not held.done():
            held.cancel()
            await asyncio.gather(held, return_exceptions=True)
        await server.lease_registry.shutdown_lifecycle_publication()


def serialize(document: dict[str, Any]) -> str:
    """The committed text of one recording."""
    return json.dumps(document, indent=2, ensure_ascii=False) + "\n"


async def write_recordings(directory: Path = INPROCESS_DIR) -> list[Path]:
    """Record every case into ``directory`` and return the files written."""
    directory.mkdir(parents=True, exist_ok=True)
    written: list[Path] = []
    for name in CASE_NAMES:
        path = directory / f"{name}.json"
        path.write_text(serialize(await record_case(name)))
        written.append(path)
    return written
