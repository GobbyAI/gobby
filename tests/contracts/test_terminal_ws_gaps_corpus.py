"""The in-process terminal and workspace WS recordings: committed, fresh and answering as pinned.

Every test first requires the committed recordings it reads, so none passes while they are
absent, and none reaches the recorder before that check. ``EXPECTED`` names each case's answer
to its last frame as a prototype of the recorder over the same fakes answered it: the message
type and the one field that carries the outcome, or no message at all.
"""

from __future__ import annotations

import json
from typing import Any

import pytest

from gobby.terminals.ws_protocol import SafeIntegerOverflowError, encode_message
from tests.contracts import pilot_family, pilot_scan, rules_corpus
from tests.contracts import terminal_ws_gaps_inprocess as gaps
from tests.servers import test_terminal_ws_golden as golden

pytestmark = pytest.mark.unit

REFUSED = ("error", "message", "Browser message refused")
WRITE_REFUSED = "terminal_write_outcome"
EXPECTED: dict[str, tuple[str, str, Any] | None] = {
    "attach_unknown_terminal": ("terminal_attach_result", "code", "terminal_gone"),
    "attach_missing_terminal_id": ("terminal_attach_result", "code", "terminal_gone"),
    "attach_invalid_encoding": ("terminal_error", "code", "invalid_encoding"),
    "attach_exited_row": ("terminal_attach_result", "code", "terminal_exited"),
    "attach_orphaned_row": ("terminal_attach_result", "code", "terminal_orphaned"),
    "attach_machine_not_owned": ("terminal_attach_result", "code", "machine_not_owned"),
    "attach_ownership_unavailable": (
        "terminal_attach_result",
        "code",
        "machine_ownership_unavailable",
    ),
    "detach_unowned": ("terminal_detach_result", "code", "stale_attachment"),
    "list_invalid_cursor": ("terminal_error", "code", "invalid_cursor"),
    "list_invalid_states": ("terminal_error", "code", "invalid_states"),
    "list_not_owned": ("terminal_list", "items", []),
    "list_no_manager": ("terminal_list", "items", []),
    "create_invalid_dimensions": ("terminal_error", "code", "invalid_dimensions"),
    "create_runtime_unavailable": ("terminal_create_result", "code", "runtime_unavailable"),
    "create_manager_unavailable": (
        "terminal_create_result",
        "code",
        "terminal_manager_unavailable",
    ),
    "kill_not_live": ("terminal_kill_result", "code", "terminal_not_live"),
    "kill_host_refusal": ("terminal_kill_result", "code", "kill_failed"),
    "resize_unowned": ("terminal_error", "code", "stale_attachment"),
    "resize_invalid_dimensions": ("terminal_error", "code", "invalid_dimensions"),
    "viewport_unowned": ("terminal_error", "code", "stale_attachment"),
    "viewport_invalid_dimensions": ("terminal_error", "code", "invalid_dimensions"),
    "scroll_offset_unowned": ("terminal_error", "code", "stale_attachment"),
    "theme_unowned": ("terminal_error", "code", "stale_attachment"),
    "theme_not_relayed": ("terminal_error", "code", "theme_not_relayed"),
    "take_control_unowned": ("terminal_control_result", "reason", "stale_attachment"),
    "take_control_held": ("terminal_control_result", "reason", "held"),
    "take_control_takeover": ("terminal_control_result", "granted", True),
    "release_control_unowned": ("terminal_control_result", "reason", "stale_attachment"),
    "release_control_not_holder": ("terminal_control_result", "reason", "released"),
    "focus_unowned": None,
    "focus_owned": None,
    "input_no_attachment": (WRITE_REFUSED, "reason", "attachment_required"),
    "input_unowned": (WRITE_REFUSED, "reason", "stale_attachment"),
    "input_not_holder": (WRITE_REFUSED, "reason", "held"),
    "paste_unowned": (WRITE_REFUSED, "reason", "stale_attachment"),
    "confined_input_refused": REFUSED,
    "confined_list_other_project": REFUSED,
    "confined_workspace_op_refused": REFUSED,
    "workspace_op_unknown_op": ("workspace_error", "code", "invalid_op"),
    "workspace_op_unknown_field": ("workspace_error", "code", "invalid_op"),
    "workspace_op_missing_field": ("workspace_error", "code", "invalid_op"),
    "workspace_op_field_type": ("workspace_error", "code", "invalid_op"),
    "workspace_op_not_configured": ("workspace_error", "code", "terminal_failed"),
    "workspace_op_not_found": ("workspace_error", "code", "not_found"),
    "workspace_snapshot_not_found": ("workspace_error", "code", "not_found"),
    "workspace_attach_not_configured": ("workspace_error", "code", "terminal_failed"),
}
# The unowned control refusal answers a null lease generation, which the golden encoder and
# decoder refuse as a counter out of range; these are the only such replies.
NULL_COUNTER = ("take_control_unowned", "release_control_unowned")
# The refusals that must reach no workspace op: the dispatcher answers before any call.
NO_OP_CALL = (
    "confined_workspace_op_refused",
    "workspace_op_unknown_op",
    "workspace_op_unknown_field",
    "workspace_op_missing_field",
    "workspace_op_field_type",
)
# The list paging, states filter, page bound and op-held busy cases, each with its ledger row and
# the answer a prototype of the recorder over the same fakes gave to its one frame: the message
# type, a field that must be present, and that field's value.
FIRST_CURSOR = f"2026-01-01T00:00:00+00:00|{gaps.TERMINAL}"
LIST_AND_HOLD: dict[str, tuple[str, tuple[str, str, Any]]] = {
    "list_first_page": (gaps.LIST, ("terminal_list", "next_cursor", FIRST_CURSOR)),
    "list_next_page": (gaps.LIST, ("terminal_list", "snapshot", None)),
    "list_states_match": (gaps.LIST, ("terminal_list", "next_cursor", None)),
    "list_page_too_large": (gaps.LIST, ("terminal_error", "code", "terminal_page_too_large")),
    "workspace_op_busy_held": (gaps.WORKSPACE_OP, ("workspace_error", "code", "busy")),
}
LIST_AND_HOLD_NAMES = tuple(LIST_AND_HOLD)


