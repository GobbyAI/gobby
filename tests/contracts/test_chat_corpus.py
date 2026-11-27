"""The chat_history corpus: the two chat history routes on the local and remote-files branches.

The routes are the ledger's ``GET`` and ``DELETE /api/chat/{conversation_id}/messages`` keys. A
local daemon reads and deletes the conversation's rows itself; the delete also sweeps the
conversation's attachments under the files home. A daemon in remote files mode forwards the delete
to the owning hub and deletes nothing locally, while its read still serves the local rows.

Seeded state reaches every local behaviour (seeded messages, attachment rows and their bytes under
the files home), so each of those needs a recorded case and no cannot-record row closes one. An
isolated recorder daemon cannot run in remote files mode: the bootstrap refuses a loopback hub in
that mode, and the owner forward ignores a proxy. The three remote-files behaviours are therefore
accounted for by one cannot-record row each in the family's policy file, with an owner, the source
lines that block the recording and the Python oracle the owner ports against; no case may show
one, and no case watches or reaches an owner hub. The route rows live in the family's policy
file, and the effective send policy must hold them. Every coverage test first requires the
family's cases, so none passes on an absent corpus. The family holds no CLI case.
"""

from __future__ import annotations

import json
import re
import uuid
from collections.abc import Callable, Mapping
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import httpx
import pytest

from tests.contracts import pilot_family, pilot_policy, pilot_scan
from tests.contracts.comms.credential_scan import find_credential_shapes

FAMILY = "chat_history"
PIN = ("chat_history", "CHAT_HISTORY")
FAMILY_POLICY = pilot_family.CONTRACTS_DIR / "family_policy" / f"{FAMILY}.json"
ROUTE = "/api/chat/{conversation_id}/messages"
GET_KEY = f"HTTP GET {ROUTE}"
DELETE_KEY = f"HTTP DELETE {ROUTE}"
HISTORY_KEYS = (GET_KEY, DELETE_KEY)
MESSAGES_TABLE = "chat_messages"
ATTACHMENTS_TABLE = "chat_attachments"
OWNER_CHANNEL = "provider_edge"
FILES_CHANNEL = "files_home_write"
# A pilot route the send policy admits for a request with no credential: the control that shows a
# refusal of a history route comes from the inventory and not from the probe request.
CONTROL_ROUTE = ("GET", "/api/tasks")
PROBE_ORIGIN = "http://127.0.0.1:60999"


def _cases() -> list[dict[str, Any]]:
    cases = pilot_family.family_cases(FAMILY)
    assert cases, f"the {FAMILY} corpus has no recorded case"
    return cases


def _history_rows() -> list[tuple[str, str]]:
    """The chat history HTTP ledger rows as (method, route), in ledger order."""
    rows = [
        (key.split(" ")[1], key.split(" ")[2])
        for key in pilot_family.ledger_keys()
        if key in HISTORY_KEYS
    ]
    assert len(rows) == len(HISTORY_KEYS), f"the ledger holds the chat history rows {rows}"
    return rows


def _family_document() -> Mapping[str, Any]:
    assert FAMILY_POLICY.is_file(), f"{FAMILY_POLICY.name} does not exist"
    document = json.loads(FAMILY_POLICY.read_text(encoding="utf-8"))
    assert isinstance(document, Mapping), f"{FAMILY_POLICY.name} is not a JSON object"
    return document


def _family_rows() -> list[Any]:
    """The family file's cannot-record rows as written, or none while the file does not exist."""
    if not FAMILY_POLICY.is_file():
        return []
    document = json.loads(FAMILY_POLICY.read_text(encoding="utf-8"))
    rows = document.get("cannot_record", []) if isinstance(document, Mapping) else []
    return rows if isinstance(rows, list) else [rows]


def _block_pairs(blocks: Any) -> set[tuple[str, str]]:
    if not isinstance(blocks, Mapping):
        return set()
    return {
        (str(pair.get("method")), str(pair.get("route")))
        for pairs in blocks.values()
        if isinstance(pairs, list)
        for pair in pairs
        if isinstance(pair, Mapping)
    }


def _probe(method: str, route: str) -> httpx.Request:
    path = route.replace("{conversation_id}", str(uuid.UUID(int=1)))
    return httpx.Request(method, f"{PROBE_ORIGIN}{path}")


