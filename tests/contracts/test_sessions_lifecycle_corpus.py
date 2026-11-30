"""Sessions lifecycle corpus contracts: the manifest, the loader, the cases and the waiver copy.

The committed manifest and cases are read through ``sessions_lifecycle_corpus.load_corpus``.
The case kinds and operations the manifest must declare are constants in this file, so editing
the committed JSON cannot relax them. Loader refusals and the recorder run against small
synthetic corpora written to ``tmp_path``, never against a copy of the committed corpus.

The committed cases are checked against ``REQUIRED_CASES`` (expiry steps, the expiry cycle and
loop, transcript processing, lineage, dropped surfaces and the remote-owner refusal): each
required id must be present with its declared kind and operation, must replay to its recorded
``expect``, and must change outcome when the production path it exercises is broken. That path
is derived here from the case's kind and operation (a dropped surface's from its surface), never
read from the case. A broken path is replaced in every loaded module that binds it (a class
method on its class). Each of those tests asserts the required-case floor before it checks
anything, so an empty corpus fails rather than passing vacuously.

``waivers_fixture.json`` is the fixture copy of the sessions waiver entries; it is validated
here through the parity waiver loader against the ledger inventory, and the real waiver manifest
is never read or changed.
"""

from __future__ import annotations

import contextlib
import importlib
import json
import os
import re
import sys
from collections.abc import Callable, Iterator
from pathlib import Path
from types import ModuleType, SimpleNamespace
from typing import Any, NoReturn, cast
from unittest import mock

import psutil
import pytest

import gobby.mcp_proxy.tools.sessions._terminal_handoff_delivery as handoff_delivery
import gobby.sessions.liveness_monitor as liveness_monitor
import gobby.sessions.terminal_binding as terminal_binding
import gobby.terminal_ownership as terminal_ownership
from gobby.sessions.handoff_shutdown import HANDOFF_IN_FLIGHT_MINUTES
from gobby.storage.sessions._constants import SESSION_REVIVAL_HORIZON_HOURS
from gobby.storage.terminals import Terminal
from scripts import parity_waivers
from tests.contracts import sessions_lifecycle_corpus
from tests.contracts.sessions_lifecycle_seed import synthetic_process_table

LAYER = "sessions_lifecycle"
SCHEMA_VERSION = 1
RECORD_ENV = "GOBBY_CORPUS_RECORD"
REPO_ROOT = Path(__file__).resolve().parents[2]
LEDGER_DIR = REPO_ROOT / "docs" / "contracts" / "parity-ledger-status.d"
# Every case kind of the family: the expiry, processing, lineage, drop and remote-owner kinds
# checked here and the handoff, web-chat, expire and fresh-session kinds the handoff corpus
# test checks.
CASE_KINDS = (
    "expiry",
    "processing",
    "lineage",
    "drop",
    "remote_owner",
    "set_handoff",
    "compact_delivery",
    "web_chat",
    "expire",
    "fresh_session",
)
# The operations each kind checked here must declare.
CORE_OPERATIONS: dict[str, tuple[str, ...]] = {
    "expiry": (
        "cycle_order",
        "cycle",
        "idle",
        "orphaned_handoff",
        "prune_workflows",
        "cleanup_state",
        "stale",
        "empty_expire",
        "empty_prune",
        "loop",
        "sweep",
    ),
    "processing": ("pending", "cycle", "loop"),
    "lineage": ("is_ancestor",),
    "drop": ("cli", "http", "mcp"),
    "remote_owner": ("cli_summarize",),
}


def _manifest() -> dict[str, Any]:
    return {
        "schema_version": SCHEMA_VERSION,
        "layer": LAYER,
        "case_kinds": list(CASE_KINDS),
        "operations": {kind: list(ops) for kind, ops in CORE_OPERATIONS.items()},
    }


def _lineage_case(case_id: str, **overrides: Any) -> dict[str, Any]:
    case: dict[str, Any] = {
        "id": case_id,
        "kind": "lineage",
        "operation": "is_ancestor",
        "sessions": [
            {"name": "synthetic-root", "parent": None},
            {"name": "synthetic-child", "parent": "synthetic-root"},
        ],
        "queries": [{"ancestor": "synthetic-root", "descendant": "synthetic-child"}],
    }
    case.update(overrides)
    return case


def _drop_case(case_id: str, **overrides: Any) -> dict[str, Any]:
    case: dict[str, Any] = {
        "id": case_id,
        "kind": "drop",
        "operation": "mcp",
        "surface": "MCP gobby-sessions:set_title",
        "decision": "#1",
    }
    case.update(overrides)
    return case