def _recorded() -> dict[str, dict[str, Any]]:
    recorded = gaps.recorded_cases()
    assert recorded, "no in-process terminal or workspace WS gap case is recorded"
    return recorded


def _case(name: str) -> dict[str, Any]:
    case = _recorded().get(name)
    assert case is not None, f"the in-process case {name} is not recorded"
    return case


def _last_replies(case: dict[str, Any]) -> list[dict[str, Any]]:
    replies = case.get("replies") or [[]]
    return [json.loads(text) for text in replies[-1]]


def test_every_gap_case_is_recorded_on_its_ledger_row() -> None:
    recorded = _recorded()
    assert sorted(recorded) == sorted(gaps.CASE_NAMES), (
        f"the in-process recordings are {sorted(recorded)}"
    )
    wrong = [
        f"{name}: {case.get('ledger_key')}"
        for name, case in recorded.items()
        if case.get("ledger_key") != gaps.LEDGER_KEYS.get(name)
    ]
    assert not wrong, f"in-process cases off their ledger row: {wrong}"


def test_case_table_covers_every_ws_row_of_the_ledger() -> None:
    pinned = sorted({*EXPECTED, *LIST_AND_HOLD})
    assert pinned == sorted(gaps.CASE_NAMES), "EXPECTED, LIST_AND_HOLD and CASE_NAMES differ"
    assert not set(EXPECTED) & set(LIST_AND_HOLD), "a case is pinned in both tables"
    ledger = set(pilot_family.ledger_keys())
    rows = sorted(set(gaps.LEDGER_KEYS.values()))
    absent = [row for row in rows if row not in ledger]
    assert not absent, f"in-process ledger rows absent from the ledger: {absent}"
    assert len(rows) == 17, f"the in-process cases cover {len(rows)} WS rows: {rows}"
    _recorded()


@pytest.mark.asyncio
@pytest.mark.parametrize("name", gaps.CASE_NAMES)
async def test_gap_case_rerecords_identically(name: str) -> None:
    committed = _case(name)
    fresh = await gaps.record_case(name)
    assert fresh == committed, f"a fresh in-process recording of {name} differs"


