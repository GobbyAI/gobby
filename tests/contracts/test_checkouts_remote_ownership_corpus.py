"""Remote checkout vector family: reference ownership on every mutating workspace tool.

Each case calls one wrapped worktree or clone tool as a bound caller, against a row a node
owns. An owned reference (the caller's user owns the node) sends a merge or delete to the
node and runs every other tool's own body; a foreign reference (another user's node) is
refused ``machine_not_owned`` before anything runs; an unknown reference is checked against
the hub's machine and then answered by the tool; an ambiguous worktree prefix is refused
``ambiguous_reference``. Clones take a full id only, so they
have no ambiguous class. The tools that take no workspace reference are checked against the
hub's machine.

The required case ids are built from the tool and reference-class constants in this file,
so editing the committed JSON cannot relax them. Every test looks its case up by id and
asserts it exists before reading it, so a missing case fails on that assertion. Every launch
entry point and process signal call is a recording tripwire for every test here.
"""

from __future__ import annotations

import json
import shutil
from collections.abc import Iterator
from pathlib import Path
from typing import Any

import pytest

from tests.contracts import checkouts_remote_corpus
from tests.contracts.agents_launch_checks import (
    SIGNAL_CALLS,
    Required,
    Tripwires,
    broken,
    install_tripwires,
    seam_target,
)
from tests.contracts.agents_launcher import GUARDED_CALLS
from tests.contracts.checkouts_remote_checks import (
    CORPUS_DIR,
    MERGE,
    REMOVE,
    cannot_record_codes,
    error_code,
    expect_of,
    find_case,
    frames_of,
    outcome,
    recorded_codes,
    result_of,
    rows_of,
)
from tests.contracts.checkouts_remote_checks import committed as _committed

pytestmark = pytest.mark.unit

_RW = "gobby.hub.remote_workspaces"

WORKTREE_TOOLS = (
    "claim_worktree",
    "release_worktree",
    "mark_worktree_merged",
    "abandon_worktree",
    "reactivate_worktree",
    "link_task_to_worktree",
    "set_worktree_note",
    "sync_worktree",
    "push_branch",
    "merge_worktree",
    "delete_worktree",
)
"""Mutating worktree tools that take a ``worktree_id``."""

CLONE_TOOLS = (
    "claim_clone",
    "release_clone",
    "link_task_to_clone",
    "sync_clone",
    "merge_clone",
    "delete_clone",
)
"""Mutating clone tools that take a ``clone_id``."""

UNREFERENCED_TOOLS = (
    "create_worktree",
    "cleanup_stale_worktrees",
    "create_clone",
    "cleanup_stale_clones",
)
"""Mutating tools that take no workspace reference."""

DISPATCHED: dict[str, str] = {
    "merge_worktree": MERGE,
    "delete_worktree": REMOVE,
    "merge_clone": MERGE,
    "delete_clone": REMOVE,
}
"""Mutating tools whose owned remote row goes to the node, and the command each sends."""

WORKTREE_CLASSES = ("owned", "foreign", "unknown", "ambiguous")
CLONE_CLASSES = ("owned", "foreign", "unknown")
HUB_CLASS = "foreign-hub"

OWNERSHIP_CODES = (
    "machine_not_owned",
    "machine_not_found",
    "ambiguous_reference",
    "machine_ownership_mismatch",
)
"""Every code the ownership gate and the storage gate behind it can answer."""

REFUSED_FOR_OWNERSHIP = ("machine_not_owned", "ambiguous_reference")

IDEMPOTENT_UNKNOWN: dict[str, dict[str, Any]] = {
    "delete_worktree": {"success": True, "already_deleted": True},
}
"""Tools whose body answers a full id naming no row as already done, with that exact result."""

SEEDED_MAIN_WORKTREE: dict[str, Any] = {
    "id": "@worktree:main@",
    "machine_id": "@remote-machine@",
    "project_id": "@project@",
    "branch_name": "synthetic/main",
    "base_branch": "main",
    "status": "active",
    "cleanup_after": None,
    "worktree_path": "/node-only/@remote-machine@/worktrees/main",
    "merged_at": None,
}
"""The ``main`` worktree row as the seed writes it with no overrides, normalized."""