def _send_refusal(method: str, route: str, run_root: Path) -> str | None:
    """Why the send policy refuses an uncredentialed probe of ``method`` ``route``, or None."""
    request = _probe(method, route)
    case = {"name": f"{FAMILY}_policy_probe", "family": FAMILY, "credential": "none"}
    try:
        pilot_policy.check_send(request, case=case, run_root=run_root, origin=PROBE_ORIGIN)
    except pilot_policy.SendRefusedError as error:
        return str(error)
    return None


def _response(case: Mapping[str, Any]) -> Mapping[str, Any]:
    response = case.get("response")
    return response if isinstance(response, Mapping) else {}


def _body(case: Mapping[str, Any]) -> Any:
    return _response(case).get("body")


def _query(case: Mapping[str, Any]) -> Mapping[str, Any]:
    request = case.get("request")
    query = request.get("query") if isinstance(request, Mapping) else None
    return query if isinstance(query, Mapping) else {}


def _request_path(case: Mapping[str, Any]) -> str:
    request = case.get("request")
    return str(request.get("path", "")) if isinstance(request, Mapping) else ""


def _int_query(case: Mapping[str, Any], name: str) -> int | None:
    value = _query(case).get(name)
    if isinstance(value, list) and len(value) == 1:
        value = value[0]
    try:
        return int(str(value)) if value is not None else None
    except ValueError:
        return None


def _effects(case: Mapping[str, Any], channel: str) -> list[Mapping[str, Any]]:
    return [
        effect
        for effect in case.get("side_effects", []) or []
        if isinstance(effect, Mapping) and effect.get("channel") == channel
    ]


def _recorded(effect: Mapping[str, Any]) -> list[Mapping[str, Any]]:
    return [item for item in effect.get("recorded", []) or [] if isinstance(item, Mapping)]


def _owner_requests(case: Mapping[str, Any]) -> list[Mapping[str, Any]]:
    """The recorded owner-hub requests that forward this case's own request."""
    method = str((case.get("request") or {}).get("method", ""))
    path = _request_path(case)
    return [
        item
        for effect in _effects(case, OWNER_CHANNEL)
        for item in _recorded(effect)
        if item.get("method") == method and item.get("path") == path
    ]


def _owner_captured_nothing(case: Mapping[str, Any]) -> bool:
    """Whether the case watched the owner edge and the daemon sent it nothing."""
    effects = _effects(case, OWNER_CHANNEL)
    return bool(effects) and not any(_recorded(effect) for effect in effects)


def _removed(case: Mapping[str, Any], table: str) -> int:
    return sum(1 for name, _row in pilot_family.recorded_rows(case, "removed") if name == table)


def _files_removed(case: Mapping[str, Any]) -> bool:
    return any(
        item.get("change") == "removed"
        for effect in _effects(case, FILES_CHANNEL)
        for item in _recorded(effect)
    )


def _remote_groups(cases: list[dict[str, Any]]) -> set[str]:
    """The groups whose delete forwarded its request to the owner hub."""
    return {
        str(case["group"])
        for case in cases
        if case.get("ledger_key") == DELETE_KEY and "group" in case and _owner_requests(case)
    }


def _is_remote(case: Mapping[str, Any], cases: list[dict[str, Any]]) -> bool:
    return "group" in case and str(case["group"]) in _remote_groups(cases)


def _messages(case: Mapping[str, Any]) -> list[Mapping[str, Any]] | None:
    body = _body(case)
    if not isinstance(body, Mapping) or set(body) != {"messages", "max_seq"}:
        return None
    messages = body.get("messages")
    if not isinstance(messages, list) or not all(isinstance(m, Mapping) for m in messages):
        return None
    return messages


def _seqs(messages: list[Mapping[str, Any]]) -> list[int]:
    return [m["seq"] for m in messages if isinstance(m.get("seq"), int)]


def _ordered_read(case: Mapping[str, Any]) -> bool:
    """A 200 read of at least one message, in ascending seq order, every row with its seq."""
    messages = _messages(case)
    if pilot_family.http_status(case) != 200 or not messages:
        return False
    seqs = _seqs(messages)
    return len(seqs) == len(messages) and seqs == sorted(set(seqs))


def _max_seq(case: Mapping[str, Any]) -> Any:
    body = _body(case)
    return body.get("max_seq") if isinstance(body, Mapping) else None


