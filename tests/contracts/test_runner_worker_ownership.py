"""Pins that every runner lifecycle start and stop has exactly one worker owner (R5, #25954).

The ownership map (``runner_worker_ownership.json``) gives one row per id from four sources:

- the phases, tasks and services of the 1.1 inventory (``runner_lifecycle.json``);
- the six lifespan cites R0's census pins (``runner_census.json``, ``outside_runner_lifecycle``);
- the four create-time services R4 placed (rulings R4-H1) and the three lifespan-born or lazy
  services G4 placed;
- every call in ``shutdown_daemon_services`` and the module-local helpers it reaches.

Each row has one ``owner_kind``. A row whose kind is ``r5_start`` names the ``entry`` of the
compiled worker start list (``worker_start_list.json``) that starts it, and the set of those
entries equals the list's entries in both directions (rulings H3). A start-list entry with no
source id gets its own ``entry:<name>`` row. Sources are parsed with ``ast``; nothing is imported.
"""

from __future__ import annotations

import ast
import copy
import json
from collections import Counter
from pathlib import Path
from typing import Any

REPO = Path(__file__).resolve().parents[2]
SRC = REPO / "src" / "gobby"
CONTRACTS = REPO / "tests" / "contracts"
INVENTORY_PATH = CONTRACTS / "runner_lifecycle.json"
CENSUS_PATH = CONTRACTS / "runner_census.json"
OWNERSHIP_PATH = CONTRACTS / "runner_worker_ownership.json"
START_LIST_PATH = CONTRACTS / "worker_start_list.json"
SHUTDOWN_FILE = SRC / "runner_lifecycle_shutdown.py"
SHUTDOWN_ROOT = "shutdown_daemon_services"

OWNER_KINDS = {
    "r5_start",
    "lifespan",
    "construction",
    "r3_order",
    "r4_loop",
    "sigterm_shutdown",
    "none",
}
CONSTRUCTION_STOPS = {"sigterm_shutdown", "R6"}
ENTRY_PREFIX = "entry:"

# Rulings R4-H1: services that start inside GobbyRunner.create, with their start sites.
CREATE_TIME_SERVICES: dict[str, tuple[tuple[str, str], ...]] = {
    "create:config_revision_listen_and_poll": (
        ("config/runtime.py", "ConfigRuntime.start"),
        ("config/runtime.py", "ConfigRuntime._listen"),
        ("config/runtime.py", "ConfigRuntime._poll_revisions"),
    ),
    "create:message_processor_poll": (
        ("runner_init/services.py", "_build_message_processor"),
        ("sessions/processor_lifecycle.py", "ProcessorLifecycleMixin.start"),
    ),
    "create:embedding_lease_renewal": (
        ("runner_init/embedding_lease.py", "_ManagedEmbeddingLease.activate"),
        ("runner_init/embedding_lease.py", "_renew_embedding_lease"),
    ),
    "create:database_saturation_watchdog": (
        ("storage/concurrency_watchdog.py", "DatabaseSaturationWatchdog.start"),
    ),
}

# Rulings G4: services born with the lifespan's HookManager, or started lazily.
PLACED_SERVICES: dict[str, tuple[tuple[str, str], ...]] = {
    "placed:hook_health_monitor": (
        ("hooks/hook_manager.py", "HookManager.__init__"),
        ("hooks/health_monitor.py", "HealthMonitor.start"),
    ),
    "placed:evaluation_runtime": (
        ("workflows/evaluation_runtime.py", "WorkflowEvaluationRuntime.__init__"),
        ("workflows/evaluation_runtime.py", "WorkflowEvaluationRuntime.shutdown"),
    ),
    "placed:rule_allow_audit_writer": (
        ("telemetry/rule_allow_audit.py", "configure_rule_allow_audit"),
        ("telemetry/rule_allow_audit.py", "shutdown_rule_allow_audit"),
    ),
}

# Owner kinds the rulings fix for named rows: (owner_kind, entry for r5_start rows).
RULED_OWNERS: dict[str, tuple[str, str | None]] = {
    "create:config_revision_listen_and_poll": ("construction", None),
    "create:message_processor_poll": ("r5_start", "message_processor"),
    "create:embedding_lease_renewal": ("construction", None),
    "create:database_saturation_watchdog": ("construction", None),
    "placed:hook_health_monitor": ("lifespan", None),
    "placed:evaluation_runtime": ("lifespan", None),
    "placed:rule_allow_audit_writer": ("construction", None),
    "task:generation-endpoint-health": ("r5_start", "generation_endpoint_health"),
    "phase:communications_start": ("r3_order", None),
    "phase:hook_replay_barrier": ("r3_order", None),
    "phase:completion_subscriber_recovery": ("r3_order", None),
    "phase:agent_lifecycle_monitor": ("r3_order", None),
}

