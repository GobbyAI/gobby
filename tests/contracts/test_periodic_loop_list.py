"""Census crosswalk for the periodic loop list.

``tests/contracts/periodic/loop_list.json`` is the single list of recurring Python work that the
Rust runner drives. These tests diff it against the runtime census
(``tests/contracts/runner_census.json``) in both directions. Every row set is derived from the
census itself; no census row is named here except the two accepted owner decisions pinned at the
end.

List shape the tests read:

- ``groups[]``: ``group``, ``segments[]``; each segment has ``segment`` and ``steps[]``; each step
  has ``step``, ``owner``, ``cut``, ``kind`` (``op`` or ``native``), ``cite``, ``census`` and
  ``reason``.
- ``rows[]``: the non-op rows, each with ``id``, ``owner``, ``cut``, ``kind`` (``service``,
  ``cron`` or ``retired``), ``cite``, ``census``, ``reason``, ``start_owner`` and ``stop_owner``.
- ``accepted_handoffs[]``: ``message`` (8 hex digits) and ``cite``, one per handoff an owner names.

``census`` is exactly one census key, or null with ``reason`` = ``{"code", "cite"}``, where the code
is one of ``config-gated``, ``cron-fired``, ``gone``, ``service`` or ``not-censused``.
A census key is ``kind|creator|target``: built from ``key`` for ``tasks`` and ``threads``, and taken
as is from a keyed ``outside_runner_lifecycle`` row. ``unobserved`` rows carry no key and are
``unobserved|<id>``; a keyless outside row is ``unobserved|<id>`` when it carries the ``id`` of an
unobserved row and ``outside|creator|target`` otherwise. A cite is ``path:line`` or
``path:start-end`` relative to the repository root.

A ``start_owner`` or ``stop_owner`` is one of: ``R2:construction`` or ``R2:<phase id>`` from
``runner_lifecycle.json``; ``R3:<slot>`` from ``RecoverySlot::name``; ``R5:<start entry>``;
``R6:<stop>``; ``no-successor``; ``retired``; or ``handoff:<message>`` naming an entry of
``accepted_handoffs``. The ``R2``, ``R3``, ``R5`` and ``R6`` prefixes are owner values of the
list's own data: the owners of runner construction, ordered recovery, the start list and the
ordered stop. They cite no document.
"""

from __future__ import annotations

import json
import re
from collections.abc import Iterator, Mapping
from dataclasses import dataclass
from pathlib import Path
from typing import Any

REPO = Path(__file__).resolve().parents[2]
LOOP_LIST_PATH = REPO / "tests" / "contracts" / "periodic" / "loop_list.json"
CENSUS_PATH = REPO / "tests" / "contracts" / "runner_census.json"
INVENTORY_PATH = REPO / "tests" / "contracts" / "runner_lifecycle.json"
RECOVERY_STEP_RS = REPO / "crates" / "gcore" / "src" / "recovery_step.rs"

STEP_KINDS = frozenset({"op", "native"})
ROW_KINDS = frozenset({"service", "cron", "retired"})
REASON_CODES = frozenset({"config-gated", "cron-fired", "gone", "service", "not-censused"})
CITE_RE = re.compile(
    r"^(?P<path>[A-Za-z0-9_./-]+):(?P<start>[1-9][0-9]*)(?:-(?P<end>[1-9][0-9]*))?$"
)
SNAKE_RE = re.compile(r"^[a-z][a-z0-9_]*$")
HANDOFF_RE = re.compile(r"^[0-9a-f]{8}$")
SLOT_NAME_RE = re.compile(r'Self::[A-Za-z]+ => "([a-z_]+)"')


@dataclass(frozen=True)
class Entry:
    """One loop-list step or non-op row, flattened with where it sits."""

    where: str
    kind: str
    group: str | None
    data: Mapping[str, Any]

    @property
    def is_step(self) -> bool:
        return self.group is not None


def _load_json(path: Path) -> dict[str, Any]:
    loaded = json.loads(path.read_text(encoding="utf-8"))
    assert isinstance(loaded, dict), f"{path} is not a JSON object"
    return loaded


def _loop_list() -> dict[str, Any]:
    """The loop list, or an empty one while it is not written yet, so the diff names every gap."""
    if not LOOP_LIST_PATH.exists():
        return {"groups": [], "rows": [], "accepted_handoffs": []}
    return _load_json(LOOP_LIST_PATH)