def _full_read(case: Mapping[str, Any]) -> bool:
    messages = _messages(case) or []
    return (
        _ordered_read(case)
        and not _int_query(case, "after_seq")
        and _int_query(case, "limit") is None
        and _max_seq(case) == _seqs(messages)[-1]
    )


def _paged_read(case: Mapping[str, Any]) -> bool:
    after, limit = _int_query(case, "after_seq"), _int_query(case, "limit")
    messages = _messages(case) or []
    seqs = _seqs(messages)
    max_seq = _max_seq(case)
    return (
        _ordered_read(case)
        and after is not None
        and after > 0
        and limit is not None
        and len(messages) == limit
        and all(seq > after for seq in seqs)
        and isinstance(max_seq, int)
        and max_seq > seqs[-1]
    )


def _deleted_count(case: Mapping[str, Any]) -> int | None:
    body = _body(case)
    if not isinstance(body, Mapping) or set(body) != {"deleted"}:
        return None
    count = body.get("deleted")
    return count if isinstance(count, int) else None


def _local_delete(case: Mapping[str, Any]) -> bool:
    count = _deleted_count(case)
    return (
        pilot_family.http_status(case) == 200
        and count is not None
        and count > 0
        and count == _removed(case, MESSAGES_TABLE)
        and not _owner_requests(case)
    )


def _cases_of(key: str, cases: list[dict[str, Any]], *, remote: bool) -> list[dict[str, Any]]:
    return [
        case
        for case in cases
        if case.get("ledger_key") == key and _is_remote(case, cases) is remote
    ]


@dataclass(frozen=True)
class Behaviour:
    """A behaviour the family must record: its name and the cases that show it."""

    item: str
    shows: Callable[[list[dict[str, Any]]], list[dict[str, Any]]]


BEHAVIOURS = (
    Behaviour(
        f"{GET_KEY} local read of the whole conversation",
        lambda cases: [c for c in _cases_of(GET_KEY, cases, remote=False) if _full_read(c)],
    ),
    Behaviour(
        f"{GET_KEY} local page after a seq with a limit",
        lambda cases: [c for c in _cases_of(GET_KEY, cases, remote=False) if _paged_read(c)],
    ),
    Behaviour(
        f"{GET_KEY} 422 for an out-of-range query",
        lambda cases: [
            c
            for c in cases
            if c.get("ledger_key") == GET_KEY and pilot_family.http_status(c) == 422
        ],
    ),
    Behaviour(
        f"{GET_KEY} remote-files read of the local rows with nothing forwarded",
        lambda cases: [
            c
            for c in _cases_of(GET_KEY, cases, remote=True)
            if _ordered_read(c) and _owner_captured_nothing(c)
        ],
    ),
    Behaviour(
        f"{DELETE_KEY} local delete of the conversation's messages",
        lambda cases: [c for c in _cases_of(DELETE_KEY, cases, remote=False) if _local_delete(c)],
    ),
    Behaviour(
        f"{DELETE_KEY} local sweep of the conversation's attachments",
        lambda cases: [
            c
            for c in _cases_of(DELETE_KEY, cases, remote=False)
            if _local_delete(c) and _removed(c, ATTACHMENTS_TABLE) > 0 and _files_removed(c)
        ],
    ),
    Behaviour(
        f"{DELETE_KEY} remote-files forward to the owner hub",
        lambda cases: [
            c
            for c in cases
            if c.get("ledger_key") == DELETE_KEY
            and pilot_family.http_status(c) == 200
            and _owner_requests(c)
            and _deleted_count(c) is not None
            and _removed(c, MESSAGES_TABLE) == 0
        ],
    ),
    Behaviour(
        f"{DELETE_KEY} remote-files owner refusal",
        lambda cases: [
            c
            for c in cases
            if c.get("ledger_key") == DELETE_KEY
            and (pilot_family.http_status(c) or 0) >= 400
            and _owner_requests(c)
            and _removed(c, MESSAGES_TABLE) == 0
        ],
    ),
)
# The remote-files behaviours: no isolated recorder daemon reaches them, so each is accounted for
# by one cannot-record row with an owner and never by a case.
REMOTE_ITEMS = frozenset(
    {
        f"{GET_KEY} remote-files read of the local rows with nothing forwarded",
        f"{DELETE_KEY} remote-files forward to the owner hub",
        f"{DELETE_KEY} remote-files owner refusal",
    }
)
# Seeded state reaches every other behaviour, so only a recorded case covers one.
MUST_RECORD = frozenset(behaviour.item for behaviour in BEHAVIOURS) - REMOTE_ITEMS
RECORDED = tuple(b for b in BEHAVIOURS if b.item in MUST_RECORD)
REMOTE = tuple(b for b in BEHAVIOURS if b.item in REMOTE_ITEMS)
# The source lines every remote row cites: the mode switch, the bootstrap's loopback refusal, the
# recorder's fixed local bootstrap and the owner forward's proxy-free client.
REMOTE_CITATIONS = (
    "src/gobby/files_home_http.py:47-50",
    "src/gobby/config/bootstrap.py:551-569",
    "tests/contracts/recorder_daemon_v3.py:157-170",
    "src/gobby/utils/daemon_client.py:175, :412, :455",
)
ORACLE_MARKER = "Python oracle:"
_ORACLE_TEST = re.compile(r"tests/[\w/]+\.py::test_\w+")


