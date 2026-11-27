"""Remote checkout vector family: node frames, dispatch outcomes and routing codes.

The dispatch cases get, merge and delete worktree and clone rows a node owns: a get answers
from the row with no frame, a merge sends ``workspace.merge`` and follows the node's outcome
(merged rows are marked merged, conflicts, dirty targets and busy nodes keep the row), a
delete sends ``workspace.remove`` and deletes the row only when the node removed it, and the
options a remote merge cannot honour, a detached row or a node with no checkout are refused
before any frame. The routing code cases script a code on the node and record how the call
answers it. The status cases read a node checkout's git state through ``checkout.status``,
and the read cases query a node-origin delivery's checkout through ``checkout.read``.

The committed corpus is read through ``checkouts_remote_corpus``. The required case ids, their
kinds and the production seam each one exercises are constants in this file, so editing the
committed JSON cannot relax them. Every test looks its case up by id and asserts it exists
before reading it, so a missing case fails on that assertion. A case must change outcome when
its seam is broken. Every launch entry point and process signal call is a recording tripwire
for every test here, so no case can start or signal a real process.
"""

from __future__ import annotations

import json
import shutil
from collections.abc import Iterator, Mapping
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
    READ,
    REMOVE,
    STATUS,
    cannot_record_codes,
    error_code,
    error_type,
    expect_of,
    find_case,
    frames_of,
    input_at,
    outcome,
    recorded_codes,
    result_of,
    rows_of,
)
from tests.contracts.checkouts_remote_checks import committed as _committed

pytestmark = pytest.mark.unit

_RW = "gobby.hub.remote_workspaces"
_SC = "gobby.servers.routes.source_control"
_CR = "gobby.hooks.checkout_reads"

FRAME_KINDS = (
    "remote_get",
    "remote_merge",
    "remote_remove",
    "routing_code",
    "checkout_status",
    "checkout_read",
)

FRAME_CASES: dict[str, Required] = {
    "get-node-worktree-answers-from-the-row-without-a-frame": Required(
        "remote_get", (_RW, "get_remote")
    ),
    "get-node-clone-answers-from-the-row-without-a-frame": Required(
        "remote_get", (_RW, "get_remote")
    ),
    "merge-node-worktree-merged-marks-the-row-merged": Required(
        "remote_merge", (_RW, "_mark_merged")
    ),
    "merge-node-worktree-already-merged-marks-the-row-merged": Required(
        "remote_merge", (_RW, "_mark_merged")
    ),
    "merge-node-clone-merged-marks-the-row-merged": Required("remote_merge", (_RW, "_mark_merged")),
    "merge-node-worktree-conflict-keeps-the-row": Required("remote_merge", (_RW, "merge_remote")),
    "merge-node-clone-conflict-keeps-the-row": Required("remote_merge", (_RW, "merge_remote")),
    "merge-node-worktree-target-dirty-keeps-the-row": Required(
        "remote_merge", (_RW, "merge_remote")
    ),
    "merge-node-worktree-busy-is-refused": Required("remote_merge", (_RW, "merge_remote")),
    "merge-push-option-is-refused-before-send": Required("remote_merge", (_RW, "get_remote")),
    "merge-prefer-remote-option-is-refused-before-send": Required(
        "remote_merge", (_RW, "get_remote")
    ),
    "merge-other-source-branch-is-refused-before-send": Required(
        "remote_merge", (_RW, "get_remote")
    ),
    "merge-target-branch-defaults-to-the-row-base-branch": Required(
        "remote_merge", (_RW, "merge_remote")
    ),
    "merge-detached-worktree-is-refused-branch-required": Required(
        "remote_merge", (_RW, "merge_remote")
    ),
    "merge-without-node-checkout-is-refused-checkout-unresolved": Required(
        "remote_merge", (_RW, "_source_root")
    ),
    "merge-without-any-target-branch-is-refused-target-branch-required": Required(
        "remote_merge", (_RW, "merge_remote")
    ),
    "delete-node-worktree-removed-deletes-the-row": Required("remote_remove", (_RW, "_delete_row")),
    "delete-node-worktree-removed-clears-session-workspace-paths": Required(
        "remote_remove", (_RW, "_delete_row")
    ),
    "delete-node-clone-removed-deletes-the-row": Required("remote_remove", (_RW, "_delete_row")),
    "delete-node-worktree-dirty-keeps-the-row": Required("remote_remove", (_RW, "remove_remote")),
    "delete-node-worktree-unmerged-keeps-the-row": Required(
        "remote_remove", (_RW, "remove_remote")
    ),
    "delete-node-clone-busy-is-refused": Required("remote_remove", (_RW, "remove_remote")),
    "delete-flags-reach-the-remove-frame": Required("remote_remove", (_RW, "remove_remote")),
    "delete-detached-worktree-is-refused-branch-required": Required(
        "remote_remove", (_RW, "remove_remote")
    ),
    "delete-without-node-checkout-is-refused-checkout-unresolved": Required(
        "remote_remove", (_RW, "_source_root")
    ),
    "code-node-offline-on-merge-keeps-the-row": Required("routing_code", (_RW, "merge_remote")),
    "code-node-routing-unavailable-on-delete-keeps-the-row": Required(
        "routing_code", (_RW, "remove_remote")
    ),
    "code-node-reply-lost-on-merge-keeps-the-row": Required("routing_code", (_RW, "merge_remote")),
    "code-node-error-code-and-stage-pass-through": Required("routing_code", (_RW, "merge_remote")),
    "status-connected-node-sends-checkout-status": Required(
        "checkout_status", (_SC, "_set_cached")
    ),
    "status-disconnected-node-answers-null-git-without-a-frame": Required(
        "checkout_status", (_SC, "_delete_cached")
    ),
    "status-cached-answer-sends-no-frame": Required("checkout_status", (_SC, "_get_cached")),
    "status-node-error-keeps-null-git": Required("checkout_status", (_SC, "_get_cached")),
    "read-files-sends-one-files-query": Required("checkout_read", (_CR, "_path_fact")),
    "read-git-sends-one-git-query": Required("checkout_read", (_CR, "_git_result")),
    "read-budget-cut-entry-is-asked-again": Required("checkout_read", (_CR, "_budget_cut")),
    "read-node-code-latches-the-delivery": Required("checkout_read", (_CR, "_unavailable")),
    "read-per-request-code-does-not-latch": Required("checkout_read", (_CR, "_unavailable")),
    "read-latched-delivery-sends-no-frame": Required("checkout_read", (_CR, "_check_latch")),
}
"""The dispatch, routing code, checkout status and checkout read cases, by case id."""