def _entries(loop_list: Mapping[str, Any]) -> Iterator[Entry]:
    for group in loop_list.get("groups", []):
        name = str(group.get("group"))
        for segment in group.get("segments", []):
            for step in segment.get("steps", []):
                where = f"{name}/{segment.get('segment')}/{step.get('step')}"
                yield Entry(where, str(step.get("kind")), name, step)
    for row in loop_list.get("rows", []):
        yield Entry(f"rows/{row.get('id')}", str(row.get("kind")), None, row)


def _dict_key(row: Mapping[str, Any]) -> str:
    key = row["key"]
    return f"{key['kind']}|{key['creator']}|{key['target']}"


def _outside_key(row: Mapping[str, Any]) -> str:
    """An outside row's census key: its ``key``, else its unobserved id, else creator and target."""
    if row.get("key"):
        return str(row["key"])
    if row.get("id"):
        return f"unobserved|{row['id']}"
    return f"outside|{row['creator']}|{row['target']}"


def _recurring_census_keys(census: Mapping[str, Any]) -> set[str]:
    """Census tasks that carry a cadence, plus the unobserved recurring rows."""
    keys = {_dict_key(task) for task in census["tasks"] if task["cadence"] is not None}
    keys |= {f"unobserved|{row['id']}" for row in census["unobserved"]}
    return keys


def _owner_bound_census_keys(census: Mapping[str, Any]) -> set[str]:
    """Rows that need a marked-worker start and stop owner: cadence-null tasks, unobserved rows,
    threads, and outside rows, keyed or not, that the census does not mark request-driven."""
    keys = {_dict_key(task) for task in census["tasks"] if task["cadence"] is None}
    keys |= {f"unobserved|{row['id']}" for row in census["unobserved"]}
    keys |= {_dict_key(thread) for thread in census["threads"]}
    keys |= {
        _outside_key(row)
        for row in census["outside_runner_lifecycle"]
        if row.get("request_driven") is not True
    }
    return keys


def _all_census_keys(census: Mapping[str, Any]) -> set[str]:
    keys = {_dict_key(task) for task in census["tasks"]}
    keys |= {_dict_key(thread) for thread in census["threads"]}
    keys |= {f"unobserved|{row['id']}" for row in census["unobserved"]}
    keys |= {_outside_key(row) for row in census["outside_runner_lifecycle"]}
    return keys


def _census_key_named(census: Mapping[str, Any], name: str) -> str:
    matches = [_dict_key(task) for task in census["tasks"] if name in task["names"]]
    assert len(matches) == 1, f"census names {name!r} on {len(matches)} task rows"
    return matches[0]


def _recovery_slots() -> set[str]:
    slots = set(SLOT_NAME_RE.findall(RECOVERY_STEP_RS.read_text(encoding="utf-8")))
    assert slots, f"no RecoverySlot names parsed from {RECOVERY_STEP_RS}"
    return slots


def _r2_phases() -> set[str]:
    return {str(phase["id"]) for phase in _load_json(INVENTORY_PATH)["phases"]}


def _cite_problem(cite: object) -> str | None:
    if not isinstance(cite, str):
        return f"cite {cite!r} is not a string"
    match = CITE_RE.match(cite)
    if match is None:
        return f"cite {cite!r} is not path:line or path:start-end"
    path = REPO / match["path"]
    if not path.is_file():
        return f"cite {cite!r} names no file"
    last = int(match["end"] or match["start"])
    if int(match["start"]) > last:
        return f"cite {cite!r} has a reversed range"
    if last > len(path.read_text(encoding="utf-8").splitlines()):
        return f"cite {cite!r} is past the end of the file"
    return None


def _owner_problem(owner: object, handoffs: set[str]) -> str | None:
    if not isinstance(owner, str) or not owner:
        return f"owner {owner!r} is missing"
    if owner in {"no-successor", "retired"}:
        return None
    prefix, _, ref = owner.partition(":")
    valid = {
        "R2": lambda: ref == "construction" or ref in _r2_phases(),
        "R3": lambda: ref in _recovery_slots(),
        "R5": lambda: bool(SNAKE_RE.match(ref)),
        "R6": lambda: bool(SNAKE_RE.match(ref)),
        "handoff": lambda: ref in handoffs,
    }
    check = valid.get(prefix)
    if check is None:
        return f"owner {owner!r} is not a start or stop owner form"
    if not check():
        return f"owner {owner!r} names no known {prefix} owner"
    return None


def _claims(entries: list[Entry]) -> dict[str, list[Entry]]:
    claims: dict[str, list[Entry]] = {}
    for entry in entries:
        census_key = entry.data.get("census")
        if isinstance(census_key, str):
            claims.setdefault(census_key, []).append(entry)
    return claims


