"""In-process recordings of the terminal and workspace WebSocket answers no golden file pins.

``tests/fixtures/terminal_ws_golden`` pins each message's happy path and a few refusals, and a
recording daemon can send one frame per case with operator credentials only. The refusals that
need an attachment this connection does not own, a second viewer holding the lease, a runtime
or terminal manager that is missing or refuses, a caller whose machine ownership cannot be
proved, a confined browser connection, or a workspace op the dispatcher refuses before any
storage call are recorded here instead. Each case drives the real ``WebSocketServer``
dispatcher over a fake terminal manager, runtime and workspace ops, as the golden corpus does.

Each recording is one JSON document in ``INPROCESS_DIR``, named after its case:

- ``name`` and ``ledger_key``;
- ``frames``: the client frames sent, in order;
- ``replies``: for each frame, the messages the connection received, each as the UTF-8 text of
  ``gobby.terminals.ws_protocol.encode_message``, so they compare as the golden files do;
- ``peer_replies``: the messages a second connection of the case received, when it has one;
- ``op_calls``: the workspace ops the fake recorded, as ``[method, arguments]``.

Ids, epochs and times are the fixed values of the fakes, so a fresh recording equals the
committed one.
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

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
}
CASE_NAMES = tuple(LEDGER_KEYS)


def recorded_cases() -> dict[str, dict[str, Any]]:
    """The committed in-process recordings, by case name."""
    if not INPROCESS_DIR.is_dir():
        return {}
    cases: dict[str, dict[str, Any]] = {}
    for path in sorted(INPROCESS_DIR.glob("*.json")):
        document: dict[str, Any] = json.loads(path.read_text())
        cases[str(document.get("name", path.stem))] = document
    return cases


async def record_case(name: str) -> dict[str, Any]:
    """Record one named case over a fresh in-process server and its fakes."""
    raise NotImplementedError(f"the in-process recording of {name} is not written yet")


async def write_recordings(directory: Path = INPROCESS_DIR) -> list[Path]:
    """Record every case into ``directory`` and return the files written."""
    raise NotImplementedError("the in-process recorder is not written yet")