def test_chat_history_rows_are_held_by_the_effective_send_policy(tmp_path: Path) -> None:
    rows = _history_rows()
    document = _family_document()
    assert document.get("family") == FAMILY, f"{FAMILY_POLICY.name} names another family"
    family_pairs = _block_pairs(document.get("routes"))
    assert set(rows) <= family_pairs, f"{FAMILY_POLICY.name} routes miss {set(rows) - family_pairs}"
    pilot = pilot_policy.load_policy()
    in_pilot = set(rows) & _block_pairs(pilot.get("routes"))
    assert not in_pilot, f"the pilot inventory already lists {sorted(in_pilot)}"
    control = _send_refusal(*CONTROL_ROUTE, tmp_path)
    assert control is None, f"the send policy refuses the control probe: {control}"
    refused = {
        f"{method} {route}": why
        for method, route in rows
        if (why := _send_refusal(method, route, tmp_path))
    }
    assert not refused, f"the effective send policy refuses the chat history rows: {refused}"


def test_chat_history_family_declared_as_a_python_proxy_family() -> None:
    cases = _cases()
    declared = pilot_family.manifest().get("families", {}).get(FAMILY)
    assert declared == {"parity": "proxy", "origin": "python"}, (
        f"the manifest does not declare the {FAMILY} family as a python proxy family"
    )
    wrong = [c["name"] for c in cases if not str(c["name"]).startswith(f"{FAMILY}_")]
    assert not wrong, f"{FAMILY} cases outside the family prefix: {wrong}"


def test_chat_history_records_only_the_history_routes() -> None:
    outside = [
        str(case["name"])
        for case in _cases()
        if case.get("kind") != "http" or case.get("ledger_key") not in HISTORY_KEYS
    ]
    assert not outside, f"{FAMILY} cases on surfaces other than the chat history routes: {outside}"


def _rows_for(item: str) -> list[Mapping[str, Any]]:
    return [row for row in _family_rows() if isinstance(row, Mapping) and row.get("item") == item]


@pytest.mark.parametrize("behaviour", RECORDED, ids=[b.item for b in RECORDED])
def test_each_local_chat_history_behaviour_is_recorded(behaviour: Behaviour) -> None:
    shown = behaviour.shows(_cases())
    assert shown, f"no case records {behaviour.item}"


@pytest.mark.parametrize("behaviour", REMOTE, ids=[b.item for b in REMOTE])
def test_each_remote_files_behaviour_has_one_owned_cannot_record_row(behaviour: Behaviour) -> None:
    shown = [str(case["name"]) for case in behaviour.shows(_cases())]
    assert not shown, f"cases show {behaviour.item}, which only a cannot-record row accounts for"
    rows = _rows_for(behaviour.item)
    assert len(rows) == 1, f"{behaviour.item} has {len(rows)} cannot-record rows, not one"
    row = rows[0]
    assert str(row.get("owner", "")).strip(), f"{behaviour.item}: the row names no owner"
    reason = str(row.get("reason", ""))
    missing = [cited for cited in REMOTE_CITATIONS if cited not in reason]
    assert not missing, f"{behaviour.item}: the row's reason does not cite {missing}"
    oracle = reason.partition(ORACLE_MARKER)[2]
    assert oracle.strip(), f"{behaviour.item}: the row names no Python oracle"
    assert _ORACLE_TEST.search(oracle) or oracle.lstrip().startswith("none"), (
        f"{behaviour.item}: the row's oracle is neither a path::test name nor 'none'"
    )