UNREACHED_SEAMS: dict[str, tuple[str, str]] = {
    "get-node-worktree-answers-from-the-row-without-a-frame": (_RW, "merge_remote"),
    "get-node-clone-answers-from-the-row-without-a-frame": (_RW, "remove_remote"),
    "merge-push-option-is-refused-before-send": (_RW, "merge_remote"),
    "merge-prefer-remote-option-is-refused-before-send": (_RW, "merge_remote"),
    "merge-other-source-branch-is-refused-before-send": (_RW, "merge_remote"),
    "merge-detached-worktree-is-refused-branch-required": (_RW, "_source_root"),
    "merge-without-any-target-branch-is-refused-target-branch-required": (_RW, "_source_root"),
    "delete-detached-worktree-is-refused-branch-required": (_RW, "_source_root"),
    "merge-node-worktree-conflict-keeps-the-row": (_RW, "_mark_merged"),
    "delete-node-worktree-dirty-keeps-the-row": (_RW, "_delete_row"),
    "status-disconnected-node-answers-null-git-without-a-frame": (_SC, "_set_cached"),
    "status-cached-answer-sends-no-frame": (_SC, "_set_cached"),
    "status-node-error-keeps-null-git": (_SC, "_set_cached"),
}
"""Cases whose branch returns early, and a seam past that return the case must never reach.

Breaking the case's own seam shows the path ran; breaking this one must leave the replay
equal to the recording, which shows the case answers from the branch it names.
"""

MERGED_CASES: dict[str, str] = {
    "merge-node-worktree-merged-marks-the-row-merged": "worktrees",
    "merge-node-worktree-already-merged-marks-the-row-merged": "worktrees",
    "merge-node-clone-merged-marks-the-row-merged": "clones",
}
"""Merges the node reports as merged, and the table of the row each one marks."""

