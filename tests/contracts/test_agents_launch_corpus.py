"""Agents launch vector family: local and remote spawn, hub-flow codes and the launcher guard.

The committed corpus is read through ``agents_launch_corpus``. The required case ids, their
kinds and the production seam each one exercises are constants in this file, so editing the
committed JSON cannot relax them. Every test looks its case up by id and asserts it exists
before reading it, so a missing case fails on that assertion.

A case must change outcome when its seam is broken, and a process launch reached anywhere on
its path must fail its replay through the launcher's no-subprocess guard. Every launch entry
point is first replaced by a recording tripwire, so no test here can start a real process
whatever state the guard is in.
"""

from __future__ import annotations

import importlib
import json
import shutil
import subprocess
from collections.abc import Iterator, Mapping
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, NoReturn

import pytest

from gobby.servers.provider_model_discovery import is_loopback_model_endpoint
from tests.contracts import agents_launch_corpus
from tests.contracts.agents_launcher import GUARDED_CALLS, LaunchGuardViolation

pytestmark = pytest.mark.unit

CONTRACTS_DIR = Path(__file__).resolve().parent
CORPUS_DIR = CONTRACTS_DIR / "agents_launch"
NODE_COMMANDS_DOC = "docs/contracts/node-commands.md"
CASE_KINDS = (
    "local_spawn",
    "local_spawn_tool",
    "remote_spawn",
    "remote_spawn_tool",
    "remote_cancel",
)
_EXECUTOR = "gobby.agents.spawn_executor"
_REMOTE = "gobby.hub.remote_spawn"
_TOOL = "gobby.mcp_proxy.tools.spawn_agent._implementation"
_ROUTING = "gobby.mcp_proxy.tools.spawn_agent._remote_routing"


@dataclass(frozen=True)
class Required:
    """One required case: its kind and the production seam (``module[:object]``, name)."""

    kind: str
    seam: tuple[str, str]