def _case_id(tool: str, reference: str) -> str:
    return f"ref-{tool.replace('_', '-')}-{reference}"


def _seam(tool: str, reference: str) -> tuple[str, str]:
    if reference in ("unknown", "ambiguous"):
        return (_RW, "_matches")
    if reference == "owned" and tool in DISPATCHED:
        return (_RW, "merge_remote" if DISPATCHED[tool] == MERGE else "remove_remote")
    return (_RW, "require_machine_owned")


def _cells() -> dict[str, tuple[str, str]]:
    cells: dict[str, tuple[str, str]] = {}
    for tools, classes in (
        (WORKTREE_TOOLS, WORKTREE_CLASSES),
        (CLONE_TOOLS, CLONE_CLASSES),
        (UNREFERENCED_TOOLS, (HUB_CLASS,)),
    ):
        for tool in tools:
            for reference in classes:
                cells[_case_id(tool, reference)] = (tool, reference)
    return cells


CELLS = _cells()
"""Every reference case id, mapped to its tool and reference class."""

REFERENCE_CASES: dict[str, Required] = {
    case_id: Required("reference", _seam(tool, reference))
    for case_id, (tool, reference) in CELLS.items()
}
"""The reference ownership cases, by case id."""

MIN_CASES = len(REFERENCE_CASES)


def _of_class(*references: str) -> list[str]:
    return sorted(case_id for case_id, (_tool, ref) in CELLS.items() if ref in references)


@pytest.fixture(scope="module", autouse=True)
def hub_schema() -> Iterator[None]:
    """Migrate the cases' test-hub schema once, before any tripwire replaces a launch call."""
    with checkouts_remote_corpus.hub_schema():
        yield


@pytest.fixture(autouse=True)
def tripwires(monkeypatch: pytest.MonkeyPatch) -> Iterator[Tripwires]:
    """Replace every launch entry point and signal call, and fail any test that reached one."""
    wires = install_tripwires(monkeypatch, (*GUARDED_CALLS, *SIGNAL_CALLS))
    yield wires
    assert wires.reached == [], "no case starts or signals a process"


def test_manifest_declares_the_reference_kind_and_cases() -> None:
    manifest, _cases = _committed()

    assert "reference" in manifest.get("case_kinds", []), "the reference kind is declared"
    missing = sorted(set(REFERENCE_CASES) - set(manifest.get("required", {}).get("case", [])))
    assert missing == [], "the manifest lists every required reference case"


def test_every_ownership_code_is_recorded_or_listed_as_cannot_record() -> None:
    manifest, cases = _committed()

    assert len(cases) >= MIN_CASES, f"the corpus holds at least {MIN_CASES} cases"
    covered = recorded_codes(cases) | cannot_record_codes(manifest)
    assert sorted(set(OWNERSHIP_CODES) - covered) == [], "each code is recorded or says why not"


@pytest.mark.parametrize("case_id", sorted(REFERENCE_CASES))
def test_reference_case_names_its_tool_and_replays_to_its_recording(case_id: str) -> None:
    case = find_case(case_id)

    assert case is not None, f"the corpus has no case {case_id}"
    assert case.get("kind") == "reference", "the case has the reference kind"
    assert (case.get("input") or {}).get("tool") == CELLS[case_id][0], "the case calls its tool"
    assert "expect" in case, "the case carries its recorded output"
    assert checkouts_remote_corpus.replay_case(case) == case["expect"], "replay equals recording"


@pytest.mark.parametrize("case_id", sorted(REFERENCE_CASES))
def test_reference_case_changes_outcome_when_its_seam_is_broken(
    case_id: str, monkeypatch: pytest.MonkeyPatch
) -> None:
    case = find_case(case_id)
    assert case is not None, f"the corpus has no case {case_id}"
    target, attribute = seam_target(REFERENCE_CASES[case_id].seam)
    monkeypatch.setattr(target, attribute, broken)

    assert outcome(case) != case.get("expect"), "breaking the seam changes the outcome"