REFUSED_MERGES: dict[str, tuple[str, str]] = {
    "merge-node-worktree-conflict-keeps-the-row": ("worktrees", "conflict"),
    "merge-node-clone-conflict-keeps-the-row": ("clones", "conflict"),
    "merge-node-worktree-target-dirty-keeps-the-row": ("worktrees", "target_dirty"),
    "merge-node-worktree-busy-is-refused": ("worktrees", "workspace_busy"),
}
"""Merges the node refuses, the table of their row and the code each answers."""

UNSUPPORTED_OPTIONS: dict[str, str] = {
    "merge-push-option-is-refused-before-send": "push",
    "merge-prefer-remote-option-is-refused-before-send": "prefer_remote",
    "merge-other-source-branch-is-refused-before-send": "source_branch",
}
"""Merge options a remote merge refuses before sending, and the option each names."""

UNSENT_REFUSALS: dict[str, str] = {
    "merge-without-any-target-branch-is-refused-target-branch-required": "target_branch_required",
    "merge-detached-worktree-is-refused-branch-required": "branch_required",
    "delete-detached-worktree-is-refused-branch-required": "branch_required",
    "merge-without-node-checkout-is-refused-checkout-unresolved": "checkout_unresolved",
    "delete-without-node-checkout-is-refused-checkout-unresolved": "checkout_unresolved",
}
"""Calls refused before any frame, and the code each answers."""

REMOVED_CASES: dict[str, str] = {
    "delete-node-worktree-removed-deletes-the-row": "worktrees",
    "delete-node-worktree-removed-clears-session-workspace-paths": "worktrees",
    "delete-node-clone-removed-deletes-the-row": "clones",
}
"""Deletes the node reports as removed, and the table whose row each one deletes."""

REFUSED_REMOVES: dict[str, tuple[str, str]] = {
    "delete-node-worktree-dirty-keeps-the-row": ("worktrees", "dirty"),
    "delete-node-worktree-unmerged-keeps-the-row": ("worktrees", "unmerged"),
    "delete-node-clone-busy-is-refused": ("clones", "workspace_busy"),
}
"""Deletes the node refuses, the table of their row and the code each answers."""

SCRIPTED_CODES: dict[str, tuple[str, str]] = {
    "code-node-offline-on-merge-keeps-the-row": (MERGE, "node_offline"),
    "code-node-routing-unavailable-on-delete-keeps-the-row": (REMOVE, "node_routing_unavailable"),
    "code-node-reply-lost-on-merge-keeps-the-row": (MERGE, "node_reply_lost"),
}
"""Routing codes scripted on the node, the command each answers and the code."""

FRAME_CODES = (
    "checkout_unresolved",
    "node_offline",
    "node_routing_unavailable",
    "node_reply_lost",
    "target_branch_required",
    "branch_required",
    "remote_merge_option_unsupported",
    "conflict",
    "target_dirty",
    "workspace_busy",
    "dirty",
    "unmerged",
)
"""Every code a node-bound get, merge or delete can answer."""

MERGE_TIMEOUT_MS = 250_000
STATUS_TIMEOUT_MS = 15_000
NULL_GIT = {"current_branch": None, "branch_count": 0, "ahead": None, "behind": None}
MIN_CASES = len(FRAME_CASES)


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


def _strings_under(value: object, keys: tuple[str, ...]) -> list[tuple[str, object]]:
    """Every ``(key, value)`` pair at any depth whose key is one of ``keys``."""
    found: list[tuple[str, object]] = []
    if isinstance(value, Mapping):
        for key, item in value.items():
            if key in keys:
                found.append((str(key), item))
            found.extend(_strings_under(item, keys))
    elif isinstance(value, list):
        for item in value:
            found.extend(_strings_under(item, keys))
    return found


def _valid_manifest() -> dict[str, Any]:
    return {
        "schema_version": checkouts_remote_corpus.SCHEMA_VERSION,
        "layer": checkouts_remote_corpus.LAYER,
        "case_kinds": list(FRAME_KINDS),
        "cannot_record": [],
    }


def _valid_case(case_id: str) -> dict[str, Any]:
    return {
        "id": case_id,
        "kind": "remote_merge",
        "provenance": "synthetic",
        "input": {"project_name": "synthetic-project"},
        "expect": {},
    }