# Wrappers whose second argument names one shutdown step.
STEP_WRAPPERS = {"_best_effort", "_best_effort_sync"}
# Scheduling plumbing inside the helpers; it stops no service of its own.
PLUMBING_CALLEES = {
    "task.cancel",
    "task.add_done_callback",
    "task.exception",
    "owned.cancel",
    "owned.result",
    "owned.add_done_callback",
}
# Calls the shutdown walk must find, so that an empty or broken walk cannot pass.
SHUTDOWN_ANCHORS = {
    "shutdown:await:shutdown_daemon_services:send_hold_notice_if_restarting",
    "shutdown:call:shutdown_daemon_services:_close_http_admission",
    "shutdown:call:shutdown_daemon_services:runner.database.close",
    "shutdown:step:Graceful shutdown sequence",
}


def _load_json(path: Path) -> dict[str, Any]:
    if not path.is_file():
        return {}
    data: dict[str, Any] = json.loads(path.read_text(encoding="utf-8"))
    return data


def _ownership_rows() -> list[dict[str, Any]]:
    rows: list[dict[str, Any]] = _load_json(OWNERSHIP_PATH).get("rows", [])
    return rows


def _start_list() -> dict[str, Any]:
    return _load_json(START_LIST_PATH)


def _defines(relative: str, qualname: str) -> bool:
    """Whether ``src/gobby/<relative>`` defines ``qualname`` (a dotted class and def chain)."""
    scope: list[ast.stmt] = ast.parse((SRC / relative).read_text(encoding="utf-8")).body
    for part in qualname.split("."):
        found = next(
            (
                node
                for node in scope
                if isinstance(node, ast.ClassDef | ast.FunctionDef | ast.AsyncFunctionDef)
                and node.name == part
            ),
            None,
        )
        if found is None:
            return False
        scope = found.body
    return True


def _cited_ids(services: dict[str, tuple[tuple[str, str], ...]]) -> set[str]:
    missing = [
        f"{service_id}: src/gobby/{relative}::{qualname}"
        for service_id, cites in services.items()
        for relative, qualname in cites
        if not _defines(relative, qualname)
    ]
    assert not missing, f"start-site cites no longer resolve: {missing}"
    return set(services)


def _inventory_ids() -> set[str]:
    inventory = _load_json(INVENTORY_PATH)
    ids = {f"phase:{phase['id']}" for phase in inventory["phases"]}
    ids |= {f"task:{task['id']}" for task in inventory["tasks"]}
    ids |= {f"service:{service['id']}" for service in inventory["services"]}
    return ids


def _lifespan_ids() -> set[str]:
    census = _load_json(CENSUS_PATH)
    return {
        f"lifespan:{entry['cite']}" for entry in census["outside_runner_lifecycle"] if entry["cite"]
    }


def _dotted(node: ast.expr) -> str | None:
    if isinstance(node, ast.Name):
        return node.id
    if isinstance(node, ast.Attribute):
        base = _dotted(node.value)
        return f"{base}.{node.attr}" if base else None
    if isinstance(node, ast.Call):
        base = _dotted(node.func)
        return f"{base}()" if base else None
    return None


def _loop_labels(function: ast.AST) -> dict[int, list[str]]:
    """Expand an f-string step label over the literal tuple its ``for`` loop iterates."""
    labels: dict[int, list[str]] = {}
    for loop in ast.walk(function):
        if not (
            isinstance(loop, ast.For)
            and isinstance(loop.target, ast.Name)
            and isinstance(loop.iter, ast.Tuple)
            and all(isinstance(item, ast.Constant) for item in loop.iter.elts)
        ):
            continue
        variable = loop.target.id
        values = [str(item.value) for item in loop.iter.elts if isinstance(item, ast.Constant)]
        for node in ast.walk(loop):
            if not (
                isinstance(node, ast.Call)
                and _dotted(node.func) in STEP_WRAPPERS
                and len(node.args) > 1
                and isinstance(node.args[1], ast.JoinedStr)
            ):
                continue
            template = node.args[1]
            labels[id(node)] = [_render(template, variable, value) for value in values]
    return labels


def _render(template: ast.JoinedStr, variable: str, value: str) -> str:
    parts: list[str] = []
    for part in template.values:
        if isinstance(part, ast.Constant):
            parts.append(str(part.value))
        elif (
            isinstance(part, ast.FormattedValue)
            and isinstance(part.value, ast.Name)
            and part.value.id == variable
        ):
            parts.append(value)
        else:
            parts.append(ast.unparse(part))
    return "".join(parts)