def test_every_chat_history_behaviour_is_recorded_or_owned_by_a_row() -> None:
    cases = _cases()
    unaccounted = []
    for behaviour in BEHAVIOURS:
        recorded = bool(behaviour.shows(cases))
        owned = any(str(row.get("owner", "")).strip() for row in _rows_for(behaviour.item))
        if recorded == owned:
            unaccounted.append(f"{behaviour.item} (recorded={recorded}, row={owned})")
    assert not unaccounted, f"behaviours not accounted for exactly once: {unaccounted}"
    assert {b.item for b in BEHAVIOURS} == MUST_RECORD | REMOTE_ITEMS, "a behaviour is unlisted"


def test_no_case_watches_or_reaches_an_owner_hub() -> None:
    cases = _cases()
    watching = [str(case["name"]) for case in cases if _effects(case, OWNER_CHANNEL)]
    assert not watching, f"cases watch an owner hub no isolated daemon can reach: {watching}"
    assert not _remote_groups(cases), "a delete case records a request forwarded to an owner hub"


def test_family_cannot_record_rows_close_only_remote_files_behaviours() -> None:
    _cases()
    problems: list[str] = []
    for row in _family_rows():
        if not isinstance(row, Mapping):
            problems.append(f"{row!r}: not a row")
            continue
        blank = [
            key
            for key in ("item", "reason", "owner")
            if not isinstance(row.get(key), str) or not row[key].strip()
        ]
        if blank:
            problems.append(f"{row.get('item')!r}: the row needs {blank}")
        elif row["item"] in MUST_RECORD:
            problems.append(f"{row['item']}: a must-record behaviour has a cannot-record row")
        elif row["item"] not in REMOTE_ITEMS:
            problems.append(f"{row['item']}: the row names no remote-files behaviour")
    assert not problems, f"{FAMILY_POLICY.name} cannot-record rows: {problems}"


def test_chat_history_family_records_no_cli_case() -> None:
    cli = [
        str(case["name"])
        for case in _cases()
        if case.get("kind") == "cli" or str(case.get("ledger_key", "")).startswith("CLI ")
    ]
    assert not cli, f"{FAMILY} records CLI cases: {cli}"


def test_chat_history_cases_pinned() -> None:
    files = pilot_family.case_file_names(_cases())
    pinned = pilot_family.pin(*PIN)
    assert pinned is not None, f"the {FAMILY} pin module is absent"
    assert sorted(pinned) == sorted(files), f"the {FAMILY} pin differs from its case files"
    every = pilot_family.pin(None, "ALL")
    assert every is not None and set(files) <= set(every), f"{FAMILY} is not in the full pin"


def test_chat_history_cases_pass_pilot_lint() -> None:
    policy = pilot_policy.load_policy()
    problems = {
        str(case["name"]): found
        for case in _cases()
        if (found := pilot_scan.lint_pilot_case(case, policy=policy))
    }
    assert not problems, f"{FAMILY} cases break the pilot lint: {problems}"


def test_chat_history_bundled_name_scan() -> None:
    cases = _cases()
    assert pilot_family.bundled_definition_names(), "no bundled definition name was found"
    findings = pilot_family.bundled_name_findings(cases, (FAMILY,))
    assert not findings, f"{FAMILY} files name bundled definitions: {findings}"


def test_chat_history_files_hold_no_refused_or_credential_shape() -> None:
    cases = _cases()
    files = pilot_family.family_files(cases, (FAMILY,))
    hits = pilot_scan.scan_dirs(files)
    assert not hits, f"{FAMILY} files hold refused shapes: {hits}"
    shapes = [
        f"{path.name}: {shape}"
        for path in files
        for shape in find_credential_shapes(path.read_text(encoding="utf-8"))
    ]
    assert not shapes, f"{FAMILY} files hold credential shapes: {shapes}"
    checkout = str(pilot_family.REPO_ROOT)
    leaked = [str(case["name"]) for case in cases if checkout in json.dumps(case)]
    assert not leaked, f"{FAMILY} cases name the checkout: {leaked}"