def _offending_corpus(offender: str) -> tuple[dict[str, Any], list[dict[str, Any]], str]:
    """Return ``(manifest, cases, needle)``: a corpus whose one defect names ``needle``."""
    manifest = _valid_manifest()
    if offender == "stale_schema_version":
        return {**manifest, "schema_version": 0}, [], "schema_version"
    if offender == "wrong_layer":
        return {**manifest, "layer": "synthetic-layer"}, [], "synthetic-layer"
    if offender == "unknown_kind":
        return manifest, [{**_valid_case("synthetic-kind"), "kind": "no-such-kind"}], "no-such-kind"
    if offender == "recorded_provenance":
        case = {**_valid_case("synthetic-provenance"), "provenance": "recorded"}
        return manifest, [case], "provenance"
    if offender == "duplicate_id":
        return manifest, [_valid_case("synthetic-twin"), _valid_case("synthetic-twin")], "twin"
    case = _valid_case("synthetic-name")
    case["input"]["project_name"] = "unprefixed-project"
    return manifest, [case], "unprefixed-project"


def _write_corpus(root: Path, manifest: dict[str, Any], cases: list[dict[str, Any]]) -> Path:
    corpus = root / "checkouts_remote"
    (corpus / "cases").mkdir(parents=True)
    (corpus / "manifest.json").write_text(json.dumps(manifest))
    (corpus / "cases" / "synthetic.json").write_text(json.dumps({"cases": cases}))
    return corpus


def _case_files(corpus: Path) -> dict[str, str]:
    return {path.name: path.read_text() for path in sorted((corpus / "cases").glob("*.json"))}


def _one_frame(expect: Mapping[str, Any], command: str) -> dict[str, Any]:
    frames = frames_of(expect)
    assert [frame.get("command") for frame in frames] == [command], f"one {command} frame"
    return frames[0]


def _statuses(expect: Mapping[str, Any], table: str) -> list[object]:
    return [row.get("status") for row in rows_of(expect, table)]


@pytest.mark.parametrize(
    "offender",
    [
        "stale_schema_version",
        "wrong_layer",
        "unknown_kind",
        "recorded_provenance",
        "duplicate_id",
        "name",
    ],
)
def test_loader_refuses_a_corpus_and_names_its_offender(offender: str, tmp_path: Path) -> None:
    manifest, cases, needle = _offending_corpus(offender)
    corpus = _write_corpus(tmp_path, manifest, cases)

    with pytest.raises(ValueError, match=needle):
        checkouts_remote_corpus.load_corpus(corpus)


def test_manifest_declares_the_frame_kinds_and_cases() -> None:
    manifest, _cases = _committed()

    assert manifest.get("layer") == checkouts_remote_corpus.LAYER, "the manifest names the family"
    assert manifest.get("schema_version") == checkouts_remote_corpus.SCHEMA_VERSION
    kinds = set(manifest.get("case_kinds", []))
    assert sorted(set(FRAME_KINDS) - kinds) == [], "every frame and code kind is declared"
    missing = sorted(set(FRAME_CASES) - set(manifest.get("required", {}).get("case", [])))
    assert missing == [], "the manifest lists every required frame and code case"


def test_every_frame_code_is_recorded_or_listed_as_cannot_record() -> None:
    manifest, cases = _committed()

    assert len(cases) >= MIN_CASES, f"the corpus holds at least {MIN_CASES} cases"
    covered = recorded_codes(cases) | cannot_record_codes(manifest)
    assert sorted(set(FRAME_CODES) - covered) == [], "each code is recorded or says why not"


@pytest.mark.parametrize("case_id", sorted(FRAME_CASES))
def test_frame_case_is_declared_with_its_kind_and_replays_to_its_recording(case_id: str) -> None:
    case = find_case(case_id)

    assert case is not None, f"the corpus has no case {case_id}"
    assert case.get("kind") == FRAME_CASES[case_id].kind, "the case has its required kind"
    assert "expect" in case, "the case carries its recorded output"
    assert checkouts_remote_corpus.replay_case(case) == case["expect"], "replay equals recording"


@pytest.mark.parametrize("case_id", sorted(FRAME_CASES))
def test_frame_case_changes_outcome_when_its_seam_is_broken(
    case_id: str, monkeypatch: pytest.MonkeyPatch
) -> None:
    case = find_case(case_id)
    assert case is not None, f"the corpus has no case {case_id}"
    target, attribute = seam_target(FRAME_CASES[case_id].seam)
    monkeypatch.setattr(target, attribute, broken)

    assert outcome(case) != case.get("expect"), "breaking the seam changes the outcome"