@pytest.mark.parametrize("name", sorted(EXPECTED))
def test_gap_case_answers_as_pinned(name: str) -> None:
    replies = _last_replies(_case(name))
    expected = EXPECTED[name]
    if expected is None:
        assert replies == [], f"{name} answers {replies}; it must send nothing"
        return
    kind, field, value = expected
    found = [(reply.get("type"), reply.get(field)) for reply in replies]
    assert (kind, value) in found, f"{name} answers {found}, not {kind} {field}={value!r}"


def test_replies_are_encoded_as_the_golden_corpus_encodes() -> None:
    unencoded: list[str] = []
    refused: list[str] = []
    for name, case in _recorded().items():
        for frame in (*case.get("replies", []), *case.get("peer_replies", [])):
            for text in frame:
                message = json.loads(text)
                try:
                    encoded = encode_message(message).decode("utf-8")
                except SafeIntegerOverflowError:
                    refused.append(name)
                    compact = json.dumps(
                        message, ensure_ascii=False, separators=(",", ":"), sort_keys=True
                    )
                    encoded = compact + "\n"
                if encoded != text:
                    unencoded.append(name)
    assert not unencoded, f"replies not in the golden encoding: {unencoded}"
    assert sorted(refused) == sorted(NULL_COUNTER), (
        f"replies the golden encoder refuses for a null counter: {refused}"
    )


def test_takeover_tells_the_displaced_viewer() -> None:
    case = _case("take_control_takeover")
    peers = [json.loads(text) for frame in case.get("peer_replies", []) for text in frame]
    lost = [reply for reply in peers if reply.get("type") == "terminal_lease_lost"]
    assert len(lost) == 1, f"the displaced viewer received {peers}"
    assert lost[0].get("lease_generation") == 2, f"the lease-lost message is {lost[0]}"
    held = _case("take_control_held")
    assert not any(held.get("peer_replies") or []), "a refused take told the holder"


def test_dispatcher_refusals_reach_no_workspace_op() -> None:
    called = {name: _case(name).get("op_calls") for name in NO_OP_CALL}
    assert all(calls == [] for calls in called.values()), f"refusals reached ops: {called}"
    found = _case("workspace_op_not_found").get("op_calls")
    assert found and found[0][0] == "pane_close", f"the not-found op calls are {found}"


def test_recordings_hold_no_refused_shape_or_bundled_name() -> None:
    _recorded()
    files = sorted(gaps.INPROCESS_DIR.glob("*.json"))
    hits = pilot_scan.scan_dirs(files)
    assert not hits, f"in-process recordings hold refused shapes: {hits}"
    texts = [(path.name, path.read_text()) for path in files]
    findings = rules_corpus.find_bundled_name_mentions_in_texts(
        texts, sorted(pilot_family.bundled_definition_names())
    )
    assert not findings, f"in-process recordings name bundled definitions: {findings}"
    assert all(json.loads(path.read_text()).get("name") == path.stem for path in files)


def _only_reply(case: dict[str, Any]) -> dict[str, Any]:
    replies = _last_replies(case)
    assert len(replies) == 1, f"{case.get('name')} answers {replies}, not one message"
    return replies[0]


def _item_ids(reply: dict[str, Any]) -> list[Any]:
    return [item.get("terminal_id") for item in reply.get("items") or []]


def test_list_and_hold_cases_are_in_the_case_table() -> None:
    _recorded()
    off_row = {
        name: gaps.LEDGER_KEYS.get(name)
        for name, (ledger_key, _answer) in LIST_AND_HOLD.items()
        if gaps.LEDGER_KEYS.get(name) != ledger_key
    }
    assert not off_row, f"cases absent from the ledger table or off their row: {off_row}"
    unset = [name for name in LIST_AND_HOLD_NAMES if name not in gaps.CASES]
    assert not unset, f"cases with no frames or setup in the case table: {unset}"


@pytest.mark.asyncio
@pytest.mark.parametrize("name", LIST_AND_HOLD_NAMES)
async def test_list_and_hold_case_rerecords_identically(name: str) -> None:
    committed = _case(name)
    fresh = await gaps.record_case(name)
    assert fresh == committed, f"a fresh in-process recording of {name} differs"