@pytest.mark.parametrize("case_id", _of_class("foreign", HUB_CLASS))
def test_foreign_reference_is_refused_before_anything_runs(case_id: str) -> None:
    expect = expect_of(case_id)

    assert frames_of(expect) == [], "nothing is sent"
    assert error_code(expect) == "machine_not_owned", "the caller does not own the machine"
    assert (result_of(expect) or {}).get("stage") == "none", "nothing was delivered"


@pytest.mark.parametrize("case_id", _of_class("ambiguous"))
def test_ambiguous_prefix_is_refused_without_a_frame(case_id: str) -> None:
    expect = expect_of(case_id)

    assert frames_of(expect) == [], "nothing is sent"
    assert error_code(expect) == "ambiguous_reference", "the prefix names more than one row"
    assert (result_of(expect) or {}).get("stage") == "none", "nothing was delivered"


@pytest.mark.parametrize("case_id", _of_class("unknown"))
def test_unknown_reference_is_answered_by_the_tool_without_a_frame(case_id: str) -> None:
    expect = expect_of(case_id)
    tool = CELLS[case_id][0]

    assert frames_of(expect) == [], "nothing is sent"
    assert error_code(expect) not in REFUSED_FOR_OWNERSHIP, "the hub check admits the caller"
    if tool in IDEMPOTENT_UNKNOWN:
        assert result_of(expect) == IDEMPOTENT_UNKNOWN[tool], "the tool answers already done"
        seeded = rows_of(expect, f"{tool.split('_')[-1]}s")
        assert seeded == [SEEDED_MAIN_WORKTREE], "the seeded row is untouched"
    else:
        assert (result_of(expect) or {}).get("success") is False, "the tool finds no row"


@pytest.mark.parametrize("case_id", [_case_id(tool, "owned") for tool in sorted(DISPATCHED)])
def test_owned_remote_row_sends_its_command_to_the_node(case_id: str) -> None:
    expect = expect_of(case_id)
    command = DISPATCHED[CELLS[case_id][0]]

    frames = frames_of(expect)
    assert [frame.get("command") for frame in frames] == [command], f"one {command} frame"


@pytest.mark.parametrize(
    "case_id",
    sorted(
        case_id
        for case_id, (tool, ref) in CELLS.items()
        if ref == "owned" and tool not in DISPATCHED
    ),
)
def test_owned_remote_row_runs_the_tool_body_without_a_frame(case_id: str) -> None:
    expect = expect_of(case_id)

    assert frames_of(expect) == [], "a tool with no node dispatch sends nothing"
    assert error_code(expect) not in REFUSED_FOR_OWNERSHIP, "the owner passes the gate"


@pytest.mark.parametrize("case_id", sorted(REFERENCE_CASES))
def test_rerecording_a_reference_case_reproduces_its_expectation(
    case_id: str, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    case = find_case(case_id)
    assert case is not None, f"the corpus has no case {case_id}"
    copy_dir = tmp_path / "checkouts_remote"
    shutil.copytree(CORPUS_DIR, copy_dir)
    for path in sorted((copy_dir / "cases").glob("*.json")):
        document = json.loads(path.read_text())
        for entry in document["cases"]:
            if entry["id"] == case_id:
                entry.pop("expect", None)
        checkouts_remote_corpus.write_document(path, document)

    monkeypatch.setenv("GOBBY_CORPUS_RECORD", "1")
    checkouts_remote_corpus.record_corpus(copy_dir, case_ids={case_id})

    _copy_manifest, recorded = checkouts_remote_corpus.load_corpus(copy_dir)
    again = next((entry for entry in recorded if entry["id"] == case_id), None)
    assert again is not None, f"the re-recorded corpus keeps {case_id}"
    assert again.get("expect") == case["expect"], "re-recording reproduces the expectation"