@pytest.mark.parametrize("case_id", sorted(UNREACHED_SEAMS))
def test_early_return_case_never_reaches_the_seam_past_its_branch(
    case_id: str, monkeypatch: pytest.MonkeyPatch
) -> None:
    case = find_case(case_id)
    assert case is not None, f"the corpus has no case {case_id}"
    target, attribute = seam_target(UNREACHED_SEAMS[case_id])
    monkeypatch.setattr(target, attribute, broken)

    assert outcome(case) == case.get("expect"), "the case returns before the later seam"


def test_get_of_a_node_worktree_answers_from_the_row_without_git_status() -> None:
    expect = expect_of("get-node-worktree-answers-from-the-row-without-a-frame")
    result = result_of(expect) or {}

    assert frames_of(expect) == [], "a get sends no frame"
    assert result.get("success") is True, "the get answers"
    assert result.get("git_status") is None, "the node's git status is not read"
    assert isinstance(result.get("worktree"), dict), "the row is returned"


def test_get_of_a_node_clone_answers_from_the_row_without_disk_state() -> None:
    expect = expect_of("get-node-clone-answers-from-the-row-without-a-frame")
    clone = (result_of(expect) or {}).get("clone") or {}

    assert frames_of(expect) == [], "a get sends no frame"
    assert clone, "the row is returned"
    assert "disk_exists" in clone, "the clone answer carries a disk_exists key"
    assert clone["disk_exists"] is None, "the node's disk is not read"


@pytest.mark.parametrize("case_id", sorted(MERGED_CASES))
def test_merged_reply_marks_the_row_merged_and_reports_no_push(case_id: str) -> None:
    expect = expect_of(case_id)
    result = result_of(expect) or {}

    frame = _one_frame(expect, MERGE)
    assert frame.get("timeout_ms") == MERGE_TIMEOUT_MS, "the merge waits its long timeout"
    assert result.get("merged") is True, "the merge answers merged"
    assert result.get("pushed") is False, "a remote merge never pushes"
    assert _statuses(expect, MERGED_CASES[case_id]) == ["merged"], "the row is marked merged"


@pytest.mark.parametrize("case_id", sorted(REFUSED_MERGES))
def test_refused_merge_answers_its_code_and_keeps_the_row_unmerged(case_id: str) -> None:
    expect = expect_of(case_id)
    table, code = REFUSED_MERGES[case_id]

    _one_frame(expect, MERGE)
    assert error_code(expect) == code, "the merge answers the node's refusal"
    statuses = _statuses(expect, table)
    assert len(statuses) == 1, "the row is kept"
    assert statuses != ["merged"], "the row is not marked merged"


def test_conflicting_merge_names_its_conflicted_files() -> None:
    result = result_of(expect_of("merge-node-worktree-conflict-keeps-the-row")) or {}

    assert result.get("has_conflicts") is True, "the conflict is flagged"
    assert result.get("conflicted_files"), "the conflicted files are listed"


def test_dirty_target_merge_names_its_dirty_paths() -> None:
    result = result_of(expect_of("merge-node-worktree-target-dirty-keeps-the-row")) or {}

    assert result.get("dirty_paths"), "the dirty target paths are listed"


@pytest.mark.parametrize("case_id", sorted(UNSUPPORTED_OPTIONS))
def test_unsupported_merge_option_is_refused_before_any_frame(case_id: str) -> None:
    expect = expect_of(case_id)
    result = result_of(expect) or {}

    assert frames_of(expect) == [], "nothing is sent"
    assert error_code(expect) == "remote_merge_option_unsupported", "the option is refused"
    assert result.get("option") == UNSUPPORTED_OPTIONS[case_id], "the refusal names the option"


def test_merge_without_a_target_branch_sends_the_row_base_branch() -> None:
    expect = expect_of("merge-target-branch-defaults-to-the-row-base-branch")
    rows = rows_of(expect, "worktrees")

    frame = _one_frame(expect, MERGE)
    assert len(rows) == 1, "the case seeds one worktree"
    assert frame.get("payload", {}).get("target_branch") == rows[0].get("base_branch")


@pytest.mark.parametrize("case_id", sorted(UNSENT_REFUSALS))
def test_unroutable_call_is_refused_before_any_frame(case_id: str) -> None:
    expect = expect_of(case_id)

    assert frames_of(expect) == [], "nothing is sent"
    assert error_code(expect) == UNSENT_REFUSALS[case_id], "the call answers its refusal"