SPAWN_CASES: dict[str, Required] = {
    "local-claude-launch": Required("local_spawn", (_EXECUTOR, "_spawn_claude_terminal")),
    "local-codex-launch": Required("local_spawn", (_EXECUTOR, "_spawn_codex_terminal")),
    "local-grok-launch": Required("local_spawn", (_EXECUTOR, "_spawn_grok_terminal")),
    "local-droid-launch": Required("local_spawn", (_EXECUTOR, "_spawn_droid_terminal")),
    "local-agy-launch": Required("local_spawn", (_EXECUTOR, "_spawn_agy_terminal")),
    "local-droid-not-on-path": Required("local_spawn", (_EXECUTOR, "_spawn_droid_terminal")),
    "local-unknown-provider": Required("local_spawn", (_EXECUTOR, "SpawnResult")),
    "local-unsupported-sandbox-request": Required(
        "local_spawn", (_EXECUTOR, "_unsupported_sandbox_request_error")
    ),
    "local-sandboxed-launch": Required(
        "local_spawn", ("gobby.agents.spawn_executor_providers", "prepare_sandbox_launch")
    ),
    "local-prepare-typed-failure": Required("local_spawn", (_EXECUTOR, "_runtime_spawn")),
    "local-prepare-untyped-failure": Required("local_spawn", (_EXECUTOR, "_runtime_spawn")),
    "local-spawn-in-doubt": Required("local_spawn", (_EXECUTOR, "_runtime_spawn")),
    "local-placed-launch": Required("local_spawn_tool", (_TOOL, "run_placed_spawn")),
    "local-placed-preflight-refused": Required("local_spawn_tool", (_TOOL, "preflight_placement")),
    "local-placed-reserve-refused": Required("local_spawn_tool", (_TOOL, "run_placed_spawn")),
    "local-placed-bind-busy": Required(
        "local_spawn_tool", ("gobby.agents.spawn_placed", "_placed_runtime_spawn")
    ),
    "local-resume-session-launch": Required("local_spawn_tool", (_TOOL, "resolve_seat_resume")),
    "local-resume-session-refused": Required("local_spawn_tool", (_TOOL, "resolve_seat_resume")),
    "local-resume-seat-replaced": Required("local_spawn_tool", (_TOOL, "resumed_seat_plan")),
    "local-resume-seat-gone": Required("local_spawn_tool", (_TOOL, "resumed_seat_plan")),
    "remote-spawn-routes-one-frame": Required(
        "remote_spawn", ("gobby.hub.spawn_payload", "build_spawn_payload")
    ),
    "remote-loopback-endpoint-frame": Required(
        "remote_spawn", (_REMOTE, "resolve_spawn_generation_endpoint")
    ),
    "remote-machine-cap-reached": Required(
        "remote_spawn", (_REMOTE, "configured_max_active_agents")
    ),
    "remote-spawn-in-doubt-partial-delivery": Required(
        "remote_spawn", ("gobby.hub.spawn_payload", "build_spawn_payload")
    ),
    "remote-spawn-in-doubt-reply-lost": Required(
        "remote_spawn", ("gobby.hub.spawn_payload", "build_spawn_payload")
    ),
    "remote-spawn-refused-before-delivery": Required(
        "remote_spawn", (_REMOTE, "_settle_unlaunched")
    ),
    "remote-invalid-model": Required(
        "remote_spawn", (_REMOTE, "resolve_spawn_generation_endpoint")
    ),
    "remote-prepare-failed": Required("remote_spawn", (_REMOTE, "prepare_terminal_spawn")),
    "remote-sandbox-required": Required("remote_spawn", (_REMOTE, "definition_sandbox_config")),
    "remote-spawn-refused": Required("remote_spawn", (_REMOTE, "_refusal")),
    "remote-terminal-row-failed": Required("remote_spawn", (_REMOTE, "_settle_unlaunched")),
    "remote-lease-attach-failed": Required("remote_spawn", (_REMOTE, "_settle_unlaunched")),
    "remote-project-cap-reached": Required("remote_spawn_tool", (_ROUTING, "reserve_agent_slot")),
    "remote-resume-other-project-refused": Required(
        "remote_spawn_tool", (_ROUTING, "resolve_resume_target")
    ),
    "remote-resume-live-target-refused": Required(
        "remote_spawn_tool", (_ROUTING, "resolve_resume_target")
    ),
    "remote-resume-by-reference": Required(
        "remote_spawn_tool", (_ROUTING, "resolve_resume_target")
    ),
    "remote-resume-retype-by-grant": Required(
        "remote_spawn_tool", (_ROUTING, "resolve_resume_target")
    ),
    "remote-closed-task-refused": Required(
        "remote_spawn_tool", (_ROUTING, "resolve_spawn_task_context")
    ),
    "remote-closed-task-allowed": Required(
        "remote_spawn_tool", (_ROUTING, "resolve_spawn_task_context")
    ),
    "remote-cancel-not-stopped": Required(
        "remote_cancel", ("gobby.hub.remote_cancel:StoppedResult", "model_validate")
    ),
}
"""The local and remote spawn cases and the hub-flow code cases, by case id."""

HUB_FLOW_CODES: dict[str, str] = {
    "machine_cap_reached": "remote-machine-cap-reached",
    "spawn_in_doubt": "remote-spawn-in-doubt-reply-lost",
    "not_stopped": "remote-cancel-not-stopped",
}
"""Each recordable hub-flow result code and the case that records it."""

UNEMITTED_HUB_FLOW_CODE = "remote_loopback_endpoint"
UNEMITTED_LAUNCH_REFUSAL = "pending_recovery_refusal"
PROJECT_METADATA_PLAN = ".gobby/plans/gdaemon-projects-files-docs-family.md"
RECOVERY_DIR = ".project-update-recovery"
LOOPBACK_CASE = "remote-loopback-endpoint-frame"
MIN_CASES = len(SPAWN_CASES)
# Text no recorded output contains, so a stubbed path cannot pass as recorded output.
BROKEN_PATH = "corpus reach check: production path broken"


class _PathBrokenError(BaseException):
    """Raised by a seam the reach checks have stubbed out.

    It derives from ``BaseException`` so no ``except Exception`` handler on the launch path
    can swallow it and hide that the stubbed seam ran.
    """


def _broken(*_args: object, **_kwargs: object) -> NoReturn:
    raise _PathBrokenError(BROKEN_PATH)