def _write_corpus(
    root: Path,
    files: dict[str, list[dict[str, Any]]],
    *,
    manifest_overrides: dict[str, Any] | None = None,
) -> Path:
    """Write a synthetic corpus: a manifest and the given case files."""
    corpus = root / LAYER
    (corpus / "cases").mkdir(parents=True)
    manifest = _manifest()
    manifest.update(manifest_overrides or {})
    (corpus / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
    for name, cases in files.items():
        (corpus / "cases" / name).write_text(json.dumps({"cases": cases}, indent=2) + "\n")
    return corpus


def _committed_manifest() -> dict[str, Any]:
    manifest, _cases = sessions_lifecycle_corpus.load_corpus(sessions_lifecycle_corpus.CORPUS_DIR)
    return manifest


def test_committed_manifest_names_its_layer_and_schema_version() -> None:
    manifest = _committed_manifest()
    assert (manifest.get("layer"), manifest.get("schema_version")) == (LAYER, SCHEMA_VERSION), (
        "the committed manifest must name its layer and the loader's schema version"
    )
    assert sessions_lifecycle_corpus.SCHEMA_VERSION == SCHEMA_VERSION


def test_committed_manifest_declares_every_case_kind() -> None:
    kinds = _committed_manifest().get("case_kinds", [])
    assert sorted(kinds) == sorted(CASE_KINDS), (
        f"the committed manifest's case kinds {kinds} differ from {list(CASE_KINDS)}"
    )


def test_committed_manifest_declares_the_core_operations() -> None:
    declared = _committed_manifest().get("operations", {})
    missing = {
        kind: sorted(set(ops) - set(declared.get(kind, [])))
        for kind, ops in CORE_OPERATIONS.items()
        if set(ops) - set(declared.get(kind, []))
    }
    assert not missing, f"the committed manifest lacks operations {missing}"


def test_loader_returns_cases_in_file_then_list_order(tmp_path: Path) -> None:
    corpus = _write_corpus(
        tmp_path,
        {
            "b_drop.json": [_drop_case("drop_probe")],
            "a_lineage.json": [_lineage_case("lineage_first"), _lineage_case("lineage_second")],
        },
    )
    manifest, cases = sessions_lifecycle_corpus.load_corpus(corpus)
    assert [case.get("id") for case in cases] == [
        "lineage_first",
        "lineage_second",
        "drop_probe",
    ], "the loader must return cases sorted by file name, then in list order"
    assert manifest.get("layer") == LAYER, "the loader must return the manifest it read"


# Each refusal: (case overrides, manifest overrides, the offender the error must name).
REFUSALS: dict[str, tuple[dict[str, Any], dict[str, Any], str]] = {
    "stale_schema_version": ({}, {"schema_version": SCHEMA_VERSION + 1}, "schema_version"),
    "other_layer": ({}, {"layer": "sessions_transcripts"}, "sessions_transcripts"),
    "unknown_case_kind": ({"kind": "rename_session"}, {}, "rename_session"),
    "unknown_operation": ({"operation": "renumber_refs"}, {}, "renumber_refs"),
    "drop_case_with_native_expectation": ({"native": {"status": 404}}, {}, "native"),
    "drop_case_without_surface": ({"surface": None}, {}, "surface"),
}


@pytest.mark.parametrize("refusal", sorted(REFUSALS))
def test_loader_refuses_an_invalid_corpus(tmp_path: Path, refusal: str) -> None:
    case_overrides, manifest_overrides, offender = REFUSALS[refusal]
    case = _drop_case("drop_case", **case_overrides)
    if case.get("surface") is None:
        case.pop("surface")
    corpus = _write_corpus(tmp_path, {"cases.json": [case]}, manifest_overrides=manifest_overrides)
    with pytest.raises(ValueError, match=offender):
        sessions_lifecycle_corpus.load_corpus(corpus)


def test_loader_refuses_a_duplicate_case_id(tmp_path: Path) -> None:
    corpus = _write_corpus(
        tmp_path,
        {"a.json": [_lineage_case("lineage_twice")], "b.json": [_drop_case("lineage_twice")]},
    )
    with pytest.raises(ValueError, match="lineage_twice"):
        sessions_lifecycle_corpus.load_corpus(corpus)


def test_record_corpus_fills_expect_only_under_the_record_flag(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    corpus = _write_corpus(tmp_path, {"cases.json": [_lineage_case("lineage_probe")]})
    case_file = corpus / "cases" / "cases.json"
    before = case_file.read_bytes()

    monkeypatch.delenv(RECORD_ENV, raising=False)
    sessions_lifecycle_corpus.record_corpus(corpus)
    unchanged = case_file.read_bytes() == before

    monkeypatch.setenv(RECORD_ENV, "1")
    sessions_lifecycle_corpus.record_corpus(corpus)
    recorded = json.loads(case_file.read_text())["cases"][0].get("expect")

    assert unchanged, "record_corpus must not write a case file without the record flag"
    assert recorded, "record_corpus must fill the case's expect block under the record flag"
    _manifest_read, cases = sessions_lifecycle_corpus.load_corpus(corpus)
    assert recorded == sessions_lifecycle_corpus.replay_case(cases[0]), (
        "the recorded expect block must equal a fresh replay of the case"
    )


def _required(kind: str, operation: str, **fields: str) -> dict[str, str]:
    return {"kind": kind, "operation": operation, **fields}


CLI_SUMMARIZE_WAIVER = "sessions.cli-summarize.remote-owner-served"
# Each dropped surface, an exact ledger key, with the decision that drops it. A ledger row that
# records the drop must name the same decision; the two CLI verbs' rows still read proxied, so
# for them this table is the only record the drop case is checked against.
DROP_DECISIONS = {
    "CLI gobby sessions renumber": "#25253",
    "CLI gobby sessions backfill-context-windows": "#25253",
    "HTTP POST /api/sessions/{session_id}/rename": "#25485",
    "MCP gobby-sessions:set_title": "#25485",
}
LEDGER_DROPPED = "dropped by decision "
_DECISION = re.compile(r"#[1-9][0-9]*")
# Each required case id with the attributes its committed case must carry.
REQUIRED_CASES: dict[str, dict[str, str]] = {
    "expiry_cycle_step_order": _required("expiry", "cycle_order"),
    "expiry_cycle_on_seeded_rows": _required("expiry", "cycle"),
    "expiry_idle_inactive_active": _required("expiry", "idle"),
    "expiry_orphaned_handoff_released_terminals": _required("expiry", "orphaned_handoff"),
    "expiry_prune_compact_workflow_instances": _required("expiry", "prune_workflows"),
    "expiry_cleanup_expired_session_state": _required("expiry", "cleanup_state"),
    "expiry_cleanup_keeps_live_operator_hold": _required("expiry", "cleanup_state"),
    "expiry_stale_sessions_thresholds": _required("expiry", "stale"),
    "expiry_stale_unvouched_synthetic_pid": _required("expiry", "stale"),
    "expiry_empty_sessions": _required("expiry", "empty_expire"),
    "expiry_prune_empty_keeps_retained": _required("expiry", "empty_prune"),
    "expiry_loop_interval_and_hub_sweep": _required("expiry", "loop"),
    "expiry_loop_machine_local_only": _required("expiry", "loop"),
    "expiry_sweep_continues_after_step_failure": _required("expiry", "sweep"),
    "processing_pending_page_order": _required("processing", "pending"),
    "processing_cycle_outcomes": _required("processing", "cycle"),
    "processing_cycle_cursor_wrap": _required("processing", "cycle"),
    "processing_loop_interval": _required("processing", "loop"),
    "lineage_parent": _required("lineage", "is_ancestor"),
    "lineage_deeper_ancestor": _required("lineage", "is_ancestor"),
    "lineage_self": _required("lineage", "is_ancestor"),
    "lineage_unrelated": _required("lineage", "is_ancestor"),
    "lineage_parent_cycle": _required("lineage", "is_ancestor"),
    "drop_cli_sessions_renumber": _required("drop", "cli", surface="CLI gobby sessions renumber"),
    "drop_cli_sessions_backfill_context_windows": _required(
        "drop", "cli", surface="CLI gobby sessions backfill-context-windows"
    ),
    "drop_http_session_rename": _required(
        "drop", "http", surface="HTTP POST /api/sessions/{session_id}/rename"
    ),
    "drop_mcp_set_title": _required("drop", "mcp", surface="MCP gobby-sessions:set_title"),
    "remote_owner_cli_summarize": _required("remote_owner", "cli_summarize"),
}
# The relation each lineage case's every query must hold in its seeded parent chain.
LINEAGE_RELATIONS = {
    "lineage_parent": "parent",
    "lineage_deeper_ancestor": "deeper",
    "lineage_self": "self",
    "lineage_unrelated": "unrelated",
    "lineage_parent_cycle": "cycle",
}
_STORE = "gobby.storage.session_lifecycle"
_MANAGER = ("gobby.sessions.lifecycle", "SessionLifecycleManager")
# Production paths broken per (kind, operation), as (module, attribute) pairs. A dotted
# attribute names a method on a class.
OPERATION_SEAMS: dict[tuple[str, str], tuple[str, str]] = {
    ("expiry", "cycle_order"): (_MANAGER[0], f"{_MANAGER[1]}._expire_stale_sessions"),
    ("expiry", "cycle"): (_MANAGER[0], f"{_MANAGER[1]}._expire_stale_sessions"),
    ("expiry", "idle"): (_STORE, "idle_inactive_active_sessions"),
    ("expiry", "orphaned_handoff"): (_STORE, "expire_orphaned_handoff_sessions"),
    ("expiry", "prune_workflows"): (_STORE, "prune_stale_compact_workflow_instances"),
    ("expiry", "cleanup_state"): (_STORE, "cleanup_expired_session_state"),
    ("expiry", "stale"): (_STORE, "expire_stale_sessions"),
    ("expiry", "empty_expire"): (_STORE, "expire_empty_sessions"),
    ("expiry", "empty_prune"): (_STORE, "prune_empty_sessions"),
    ("expiry", "loop"): (_MANAGER[0], f"{_MANAGER[1]}._expire_loop"),
    ("expiry", "sweep"): (_MANAGER[0], f"{_MANAGER[1]}._sweep_shared_rows"),
    ("processing", "pending"): (
        "gobby.storage.sessions._transcript",
        "_TranscriptMixin.get_pending_transcript_sessions",
    ),
    ("processing", "cycle"): (
        "gobby.sessions.transcript_processing",
        "TranscriptProcessingMixin._process_pending_transcripts",
    ),
    ("processing", "loop"): (_MANAGER[0], f"{_MANAGER[1]}._process_loop"),
    ("lineage", "is_ancestor"): (
        "gobby.storage.sessions._lineage_discovery",
        "_LineageDiscoveryMixin.is_ancestor",
    ),
    ("remote_owner", "cli_summarize"): (
        "gobby.sessions.machine_scope",
        "require_local_session_ownership",
    ),
}
# A dropped surface's Python path: the verb's storage or repair call, or the registration a
# dropped route or tool would have joined.
DROP_SEAMS: dict[str, tuple[str, str]] = {
    "CLI gobby sessions renumber": (
        "gobby.storage.sessions._renumber",
        "_RenumberMixin.renumber_project_sessions",
    ),
    "CLI gobby sessions backfill-context-windows": (
        "gobby.sessions.context_usage",
        "backfill_session_context_windows",
    ),
    "HTTP POST /api/sessions/{session_id}/rename": (
        "gobby.servers.routes.sessions",
        "create_sessions_router",
    ),
    "MCP gobby-sessions:set_title": (
        "gobby.mcp_proxy.tools.sessions._factory",
        "create_session_messages_registry",
    ),
}
# The expiry cycle's calls in Python's order: session manager steps and the module-level
# foreign steps between stale expiry and the empty-session steps.
EXPIRY_CYCLE_METHODS = (
    "idle_inactive_active_sessions",
    "expire_orphaned_handoff_sessions",
    "prune_stale_compact_workflow_instances",
    "cleanup_expired_session_state",
    "expire_stale_sessions",
    "retire_expired_session_hook_effects",
    "prune_startup_marks",
    "prune_thread_hosts",
    "expire_empty_sessions",
    "prune_empty_sessions",
)
# Text no recorded lifecycle answer contains, so a broken path cannot pass as recorded output.
BROKEN_PATH = "corpus reach check: production path broken"


class _PathBrokenError(BaseException):
    """Raised by a production path the reach check has broken.

    It derives from ``BaseException`` so no ``except Exception`` handler in the lifecycle sweep
    can swallow it and hide that the broken path ran.
    """


def _broken(*_args: object, **_kwargs: object) -> NoReturn:
    raise _PathBrokenError(BROKEN_PATH)


def _committed_cases_by_id() -> dict[str, dict[str, Any]]:
    _manifest_read, cases = sessions_lifecycle_corpus.load_corpus(
        sessions_lifecycle_corpus.CORPUS_DIR
    )
    return {str(case["id"]): case for case in cases}


def _required_cases(
    required: dict[str, dict[str, str]] = REQUIRED_CASES,
) -> dict[str, dict[str, Any]]:
    """The committed ``required`` cases, after asserting every required id is present."""
    committed = _committed_cases_by_id()
    missing = sorted(set(required) - set(committed))
    assert not missing, f"{len(missing)} required lifecycle cases are missing: {missing}"
    return {case_id: committed[case_id] for case_id in required}


def _seam(case: dict[str, Any]) -> tuple[object, str]:
    """The ``(owner, attribute)`` a case's kind and operation, or dropped surface, exercise."""
    kind = str(case.get("kind"))
    if kind == "drop":
        module_name, dotted = DROP_SEAMS[str(case.get("surface"))]
    else:
        module_name, dotted = OPERATION_SEAMS[(kind, str(case.get("operation")))]
    owner: object = importlib.import_module(module_name)
    *classes, attribute = dotted.split(".")
    for name in classes:
        owner = getattr(owner, name)
    return owner, attribute


@contextlib.contextmanager
def _path_broken(owner: object, attribute: str) -> Iterator[None]:
    """Break ``owner.attribute``; a module function is broken in every module that binds it."""
    with contextlib.ExitStack() as stack:
        if isinstance(owner, type):
            stack.enter_context(mock.patch.object(owner, attribute, _broken))
        else:
            original = getattr(owner, attribute)
            for module in list(sys.modules.values()):
                if getattr(module, "__dict__", {}).get(attribute) is original:
                    stack.enter_context(mock.patch.object(module, attribute, _broken))
        yield


def _outcome(case: dict[str, Any]) -> object:
    try:
        return sessions_lifecycle_corpus.replay_case(case)
    except _PathBrokenError:
        return BROKEN_PATH


def test_committed_corpus_carries_the_required_cases() -> None:
    cases = _required_cases()
    wrong = [
        f"{case_id}: {field} {cases[case_id].get(field)!r} is not {value!r}"
        for case_id, fields in REQUIRED_CASES.items()
        for field, value in fields.items()
        if cases[case_id].get(field) != value
    ]
    assert not wrong, f"required lifecycle cases with the wrong attributes: {wrong}"


def test_required_cases_replay_to_their_recorded_expect() -> None:
    mismatched = [
        case_id
        for case_id, case in _required_cases().items()
        if "expect" not in case or sessions_lifecycle_corpus.replay_case(case) != case["expect"]
    ]
    assert not mismatched, f"required lifecycle cases that do not replay: {mismatched}"


def test_required_cases_change_outcome_when_their_path_is_broken() -> None:
    cases = _required_cases()
    # Import the recorder before any path is broken, so a name it binds at import time is the
    # real one once the patch is undone.
    importlib.import_module("tests.contracts.sessions_lifecycle_recorder")
    unreached: list[str] = []
    for case_id, case in cases.items():
        owner, attribute = _seam(case)
        with _path_broken(owner, attribute):
            if _outcome(case) != BROKEN_PATH:
                unreached.append(f"{case_id}: outcome unchanged with {attribute} broken")
    assert not unreached, f"required lifecycle cases that never reach their path: {unreached}"


def test_expiry_cycle_records_python_step_order_and_thresholds() -> None:
    case = _required_cases()["expiry_cycle_step_order"]
    config = case.get("config", {})
    calls = case.get("expect", {}).get("calls", [])
    assert [call.get("method") for call in calls] == list(EXPIRY_CYCLE_METHODS), (
        "the expiry cycle must record Python's steps in Python's order"
    )
    thresholds = {
        call["method"]: call.get("kwargs") for call in calls if call.get("kwargs") is not None
    }
    assert thresholds == {
        "idle_inactive_active_sessions": {
            "timeout_minutes": config.get("active_session_pause_minutes")
        },
        "expire_orphaned_handoff_sessions": {"timeout_minutes": HANDOFF_IN_FLIGHT_MINUTES},
        "prune_stale_compact_workflow_instances": {
            "retention_hours": SESSION_REVIVAL_HORIZON_HOURS
        },
        "cleanup_expired_session_state": {},
        "expire_stale_sessions": {"timeout_hours": config.get("stale_session_timeout_hours")},
        "retire_expired_session_hook_effects": {},
        "prune_startup_marks": {},
        "prune_thread_hosts": {},
        "expire_empty_sessions": {"timeout_hours": 2},
        "prune_empty_sessions": {"min_age_hours": 1},
    }, "the expiry cycle must pass Python's thresholds, the configured ones from the case"


def _relation(parents: dict[str, str | None], ancestor: str, descendant: str) -> str:
    """How ``ancestor`` relates to ``descendant`` in a seeded parent map."""
    if ancestor == descendant:
        return "self"
    current, depth, seen = descendant, 0, {descendant}
    while (parent := parents.get(current)) is not None:
        depth += 1
        if parent == ancestor:
            return "parent" if depth == 1 else "deeper"
        if parent in seen:
            return "cycle"
        seen.add(parent)
        current = parent
    return "unrelated"


def test_lineage_cases_seed_their_relation() -> None:
    cases = _required_cases()
    wrong: list[str] = []
    for case_id, relation in LINEAGE_RELATIONS.items():
        case = cases[case_id]
        parents = {str(row["name"]): row.get("parent") for row in case.get("sessions", [])}
        queries = case.get("queries", [])
        found = [_relation(parents, str(q["ancestor"]), str(q["descendant"])) for q in queries]
        if not queries or any(item != relation for item in found):
            wrong.append(f"{case_id}: queries relate as {found}, not {relation!r}")
    assert not wrong, f"lineage cases off their seeded relation: {wrong}"


# Above the largest pid any supported host can allocate, so no seeded pid names a process.
MAX_HOST_PID = 4_194_304
# The stale-expiry row whose pid is live but recorded with another start time.
UNVOUCHED_CASE, UNVOUCHED_ROW = "expiry_stale_unvouched_synthetic_pid", "synthetic-unvouched-pid"


def test_unvouched_pid_case_seeds_a_live_synthetic_process_with_another_identity() -> None:
    case = _required_cases()[UNVOUCHED_CASE]
    processes = {entry.get("pid"): entry.get("create_time") for entry in case.get("processes", [])}
    rows = {str(row.get("name")): row for row in case.get("sessions", [])}
    context = rows.get(UNVOUCHED_ROW, {}).get("terminal_context") or {}
    pid = context.get("parent_pid")
    assert isinstance(pid, int) and pid > MAX_HOST_PID, f"unvouched row pid {pid!r}"
    assert pid in processes and processes[pid] != context.get("parent_create_time"), (
        f"unvouched row {context} must name a live synthetic process {processes} whose start "
        "time differs from the recorded one"
    )
    pids = [(row.get("terminal_context") or {}).get("parent_pid") for row in rows.values()]
    assert all(isinstance(item, int) and item > MAX_HOST_PID for item in pids), (
        f"seeded pids {pids} must all be synthetic pids above {MAX_HOST_PID}"
    )


# A declared synthetic seat process, and the pid of one no case declares.
SEAT_PID, SEAT_STARTED, UNDECLARED_PID = MAX_HOST_PID + 101, 7.0, MAX_HOST_PID + 102


def _seat(pid: int, started: float) -> SimpleNamespace:
    return SimpleNamespace(terminal_context={"parent_pid": pid, "parent_create_time": started})


def _bound(module: ModuleType, name: str) -> Callable[..., Any]:
    """The callable ``module`` binds as ``name``, as its own code reads it."""
    bound: object = vars(module)[name]
    assert callable(bound), f"{module.__name__}.{name} is not callable"
    return bound


def _foreground_answers(session: SimpleNamespace) -> dict[str, object]:
    """The foreground-ownership answer at each production binding, with real factories passed."""
    return {
        "terminal_ownership": terminal_ownership.inspect_foreground_ownership(
            session,
            process_factory=psutil.Process,
            process_group_factory=os.getpgid,
            foreground_group_factory=terminal_ownership.foreground_process_group,
        ).state,
        "liveness_monitor": _bound(liveness_monitor, "inspect_foreground_ownership")(session).state,
        "seat_left": terminal_ownership.recorded_seat_left(session),
        "delivery_seat_left": _bound(handoff_delivery, "recorded_seat_left")(session),
    }


@pytest.mark.parametrize(
    ("session", "state", "seat_left"),
    [
        (_seat(SEAT_PID, SEAT_STARTED), terminal_ownership.OwnershipState.OWNED, False),
        (_seat(SEAT_PID, SEAT_STARTED + 5), terminal_ownership.OwnershipState.OWNERLESS, True),
        (_seat(UNDECLARED_PID, SEAT_STARTED), terminal_ownership.OwnershipState.OWNERLESS, True),
    ],
    ids=["declared_identity", "mismatching_identity", "undeclared_pid"],
)
def test_synthetic_process_table_answers_the_foreground_probe_at_every_binding(
    session: SimpleNamespace, state: terminal_ownership.OwnershipState, seat_left: bool
) -> None:
    original = terminal_ownership.inspect_foreground_ownership
    case = {"processes": [{"pid": SEAT_PID, "create_time": SEAT_STARTED}]}
    with synthetic_process_table(case):
        answers = _foreground_answers(session)
    assert answers == {
        "terminal_ownership": state,
        "liveness_monitor": state,
        "seat_left": seat_left,
        "delivery_seat_left": seat_left,
    }, f"foreground answers {answers} off the synthetic table"
    assert terminal_ownership.inspect_foreground_ownership is original, (
        "the foreground probe must be restored when the table closes"
    )


# A declared process with no optional fields.
BARE_PID = MAX_HOST_PID + 103


def _foreground_process(session: SimpleNamespace) -> Any:
    """The process the ownership probe returns as OWNED, as terminal binding asks for it."""
    inspection = terminal_ownership.inspect_foreground_ownership(
        session,
        process_factory=psutil.Process,
        process_group_factory=os.getpgid,
        foreground_group_factory=terminal_ownership.foreground_process_group,
    )
    assert inspection.state == terminal_ownership.OwnershipState.OWNED, (
        f"declared seat {session.terminal_context} is not owned: {inspection}"
    )
    return inspection.process


def test_synthetic_process_table_answers_terminal_binding() -> None:
    original = terminal_ownership.foreground_process_group
    seat = {
        "pid": SEAT_PID,
        "create_time": SEAT_STARTED,
        "name": "synthetic-cli",
        "cmdline": ["synthetic-cli", "--resume"],
        "environ": {"GOBBY_TERMINAL_ID": "synthetic-terminal"},
        "tty": "/dev/ttys-synthetic",
    }
    case = {"processes": [seat, {"pid": BARE_PID, "create_time": SEAT_STARTED}]}
    shell = cast(Terminal, SimpleNamespace(process={"pgid": SEAT_PID}))
    undeclared_shell = cast(Terminal, SimpleNamespace(process={"pgid": UNDECLARED_PID}))
    with synthetic_process_table(case):
        # Terminal binding reads the CLI it binds from the ownership probe, with real factories.
        owned = _foreground_process(_seat(SEAT_PID, SEAT_STARTED))
        bare = _foreground_process(_seat(BARE_PID, SEAT_STARTED))
        answers = {
            "foreground_group": terminal_ownership.foreground_process_group(SEAT_PID),
            "identity": (owned.name(), owned.cmdline(), owned.create_time()),
            "environ": owned.environ(),
            "bare": (bare.name(), bare.cmdline(), bare.environ(), bare.terminal()),
            "shared_tty": terminal_binding.cli_tty_refusal(SEAT_PID, shell),
            "undeclared_shell": terminal_binding.cli_tty_refusal(SEAT_PID, undeclared_shell),
        }
        with pytest.raises(ProcessLookupError):
            terminal_ownership.foreground_process_group(UNDECLARED_PID)
    assert answers == {
        "foreground_group": SEAT_PID,
        "identity": ("synthetic-cli", ["synthetic-cli", "--resume"], SEAT_STARTED),
        "environ": {"GOBBY_TERMINAL_ID": "synthetic-terminal"},
        "bare": ("", [], {}, None),
        "shared_tty": None,
        "undeclared_shell": "tty inspection failed (NoSuchProcess)",
    }, f"terminal binding answers {answers} off the synthetic table"
    assert terminal_ownership.foreground_process_group is original, (
        "the foreground-group query must be restored when the table closes"
    )
    assert vars(terminal_binding)["psutil"] is psutil, (
        "terminal binding's psutil must be restored when the table closes"
    )


def _ledger() -> dict[str, dict[str, Any]]:
    """Every ledger key with its status entry, across the status group files."""
    rows: dict[str, dict[str, Any]] = {}
    for path in sorted(LEDGER_DIR.glob("*.json")):
        rows.update(json.loads(path.read_text()))
    assert rows, f"no ledger key under {LEDGER_DIR}"
    return rows


def _ledger_keys() -> frozenset[str]:
    return frozenset(_ledger())


def _ledger_drop_decision(surface: str, ledger: dict[str, dict[str, Any]]) -> str | None:
    """The decision the ledger row for ``surface`` records as dropping it, if it records one."""
    status = str(ledger.get(surface, {}).get("status", ""))
    if status.startswith(LEDGER_DROPPED):
        return status.removeprefix(LEDGER_DROPPED)
    return None


def _drop_problems(case: dict[str, Any], ledger: dict[str, dict[str, Any]]) -> list[str]:
    surface = str(case.get("surface"))
    decision = str(case.get("decision"))
    pinned = DROP_DECISIONS.get(surface)
    in_ledger = _ledger_drop_decision(surface, ledger)
    checks = {
        "surface is not an exact ledger key": surface in ledger,
        f"decision {decision!r} is not a #N reference": _DECISION.fullmatch(decision) is not None,
        f"decision {decision!r} differs from the pinned {pinned!r}": decision == pinned,
        f"the ledger's drop decision {in_ledger!r} differs from the pinned {pinned!r}": (
            in_ledger is None or in_ledger == pinned
        ),
        "carries a native expectation": "native" not in case,
        "records no Python answer": bool(case.get("expect")),
    }
    return [f"{case['id']}: {problem}" for problem, holds in checks.items() if not holds]


def test_drop_cases_name_their_dropped_surface_and_no_native_expectation() -> None:
    cases = _required_cases()
    drops = [case for case in cases.values() if case.get("kind") == "drop"]
    surfaces = sorted(str(case.get("surface")) for case in drops)
    assert surfaces == sorted(DROP_DECISIONS), (
        f"the drop cases cover {surfaces}, not the dropped surfaces"
    )
    ledger = _ledger()
    wrong = [problem for case in drops for problem in _drop_problems(case, ledger)]
    assert not wrong, f"drop cases off their contract: {wrong}"


# Each sessions waiver id (hyphenated) in the fixture copy, with its exact ledger surface.
WAIVER_SURFACES = {
    "sessions.http-list.resumability-exact-page": "HTTP GET /api/sessions",
    "sessions.http-list.resumability-storage-errors": "HTTP GET /api/sessions",
    "sessions.http-stop-post.ref-resolution": "HTTP POST /api/sessions/{session_id}/stop",
    "sessions.http-stop-get.ref-resolution": "HTTP GET /api/sessions/{session_id}/stop",
    "sessions.http-stop-delete.ref-resolution": "HTTP DELETE /api/sessions/{session_id}/stop",
    "sessions.http-get.unified-time-bounds": "HTTP GET /api/sessions/{session_id}",
    "sessions.http-get.stats-storage-errors": "HTTP GET /api/sessions/{session_id}",
    "sessions.mcp-get-session-commits.unified-time-bounds": (
        "MCP gobby-sessions:get_session_commits"
    ),
    "sessions.http-bulk-move.typed-row-errors": "HTTP POST /api/sessions/bulk-move",
    "sessions.http-update-status.invalid-transition": "HTTP POST /api/sessions/update_status",
    "sessions.mcp-mark-loop-complete.internal-error-redaction": (
        "MCP gobby-sessions:mark_loop_complete"
    ),
    "sessions.mcp-get-session-messages.internal-error-redaction": (
        "MCP gobby-sessions:get_session_messages"
    ),
    "sessions.mcp-search-session-messages.internal-error-redaction": (
        "MCP gobby-sessions:search_session_messages"
    ),
    "sessions.mcp-register-session.internal-error-redaction": (
        "MCP gobby-sessions:register_session"
    ),
    "sessions.http-generate-summary.remote-owner-served": (
        "HTTP POST /api/sessions/{session_id}/generate-summary"
    ),
    "sessions.mcp-get-session-commits.remote-owner-served": (
        "MCP gobby-sessions:get_session_commits"
    ),
    "sessions.http-messages.remote-owner-served": "HTTP GET /api/sessions/{session_id}/messages",
    "sessions.mcp-get-session-messages.remote-owner-served": (
        "MCP gobby-sessions:get_session_messages"
    ),
    CLI_SUMMARIZE_WAIVER: "CLI gobby sessions summarize",
    "sessions.ws-stop-request.ref-resolution": "WS message stop_request",
}
WAIVER_KEYS = ("id", "surface", "plan_entry", "python_answer", "native_answer", "recorded_in")
PLAN_ENTRY_KEYS = ("plan", "section", "item", "waiver", "decision", "text")
# The family that records each surface kind's Python answer, tagged ``debt:<waiver id>``.
RECORDING_FAMILY = {
    "HTTP": "sessions_http",
    "WS": "sessions_http",
    "MCP": "sessions_mcp",
    "CLI": LAYER,
}


def _waiver_problems(entry: dict[str, Any]) -> list[str]:
    waiver = str(entry.get("id"))
    plan_entry = entry.get("plan_entry") or {}
    recorded_in = entry.get("recorded_in") or {}
    family = RECORDING_FAMILY.get(str(entry.get("surface")).split(" ", 1)[0])
    checks = {
        f"missing {[key for key in WAIVER_KEYS if not entry.get(key)]}": all(
            entry.get(key) for key in WAIVER_KEYS
        ),
        f"surface {entry.get('surface')!r}": entry.get("surface") == WAIVER_SURFACES.get(waiver),
        f"plan entry lacks {list(PLAN_ENTRY_KEYS)}": all(
            plan_entry.get(key) for key in PLAN_ENTRY_KEYS
        ),
        "the hyphenated id is not the plan's waiver id": (
            str(plan_entry.get("waiver")).replace("_", "-") == waiver
        ),
        "the native answer repeats Python's": entry.get("python_answer")
        != entry.get("native_answer"),
        f"recorded in {recorded_in}": recorded_in == {"family": family, "tag": f"debt:{waiver}"},
    }
    return [f"{waiver}: {problem}" for problem, holds in checks.items() if not holds]


def test_waivers_fixture_holds_each_sessions_waiver_entry() -> None:
    entries = sessions_lifecycle_corpus.load_waivers(sessions_lifecycle_corpus.CORPUS_DIR)
    ids = sorted(str(entry.get("id")) for entry in entries)
    assert ids == sorted(WAIVER_SURFACES), "the fixture copies exactly the sessions waivers"
    problems = [problem for entry in entries for problem in _waiver_problems(entry)]
    assert not problems, f"waiver fixture entries off their contract: {problems}"


def test_waivers_fixture_entries_load_as_waivers_of_ledger_surfaces(tmp_path: Path) -> None:
    entries = sessions_lifecycle_corpus.load_waivers(sessions_lifecycle_corpus.CORPUS_DIR)
    assert entries, "the waiver fixture holds no entry"
    manifest = tmp_path / "parity-waivers.json"
    waivers = [
        {
            "id": entry.get("id"),
            "surface": entry.get("surface"),
            "behaviour": entry.get("python_answer"),
            "decision": (entry.get("plan_entry") or {}).get("decision"),
            "replacement": entry.get("native_answer"),
        }
        for entry in entries
    ]
    manifest.write_text(json.dumps({"schema_version": 1, "waivers": waivers}))
    loaded = parity_waivers.load_waivers(manifest, surfaces=_ledger_keys())
    assert sorted(loaded) == sorted(WAIVER_SURFACES), "every fixture entry loads as a waiver"


def test_cli_waiver_cites_its_recorded_lifecycle_case() -> None:
    case = _required_cases()["remote_owner_cli_summarize"]
    assert f"debt:{CLI_SUMMARIZE_WAIVER}" in (case.get("tags") or []), (
        "the remote-owner CLI case must carry its waiver's debt tag"
    )