@pytest.mark.parametrize("case_id", sorted(REMOVED_CASES))
def test_removed_reply_deletes_the_row(case_id: str) -> None:
    expect = expect_of(case_id)

    _one_frame(expect, REMOVE)
    assert (result_of(expect) or {}).get("success") is True, "the delete answers success"
    assert rows_of(expect, REMOVED_CASES[case_id]) == [], "the row is deleted"


def test_removed_worktree_clears_the_workspace_path_of_its_sessions() -> None:
    expect = expect_of("delete-node-worktree-removed-clears-session-workspace-paths")
    sessions = rows_of(expect, "sessions")

    assert sessions, "the case seeds a session in the worktree"
    assert [row.get("workspace_path") for row in sessions] == [None] * len(sessions)


@pytest.mark.parametrize("case_id", sorted(REFUSED_REMOVES))
def test_refused_remove_answers_its_code_and_keeps_the_row(case_id: str) -> None:
    expect = expect_of(case_id)
    table, code = REFUSED_REMOVES[case_id]

    _one_frame(expect, REMOVE)
    assert error_code(expect) == code, "the delete answers the node's refusal"
    assert len(rows_of(expect, table)) == 1, "the row is kept"


def test_delete_flags_reach_the_remove_frame() -> None:
    case_id = "delete-flags-reach-the-remove-frame"
    expect = expect_of(case_id)
    merged_into = input_at(case_id, ("args", "merged_into"))

    payload = _one_frame(expect, REMOVE).get("payload", {})
    assert payload.get("force") is True, "force reaches the node"
    assert payload.get("force_delete_branch") is True, "force_delete_branch reaches the node"
    assert isinstance(merged_into, str) and merged_into, "the case names a merged_into branch"
    assert payload.get("merged_into") == merged_into, "merged_into reaches the node"


@pytest.mark.parametrize("case_id", sorted(SCRIPTED_CODES))
def test_scripted_routing_code_answers_the_call_and_keeps_the_row(case_id: str) -> None:
    expect = expect_of(case_id)
    command, code = SCRIPTED_CODES[case_id]

    _one_frame(expect, command)
    assert error_code(expect) == code, "the call answers the node's code"
    assert len(rows_of(expect, "worktrees")) == 1, "the row is kept"
    assert _statuses(expect, "worktrees") != ["merged"], "the row is not marked merged"


def test_node_error_code_and_stage_pass_through_unchanged() -> None:
    case_id = "code-node-error-code-and-stage-pass-through"
    expect = expect_of(case_id)
    code = input_at(case_id, ("script", "code"))
    stage = input_at(case_id, ("script", "stage"))

    assert isinstance(code, str) and code, "the case scripts a code"
    assert stage == "partial", "the case scripts a partial delivery"
    assert error_code(expect) == code, "the code passes through"
    assert (result_of(expect) or {}).get("stage") == stage, "the stage passes through"


def test_connected_node_status_sends_one_frame_and_returns_its_git_state() -> None:
    case_id = "status-connected-node-sends-checkout-status"
    expect = expect_of(case_id)
    result = result_of(expect) or {}
    branch = input_at(case_id, ("script", "result", "current_branch"))

    frame = _one_frame(expect, STATUS)
    assert frame.get("timeout_ms") == STATUS_TIMEOUT_MS, "the status read has its timeout"
    assert frame.get("payload", {}).get("root_path") == result.get("repo_path")
    assert isinstance(branch, str) and branch, "the node reports a branch"
    assert result.get("current_branch") == branch, "the node's branch is returned"


def test_disconnected_node_status_answers_null_git_without_a_frame() -> None:
    expect = expect_of("status-disconnected-node-answers-null-git-without-a-frame")
    result = result_of(expect) or {}

    assert frames_of(expect) == [], "a disconnected node is not asked"
    assert result, "the status answers"
    assert {key: result.get(key) for key in NULL_GIT} == NULL_GIT, "the git state is null"


def test_cached_status_answers_from_the_cache_without_a_frame() -> None:
    case_id = "status-cached-answer-sends-no-frame"
    expect = expect_of(case_id)
    branch = input_at(case_id, ("cached", "current_branch"))

    assert frames_of(expect) == [], "a cached status is not asked again"
    assert isinstance(branch, str) and branch, "the case caches a branch"
    assert (result_of(expect) or {}).get("current_branch") == branch, "the cached branch is used"