def _handoffs(loop_list: Mapping[str, Any]) -> set[str]:
    return {
        str(handoff.get("message"))
        for handoff in loop_list.get("accepted_handoffs", [])
        if HANDOFF_RE.match(str(handoff.get("message")))
        and _cite_problem(handoff.get("cite")) is None
    }


def test_every_recurring_census_row_maps_to_loop_list_entries() -> None:
    census = _load_json(CENSUS_PATH)
    recurring = _recurring_census_keys(census)
    assert len(recurring) == 29, f"census recurring row count drifted: {len(recurring)}"
    claims = _claims(list(_entries(_loop_list())))
    unmapped = sorted(recurring - claims.keys())
    assert not unmapped, (
        f"Recurring census rows with no loop-list step or row ({len(unmapped)}): {unmapped}"
    )


def test_owner_bound_census_rows_name_marked_worker_start_and_stop_owners() -> None:
    census = _load_json(CENSUS_PATH)
    bound = _owner_bound_census_keys(census)
    loop_list = _loop_list()
    claims = _claims(list(_entries(loop_list)))
    handoffs = _handoffs(loop_list)
    problems: list[str] = []
    for census_key in sorted(bound):
        claimants = claims.get(census_key, [])
        if not claimants:
            problems.append(f"{census_key}: no loop-list step or row")
            continue
        for entry in claimants:
            if entry.is_step:
                continue
            for field in ("start_owner", "stop_owner"):
                problem = _owner_problem(entry.data.get(field), handoffs)
                if problem is not None:
                    problems.append(f"{census_key}: {entry.where} {field}: {problem}")
    assert not problems, (
        "Cadence-null, unobserved or service census rows without a marked-worker start and stop "
        f"owner ({len(problems)}): {problems}"
    )


def test_every_list_entry_maps_to_one_census_row_or_a_recorded_reason() -> None:
    census_keys = _all_census_keys(_load_json(CENSUS_PATH))
    loop_list = _loop_list()
    entries = list(_entries(loop_list))
    assert entries, "Loop list names no steps or rows."
    handoffs = _handoffs(loop_list)
    problems: list[str] = []
    for entry in entries:
        kinds = STEP_KINDS if entry.is_step else ROW_KINDS
        if entry.kind not in kinds:
            problems.append(f"{entry.where}: kind {entry.kind!r} not in {sorted(kinds)}")
        cite_problem = _cite_problem(entry.data.get("cite"))
        if cite_problem is not None:
            problems.append(f"{entry.where}: {cite_problem}")
        census_key = entry.data.get("census")
        reason = entry.data.get("reason")
        if census_key is None:
            if not isinstance(reason, Mapping) or reason.get("code") not in REASON_CODES:
                problems.append(f"{entry.where}: no census key and no recorded reason code")
            else:
                reason_cite = _cite_problem(reason.get("cite"))
                if reason_cite is not None:
                    problems.append(f"{entry.where}: reason {reason_cite}")
        elif census_key not in census_keys:
            problems.append(f"{entry.where}: census key {census_key!r} is not a census row")
        elif reason is not None:
            problems.append(f"{entry.where}: carries both a census key and a reason")
        if not entry.is_step:
            for field in ("start_owner", "stop_owner"):
                problem = _owner_problem(entry.data.get(field), handoffs)
                if problem is not None:
                    problems.append(f"{entry.where} {field}: {problem}")
    for census_key, claimants in sorted(_claims(entries).items()):
        step_groups = sorted({str(entry.group) for entry in claimants if entry.is_step})
        if len(step_groups) > 1:
            problems.append(f"{census_key}: one census loop split across groups {step_groups}")
    assert not problems, f"Loop-list entries that break the crosswalk ({len(problems)}): {problems}"


def test_generation_endpoint_health_has_its_accepted_start_entry() -> None:
    census_key = _census_key_named(_load_json(CENSUS_PATH), "generation-endpoint-health")
    claimants = _claims(list(_entries(_loop_list()))).get(census_key, [])
    assert [entry.where for entry in claimants if entry.is_step] == [], (
        "Generation endpoint health must have no loop-list group step."
    )
    starts = sorted(
        str(entry.data.get("start_owner")) for entry in claimants if entry.kind == "service"
    )
    assert starts == ["R5:generation_endpoint_health"], (
        f"Generation endpoint health is not started by its accepted start entry: {starts}"
    )


def test_bin_freshness_is_retired_with_no_step() -> None:
    census_key = _census_key_named(_load_json(CENSUS_PATH), "bin-freshness")
    claimants = _claims(list(_entries(_loop_list()))).get(census_key, [])
    kinds = sorted(entry.kind for entry in claimants)
    assert kinds == ["retired"], f"Bin freshness must be one retired row and no step: {kinds}"