@dataclass
class Tripwires:
    """The recording stubs standing in for the launch entry points, and what reached them."""

    reached: list[str] = field(default_factory=list)


@pytest.fixture(scope="module", autouse=True)
def hub_schema() -> Iterator[None]:
    """Migrate the cases' test-hub schema once, before any tripwire replaces a launch call.

    Migrating runs the schema tool as a process, which the tripwires and the launcher guard
    both forbid; a module-scoped fixture is set up before either is active.
    """
    with agents_launch_corpus.hub_schema():
        yield


@pytest.fixture(autouse=True)
def tripwires(monkeypatch: pytest.MonkeyPatch) -> Tripwires:
    """Replace every launch entry point with a stub that records it was reached."""
    wires = Tripwires()
    for name in GUARDED_CALLS:
        module_name, attribute = name.rsplit(".", 1)
        module = importlib.import_module(module_name)
        if not hasattr(module, attribute):
            continue

        def tripwire(*_args: object, _name: str = name, **_kwargs: object) -> None:
            wires.reached.append(_name)

        monkeypatch.setattr(module, attribute, tripwire)
    return wires


def _seam_target(seam: tuple[str, str]) -> tuple[object, str]:
    """Resolve ``module[:object]`` to the object that owns the seam's attribute."""
    path, attribute = seam
    module_name, _, qualname = path.partition(":")
    target: object = importlib.import_module(module_name)
    for part in filter(None, qualname.split(".")):
        target = getattr(target, part)
    return target, attribute


def _committed() -> tuple[dict[str, Any], list[dict[str, Any]]]:
    return agents_launch_corpus.load_corpus(CORPUS_DIR)


def _case(case_id: str) -> dict[str, Any] | None:
    _manifest, cases = _committed()
    return next((case for case in cases if case.get("id") == case_id), None)


def _outcome(case: dict[str, Any]) -> object:
    try:
        return agents_launch_corpus.replay_case(case)
    except _PathBrokenError:
        return BROKEN_PATH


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
        "schema_version": agents_launch_corpus.SCHEMA_VERSION,
        "layer": "agents_launch",
        "case_kinds": list(CASE_KINDS),
        "cannot_record": [],
    }


def _valid_case(case_id: str) -> dict[str, Any]:
    return {
        "id": case_id,
        "kind": "local_spawn",
        "provenance": "synthetic",
        "input": {"provider": "claude", "agent_name": "synthetic-agent"},
        "expect": {},
    }


def _offending_corpus(offender: str) -> tuple[dict[str, Any], list[dict[str, Any]], str]:
    """Return ``(manifest, cases, needle)``: a corpus whose one defect names ``needle``."""
    manifest = _valid_manifest()
    if offender == "stale_schema_version":
        return {**manifest, "schema_version": 0}, [], "schema_version"
    if offender == "unknown_kind":
        return manifest, [{**_valid_case("synthetic-kind"), "kind": "no-such-kind"}], "no-such-kind"
    if offender == "recorded_provenance":
        case = {**_valid_case("synthetic-provenance"), "provenance": "recorded"}
        return manifest, [case], "provenance"
    if offender == "duplicate_id":
        return manifest, [_valid_case("synthetic-twin"), _valid_case("synthetic-twin")], "twin"
    case = _valid_case("synthetic-name")
    case["input"]["agent_name"] = "unprefixed-agent"
    return manifest, [case], "unprefixed-agent"


def _write_corpus(root: Path, manifest: dict[str, Any], cases: list[dict[str, Any]]) -> Path:
    corpus = root / "agents_launch"
    (corpus / "cases").mkdir(parents=True)
    (corpus / "manifest.json").write_text(json.dumps(manifest))
    (corpus / "cases" / "synthetic.json").write_text(json.dumps({"cases": cases}))
    return corpus


@pytest.mark.parametrize(
    "offender",
    ["stale_schema_version", "unknown_kind", "recorded_provenance", "duplicate_id", "name"],
)
def test_loader_refuses_a_corpus_and_names_its_offender(offender: str, tmp_path: Path) -> None:
    manifest, cases, needle = _offending_corpus(offender)
    corpus = _write_corpus(tmp_path, manifest, cases)

    with pytest.raises(ValueError, match=needle):
        agents_launch_corpus.load_corpus(corpus)