def _shutdown_ids() -> set[str]:
    """Every call in ``shutdown_daemon_services`` and the module-local helpers it reaches.

    A ``_best_effort`` or ``_best_effort_sync`` call is one step, keyed by its label. Any other
    awaited call, and any call made as a statement, is keyed by its helper and callee. Logging,
    ``asyncio`` primitives and task-handle plumbing are not calls of their own.
    """
    tree = ast.parse(SHUTDOWN_FILE.read_text(encoding="utf-8"))
    functions = {
        node.name: node
        for node in tree.body
        if isinstance(node, ast.FunctionDef | ast.AsyncFunctionDef)
    }
    reached: list[str] = []
    pending = [SHUTDOWN_ROOT]
    while pending:
        name = pending.pop()
        if name in reached:
            continue
        reached.append(name)
        pending.extend(
            node.id
            for node in ast.walk(functions[name])
            if isinstance(node, ast.Name) and node.id in functions and node.id not in STEP_WRAPPERS
        )
    ids: set[str] = set()
    for name in reached:
        function = functions[name]
        expanded = _loop_labels(function)
        for node in ast.walk(function):
            if isinstance(node, ast.Call) and _dotted(node.func) in STEP_WRAPPERS:
                label = node.args[1]
                steps = expanded.get(id(node)) or [
                    str(label.value) if isinstance(label, ast.Constant) else ast.unparse(label)
                ]
                ids.update(f"shutdown:step:{step}" for step in steps)
                continue
            if isinstance(node, ast.Await) and isinstance(node.value, ast.Call):
                kind, callee = "await", _dotted(node.value.func)
            elif isinstance(node, ast.Expr) and isinstance(node.value, ast.Call):
                kind, callee = "call", _dotted(node.value.func)
            else:
                continue
            if (
                callee is None
                or callee in STEP_WRAPPERS
                or callee in PLUMBING_CALLEES
                or callee.startswith(("logger.", "asyncio."))
            ):
                continue
            ids.add(f"shutdown:{kind}:{name}:{callee}")
    missing_anchors = SHUTDOWN_ANCHORS - ids
    assert not missing_anchors, f"the shutdown walk lost its anchors: {sorted(missing_anchors)}"
    return ids


def _source_ids() -> set[str]:
    return (
        _inventory_ids()
        | _lifespan_ids()
        | _cited_ids(CREATE_TIME_SERVICES)
        | _cited_ids(PLACED_SERVICES)
        | _shutdown_ids()
    )


def _list_entries(start_list: dict[str, Any]) -> list[str]:
    entries: list[str] = start_list.get("entries", [])
    return entries


def _ownership_problems(
    rows: list[dict[str, Any]], start_list: dict[str, Any], source_ids: set[str]
) -> list[str]:
    """Every way the map and the list break the one-owner contract, as readable lines."""
    problems: list[str] = []
    counts = Counter(row.get("id") for row in rows)
    problems += [f"duplicate row: {row_id}" for row_id, n in sorted(counts.items()) if n > 1]
    problems += [f"no row: {row_id}" for row_id in sorted(source_ids - set(counts))]
    for row in rows:
        row_id = str(row.get("id"))
        kind = row.get("owner_kind")
        entry = row.get("entry")
        if row_id not in source_ids and not row_id.startswith(ENTRY_PREFIX):
            problems.append(f"row for no source id: {row_id}")
        if kind not in OWNER_KINDS:
            problems.append(f"unknown owner_kind {kind!r}: {row_id}")
        if kind == "none" and not row.get("reason"):
            problems.append(f"none row without a reason: {row_id}")
        if kind == "r5_start" and not entry:
            problems.append(f"r5_start row without an entry: {row_id}")
        if kind != "r5_start" and entry is not None:
            problems.append(f"entry on a {kind} row: {row_id}")
        if row_id.startswith(ENTRY_PREFIX) and (
            kind != "r5_start" or entry != row_id.removeprefix(ENTRY_PREFIX)
        ):
            problems.append(f"entry row that does not start its entry: {row_id}")
        if kind == "construction" and row.get("stop_owner") not in CONSTRUCTION_STOPS:
            problems.append(f"construction row without a stop: {row_id}")
    entries = _list_entries(start_list)
    problems += [
        f"duplicate list entry: {entry}" for entry, n in sorted(Counter(entries).items()) if n > 1
    ]
    started = {row.get("entry") for row in rows if row.get("owner_kind") == "r5_start"}
    problems += [
        f"r5_start entry not on the start list: {entry}"
        for entry in sorted(str(entry) for entry in started - set(entries))
    ]
    problems += [
        f"start-list entry with no r5_start row: {entry}"
        for entry in sorted(set(entries) - started)
    ]
    return problems