@pytest.mark.parametrize("name", LIST_AND_HOLD_NAMES)
def test_list_and_hold_case_answers_as_pinned(name: str) -> None:
    replies = _last_replies(_case(name))
    kind, field, value = LIST_AND_HOLD[name][1]
    found = [(reply.get("type"), field in reply, reply.get(field)) for reply in replies]
    assert (kind, True, value) in found, f"{name} answers {found}, not {kind} {field}={value!r}"


def test_list_pages_follow_the_cursor() -> None:
    first_case = _case("list_first_page")
    next_case = _case("list_next_page")
    assert first_case["frames"][-1].get("limit") == 1, f"first page frame {first_case['frames']}"
    assert "cursor" not in first_case["frames"][-1], "the first page frame sends a cursor"
    first = _only_reply(first_case)
    assert _item_ids(first) == [gaps.TERMINAL], f"the first page lists {_item_ids(first)}"
    assert first.get("next_cursor") == FIRST_CURSOR, f"the first page cursor is {first}"
    snapshot = {"daemon_epoch": golden.DAEMON_EPOCH, "seq": 0}
    assert first.get("snapshot") == snapshot, f"the first page snapshot is {first}"
    assert next_case["frames"][-1].get("cursor") == FIRST_CURSOR, (
        f"the next page frame does not send the first page's cursor: {next_case['frames']}"
    )
    following = _only_reply(next_case)
    listed = _item_ids(following)
    assert len(listed) == 1 and listed != [gaps.TERMINAL], f"the next page lists {listed}"
    assert "next_cursor" in following and following["next_cursor"] is None, (
        f"the last page carries a cursor: {following}"
    )
    assert "snapshot" in following and following["snapshot"] is None, (
        f"a cursor page carries a lifecycle snapshot: {following}"
    )


def test_states_filter_lists_only_the_matching_states() -> None:
    case = _case("list_states_match")
    assert case["frames"][-1].get("states") == ["exited"], f"states frame {case['frames']}"
    reply = _only_reply(case)
    states = [item.get("state") for item in reply.get("items") or []]
    assert states and set(states) == {"exited"}, f"the filtered page lists states {states}"
    paged = {*_item_ids(_only_reply(_case("list_first_page")))}
    paged |= {*_item_ids(_only_reply(_case("list_next_page")))}
    assert not paged & {*_item_ids(reply)}, f"a live row passed the exited filter: {reply}"


def test_page_too_large_answers_the_bare_error() -> None:
    reply = _only_reply(_case("list_page_too_large"))
    expected = {"type": "terminal_error", "code": "terminal_page_too_large", "request_id": "r1"}
    assert reply == expected, f"the oversized page answers {reply}"


def test_op_held_busy_answers_while_the_holder_waits() -> None:
    case = _case("workspace_op_busy_held")
    frames = case["frames"]
    assert [frame.get("op") for frame in frames] == ["pane.close"], f"busy frames {frames}"
    pane = frames[-1].get("pane")
    busy = _only_reply(case)
    assert busy == {
        "type": "workspace_error",
        "request_id": "r1",
        "code": "busy",
        "reason": f"Pane {pane} has a spawn in flight; retry",
    }, f"the op-held refusal is {busy}"
    peer = case.get("peer_replies") or []
    # One entry per case frame, then the holder's messages once the case releases its op.
    assert len(peer) == len(frames) + 1, f"the holder's replies are {peer}"
    assert peer[0] == [], f"the holder was answered before its op was released: {peer[0]}"
    released = [json.loads(text) for text in peer[-1]]
    assert [(reply.get("type"), reply.get("op")) for reply in released] == [
        ("workspace_op", "pane.split")
    ], f"the holder's answer after release is {released}"
    calls = case.get("op_calls") or []
    assert [call[0] for call in calls] == ["pane_split", "pane_close"], f"op calls {calls}"
    panes = [call[1]["kwargs"].get("pane") for call in calls]
    assert panes == [pane, pane], f"the held and refused ops address panes {panes}"