def test_manifest_names_the_family_and_its_required_cases() -> None:
    manifest, _cases = _committed()

    assert manifest.get("layer") == "agents_launch", "the manifest names the family"
    assert manifest.get("schema_version") == agents_launch_corpus.SCHEMA_VERSION
    assert set(CASE_KINDS) <= set(manifest.get("case_kinds", [])), "every case kind is declared"
    missing = sorted(set(SPAWN_CASES) - set(manifest.get("required", {}).get("case", [])))
    assert missing == [], "the manifest lists every required spawn case"


def test_unemitted_hub_flow_code_is_listed_as_cannot_record_with_its_contract() -> None:
    manifest, cases = _committed()
    entries = [
        entry
        for entry in manifest.get("cannot_record", [])
        if entry.get("code") == UNEMITTED_HUB_FLOW_CODE
    ]

    assert len(entries) == 1, "the unemitted hub-flow code has one cannot_record entry"
    citation = str(entries[0].get("citation", ""))
    assert citation.startswith(NODE_COMMANDS_DOC), "the entry cites the node command contract"
    assert entries[0].get("reason"), "the entry says why Python cannot record it"
    document = (CONTRACTS_DIR.parents[1] / NODE_COMMANDS_DOC).read_text()
    assert UNEMITTED_HUB_FLOW_CODE in document, "the cited contract defines the code"
    recorded = [
        case["id"]
        for case in cases
        if (case.get("expect", {}).get("result") or {}).get("error_code") == UNEMITTED_HUB_FLOW_CODE
    ]
    assert recorded == [], "no case records a refusal Python never emits"


def test_unemitted_pending_recovery_refusal_is_listed_as_cannot_record() -> None:
    manifest, cases = _committed()
    entries = [
        entry
        for entry in manifest.get("cannot_record", [])
        if entry.get("code") == UNEMITTED_LAUNCH_REFUSAL
    ]

    assert len(entries) == 1, "the pending recovery refusal has one cannot_record entry"
    citation = str(entries[0].get("citation", ""))
    assert citation.startswith(PROJECT_METADATA_PLAN), "the entry cites the metadata guard plan"
    assert entries[0].get("reason"), "the entry says why Python cannot record it"
    repo = CONTRACTS_DIR.parents[1]
    assert RECOVERY_DIR in (repo / PROJECT_METADATA_PLAN).read_text(), (
        "the cited plan defines the recovery directory"
    )
    readers = sorted(
        str(path.relative_to(repo))
        for path in (repo / "src" / "gobby").rglob("*.py")
        if RECOVERY_DIR in path.read_text()
    )
    assert readers == [], "no Python launch path reads the recovery directory"
    recorded = [
        case["id"]
        for case in cases
        if (case.get("expect", {}).get("result") or {}).get("error_code")
        == UNEMITTED_LAUNCH_REFUSAL
    ]
    assert recorded == [], "no case records a refusal Python never emits"


@pytest.mark.parametrize("case_id", sorted(SPAWN_CASES))
def test_case_is_declared_with_its_kind_and_replays_to_its_recording(case_id: str) -> None:
    case = _case(case_id)

    assert case is not None, f"the corpus has no case {case_id}"
    assert case.get("kind") == SPAWN_CASES[case_id].kind, "the case has its required kind"
    assert "expect" in case, "the case carries its recorded output"
    assert agents_launch_corpus.replay_case(case) == case["expect"], "replay equals recording"


@pytest.mark.parametrize("case_id", sorted(SPAWN_CASES))
def test_case_runs_under_the_launcher_guard(
    case_id: str, monkeypatch: pytest.MonkeyPatch, tripwires: Tripwires
) -> None:
    case = _case(case_id)
    assert case is not None, f"the corpus has no case {case_id}"
    target, attribute = _seam_target(SPAWN_CASES[case_id].seam)

    def launch(*_args: object, **_kwargs: object) -> NoReturn:
        subprocess.run(["synthetic-provider"], check=False)
        raise _PathBrokenError(BROKEN_PATH)

    monkeypatch.setattr(target, attribute, launch)

    with pytest.raises(LaunchGuardViolation, match="subprocess.run"):
        agents_launch_corpus.replay_case(case)
    assert tripwires.reached == [], "the guarded launch never reached the entry point"