def _rows_by_id() -> dict[str, dict[str, Any]]:
    return {str(row.get("id")): row for row in _ownership_rows()}


def test_every_source_id_has_exactly_one_row() -> None:
    rows = _ownership_rows()
    counts = Counter(row.get("id") for row in rows)
    source_ids = _source_ids()
    missing = sorted(source_ids - set(counts))
    duplicated = sorted(str(row_id) for row_id, n in counts.items() if n > 1)
    unsourced = sorted(
        str(row_id)
        for row_id in counts
        if row_id not in source_ids and not str(row_id).startswith(ENTRY_PREFIX)
    )
    assert (missing, duplicated, unsourced) == ([], [], []), (
        f"{len(missing)} source ids have no row (first: {missing[:5]}); "
        f"duplicated: {duplicated}; rows for no source id: {unsourced}"
    )


def test_every_row_names_one_known_owner_kind_and_none_rows_give_a_reason() -> None:
    rows = _rows_by_id()
    unknown = sorted(
        row_id
        for row_id in _source_ids()
        if rows.get(row_id, {}).get("owner_kind") not in OWNER_KINDS
    )
    unreasoned = sorted(
        row_id
        for row_id, row in rows.items()
        if row.get("owner_kind") == "none" and not str(row.get("reason") or "").strip()
    )
    assert (unknown, unreasoned) == ([], []), (
        f"{len(unknown)} source ids have no known owner_kind (first: {unknown[:5]}); "
        f"none rows without a reason: {unreasoned}"
    )


def test_r5_start_entries_equal_the_compiled_start_list_in_both_directions() -> None:
    entries = _list_entries(_start_list())
    started = {
        str(row.get("entry")) for row in _ownership_rows() if row.get("owner_kind") == "r5_start"
    }
    assert entries, "worker_start_list.json lists no start entries"
    assert len(entries) == len(set(entries)), f"duplicate start entries: {entries}"
    assert (sorted(started - set(entries)), sorted(set(entries) - started)) == ([], []), (
        "r5_start entries off the list, and list entries with no r5_start row"
    )


def test_a_synthetic_extra_start_list_entry_breaks_the_contract() -> None:
    rows, start_list, source_ids = _ownership_rows(), _start_list(), _source_ids()
    assert _ownership_problems(rows, start_list, source_ids) == []
    widened = copy.deepcopy(start_list)
    widened["entries"] = [*_list_entries(widened), "synthetic_extra_entry"]
    assert _ownership_problems(rows, widened, source_ids) == [
        "start-list entry with no r5_start row: synthetic_extra_entry"
    ]


def test_a_synthetic_extra_r5_start_row_breaks_the_contract() -> None:
    rows, start_list, source_ids = _ownership_rows(), _start_list(), _source_ids()
    assert _ownership_problems(rows, start_list, source_ids) == []
    extra = {
        "id": f"{ENTRY_PREFIX}synthetic_extra_entry",
        "owner_kind": "r5_start",
        "entry": "synthetic_extra_entry",
    }
    assert _ownership_problems([*rows, extra], start_list, source_ids) == [
        "r5_start entry not on the start list: synthetic_extra_entry"
    ]


def test_every_construction_row_names_its_stop() -> None:
    rows = _rows_by_id()
    ruled = {row_id for row_id, (kind, _) in RULED_OWNERS.items() if kind == "construction"}
    construction = ruled | {
        row_id for row_id, row in rows.items() if row.get("owner_kind") == "construction"
    }
    unstopped = sorted(
        row_id
        for row_id in construction
        if rows.get(row_id, {}).get("stop_owner") not in CONSTRUCTION_STOPS
    )
    assert unstopped == [], (
        f"construction rows whose stop is not sigterm_shutdown or R6: {unstopped}"
    )


def test_rows_the_rulings_place_have_their_ruled_owner() -> None:
    rows = _rows_by_id()
    actual = {
        row_id: (rows.get(row_id, {}).get("owner_kind"), rows.get(row_id, {}).get("entry"))
        for row_id in RULED_OWNERS
    }
    assert actual == RULED_OWNERS


def test_every_shutdown_call_is_owned_by_the_sigterm_shutdown() -> None:
    rows = _rows_by_id()
    shutdown_ids = _shutdown_ids()
    other = sorted(
        row_id
        for row_id in shutdown_ids
        if rows.get(row_id, {}).get("owner_kind") != "sigterm_shutdown"
    )
    assert other == [], (
        f"{len(other)} of {len(shutdown_ids)} shutdown calls are not sigterm_shutdown rows "
        f"(first: {other[:5]})"
    )