def test_node_error_on_status_keeps_the_git_state_null() -> None:
    expect = expect_of("status-node-error-keeps-null-git")
    result = result_of(expect) or {}

    _one_frame(expect, STATUS)
    assert result, "the status still answers"
    assert {key: result.get(key) for key in NULL_GIT} == NULL_GIT, "the git state stays null"


def test_files_read_sends_one_files_query() -> None:
    expect = expect_of("read-files-sends-one-files-query")

    query = _one_frame(expect, READ).get("payload", {}).get("query", {})
    assert query.get("kind") == "files", "the read asks for files"
    assert (expect.get("delivery") or {}).get("latched", "unset") is None, "the delivery is open"


def test_git_read_sends_one_git_query_with_the_call_args() -> None:
    case_id = "read-git-sends-one-git-query"
    expect = expect_of(case_id)
    args = input_at(case_id, ("args",))

    query = _one_frame(expect, READ).get("payload", {}).get("query", {})
    assert query.get("kind") == "git", "the read runs git on the node"
    assert isinstance(args, list) and args, "the case passes git arguments"
    assert query.get("args") == args, "the node gets the call's arguments"


def test_budget_cut_entry_is_asked_again_in_a_second_query() -> None:
    expect = expect_of("read-budget-cut-entry-is-asked-again")
    queries = [frame.get("payload", {}).get("query", {}) for frame in frames_of(expect, READ)]

    assert len(queries) == 2, "the cut entry needs a second query"
    first, second = (query.get("paths") or [] for query in queries)
    assert first, "the first query asks for paths"
    assert first[0] not in second, "the answered first path is not asked again"


def test_node_code_latches_the_delivery_and_refuses_the_next_read() -> None:
    case_id = "read-node-code-latches-the-delivery"
    expect = expect_of(case_id)
    code = input_at(case_id, ("script", "code"))

    assert len(frames_of(expect, READ)) == 1, "only the first read is sent"
    assert isinstance(code, str) and code, "the case scripts a code"
    assert (expect.get("delivery") or {}).get("latched") == code, "the code latches"
    assert error_type(expect) == "CheckoutReadUnavailable", "the read is unavailable"


def test_per_request_code_leaves_the_delivery_open() -> None:
    expect = expect_of("read-per-request-code-does-not-latch")

    assert len(frames_of(expect, READ)) >= 1, "the read is sent"
    assert (expect.get("delivery") or {}).get("latched", "unset") is None, "nothing latches"
    assert error_type(expect) == "CheckoutReadUnavailable", "the read is unavailable"


def test_latched_delivery_refuses_without_a_frame() -> None:
    expect = expect_of("read-latched-delivery-sends-no-frame")

    assert frames_of(expect) == [], "a latched delivery sends nothing"
    assert error_type(expect) == "CheckoutReadUnavailable", "the read is unavailable"


def test_every_definition_name_in_the_cases_is_synthetic() -> None:
    _manifest, cases = _committed()

    assert len(cases) >= MIN_CASES, f"the corpus holds at least {MIN_CASES} cases"
    offenders = [
        (case["id"], key, value)
        for case in cases
        for key, value in _strings_under(case, checkouts_remote_corpus.NAME_KEYS)
        if isinstance(value, str)
        and value != "default"
        and not value.startswith(checkouts_remote_corpus.SYNTHETIC_PREFIX)
    ]
    assert offenders == [], "every definition name a case carries is synthetic"


def test_recording_without_the_flag_leaves_the_case_files_untouched(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    _manifest, committed = _committed()
    assert len(committed) >= MIN_CASES, f"the corpus holds at least {MIN_CASES} cases"
    copy_dir = tmp_path / "checkouts_remote"
    shutil.copytree(CORPUS_DIR, copy_dir)
    before = _case_files(copy_dir)

    monkeypatch.delenv("GOBBY_CORPUS_RECORD", raising=False)
    checkouts_remote_corpus.record_corpus(copy_dir)

    assert _case_files(copy_dir) == before, "without the record flag the case files are untouched"


@pytest.mark.parametrize("case_id", sorted(FRAME_CASES))
def test_rerecording_a_frame_case_reproduces_its_expectation(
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