@pytest.mark.parametrize("case_id", sorted(SPAWN_CASES))
def test_case_changes_outcome_when_its_seam_is_broken(
    case_id: str, monkeypatch: pytest.MonkeyPatch
) -> None:
    case = _case(case_id)
    assert case is not None, f"the corpus has no case {case_id}"
    target, attribute = _seam_target(SPAWN_CASES[case_id].seam)
    monkeypatch.setattr(target, attribute, _broken)

    assert _outcome(case) != case.get("expect"), "breaking the seam changes the outcome"


@pytest.mark.parametrize("code", sorted(HUB_FLOW_CODES))
def test_each_recordable_hub_flow_code_is_recorded(code: str) -> None:
    case = _case(HUB_FLOW_CODES[code])

    assert case is not None, f"the corpus has no case {HUB_FLOW_CODES[code]}"
    result = case.get("expect", {}).get("result") or {}
    assert result.get("success") is False, "a hub-flow code is a refusal"
    assert result.get("error_code") == code, "the case records the hub-flow code"


def test_loopback_endpoint_spawn_is_recorded_as_one_frame_and_a_local_run() -> None:
    case = _case(LOOPBACK_CASE)

    assert case is not None, f"the corpus has no case {LOOPBACK_CASE}"
    expect = case.get("expect", {})
    result = expect.get("result") or {}
    assert result.get("success") is True, "Python sends a loopback endpoint spawn"
    assert "error_code" not in result, "Python refuses nothing for a loopback endpoint"
    spawns = [frame for frame in expect.get("frames", []) if frame["command"] == "agent.spawn"]
    assert len(spawns) == 1, "exactly one agent.spawn frame is sent"
    assert is_loopback_model_endpoint(spawns[0]["payload"].get("api_base")), (
        "the frame carries the loopback api_base unchanged"
    )
    runs = expect.get("rows", {}).get("agent_runs", [])
    assert any(row.get("is_local") is True for row in runs), "the run is marked local"


def test_every_definition_name_in_the_cases_is_synthetic() -> None:
    _manifest, cases = _committed()

    assert len(cases) >= MIN_CASES, f"the corpus holds at least {MIN_CASES} cases"
    offenders = [
        (case["id"], key, value)
        for case in cases
        for key, value in _strings_under(case, agents_launch_corpus.NAME_KEYS)
        if isinstance(value, str)
        and value != "default"
        and not value.startswith(agents_launch_corpus.SYNTHETIC_PREFIX)
    ]
    assert offenders == [], "every definition name a case carries is synthetic"


def test_recording_is_gated_and_reproduces_the_committed_expectations(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    _manifest, committed = _committed()
    assert len(committed) >= MIN_CASES, f"the corpus holds at least {MIN_CASES} cases"
    copy_dir = tmp_path / "agents_launch"
    shutil.copytree(CORPUS_DIR, copy_dir)

    def files() -> dict[str, str]:
        return {path.name: path.read_text() for path in sorted((copy_dir / "cases").glob("*.json"))}

    before = files()

    monkeypatch.delenv("GOBBY_CORPUS_RECORD", raising=False)
    agents_launch_corpus.record_corpus(copy_dir)
    assert files() == before, "without the record flag the case files are untouched"

    for path in sorted((copy_dir / "cases").glob("*.json")):
        document = json.loads(path.read_text())
        for case in document["cases"]:
            case.pop("expect", None)
        agents_launch_corpus.write_document(path, document)
    monkeypatch.setenv("GOBBY_CORPUS_RECORD", "1")
    agents_launch_corpus.record_corpus(copy_dir)

    _copy_manifest, recorded = agents_launch_corpus.load_corpus(copy_dir)
    assert {case["id"]: case.get("expect") for case in recorded} == {
        case["id"]: case.get("expect") for case in committed
    }, "re-recording reproduces every committed expectation"
