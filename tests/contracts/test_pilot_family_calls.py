"""Family files declare daemon-side calls and synthetic pipeline names beside the pilot's lists.

A family file may carry ``daemon_side`` and ``pipelines`` in the shapes of the pilot's blocks.
The loader refuses a malformed entry, an entry the pilot or another family already lists, and a
bundled pipeline name; the bundled names are read from the shared definitions directory at run
time, so no test names one. A family pipeline name is admitted on the pipeline run route for a
case of the declaring family only. Daemon-side entries join the pilot's list for the startup
check, because a startup entry carries no family.

Every family, server, tool and pipeline here is synthetic. The send checks read built
``httpx.Request`` objects and open no socket; the startup check runs against a database stand-in
that refuses its first transaction, so no daemon starts and no row is written.
"""

from __future__ import annotations

import copy
import json
import secrets
from collections.abc import Iterator, Mapping
from contextlib import contextmanager
from pathlib import Path
from typing import Any

import httpx
import pytest
import yaml

from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.hub.protocol import Transaction
from tests.contracts import pilot_family_calls, pilot_policy, recorder_v3_startup
from tests.contracts.pilot_policy import FamilyPolicyError, SendRefusedError
from tests.contracts.recorder_v3_seeds import case_project_id
from tests.contracts.recorder_v3_startup import StartupError
from tests.fixtures.bundled_references import SHARED_ROOT, bundled_references

pytestmark = pytest.mark.unit

ORIGIN = "http://127.0.0.1:47304"
FAMILY = "synthetic_gamma"
OTHER = "synthetic_delta"
PIPELINE = "synthetic-gamma-report"
SERVER = "synthetic-gamma-server"
DAEMON_SIDE: list[dict[str, Any]] = [
    {"kind": "mcp_call", "server": SERVER, "tool": "synthetic_lookup"},
    {
        "kind": "pipeline_mcp_step",
        "pipeline": PIPELINE,
        "server": SERVER,
        "tool": "synthetic_compose",
    },
    {"kind": "run_command", "argv": ["printf", "synthetic-gamma"]},
]
PILOT = pilot_policy.load_policy()


def _bundled_pipeline_names() -> list[str]:
    """Every bundled pipeline's name, read from the shared definitions directory."""
    names: list[str] = []
    for path in sorted((SHARED_ROOT / "workflows" / "pipelines").rglob("*.y*ml")):
        for document in yaml.safe_load_all(path.read_text(encoding="utf-8")):
            name = document.get("name") if isinstance(document, Mapping) else None
            if isinstance(name, str) and name and name not in names:
                names.append(name)
    return names


BUNDLED_PIPELINES = _bundled_pipeline_names()


class _DatabaseReached(Exception):
    """The startup passed every check and reached its first write."""


class _UnwritableDatabase(PostgresHubDatabase):
    """A database stand-in with no pool: its first transaction raises, so nothing is written."""

    def __init__(self) -> None:
        self.opened = 0

    @contextmanager
    def transaction(self) -> Iterator[Transaction]:
        self.opened += 1
        raise _DatabaseReached("the startup reached its first write")
        yield  # pragma: no cover - the stand-in never opens a transaction


def _document(family: str, **extra: Any) -> dict[str, Any]:
    return {"family": family, "cannot_record": [], "admits": [], **extra}


def _write_family(directory: Path, family: str, **extra: Any) -> None:
    directory.mkdir(parents=True, exist_ok=True)
    (directory / f"{family}.json").write_text(json.dumps(_document(family, **extra)))


def _load_error(directory: Path) -> str | None:
    try:
        pilot_policy.load_family_policies(directory)
    except FamilyPolicyError as error:
        return str(error)
    return None


def _families() -> dict[str, dict[str, Any]]:
    """The two synthetic families as the loader would return them: gamma declares the calls."""
    return {
        FAMILY: _document(FAMILY, daemon_side=copy.deepcopy(DAEMON_SIDE), pipelines=[PIPELINE]),
        OTHER: _document(OTHER),
    }


def _pipeline_refusal(tmp_path: Path, family: str, pipeline: str) -> str | None:
    """Check a pipeline run of ``pipeline`` by a case of ``family``; return the refusal."""
    name = f"{family}_pipeline_run"
    body = {"name": pipeline, "project_id": case_project_id(name), "background": False}
    case = {
        "name": name,
        "kind": "http",
        "family": family,
        "credential": "operator",
        "request": {"method": "POST", "path": "/api/pipelines/run", "query": {}, "headers": {}},
    }
    home = tmp_path / family / pipeline / ".gobby-home"
    home.mkdir(parents=True)
    operator = "gobby_" + secrets.token_hex(24)
    (home / "bootstrap.yaml").write_text(f"api_key: {operator}\n")
    request = httpx.Request(
        "POST",
        f"{ORIGIN}/api/pipelines/run",
        headers={"Authorization": f"Bearer {operator}", "Content-Type": "application/json"},
        content=json.dumps(body).encode(),
    )
    try:
        pilot_policy.check_send(
            request, case=case, run_root=home.parent, origin=ORIGIN, families=_families()
        )
    except SendRefusedError as error:
        return str(error)
    return None


def _calling_rule(server: str, tool: str) -> dict[str, Any]:
    effect = {"type": "mcp_call", "server": server, "tool": tool}
    body = {"event": "before_tool", "effects": [effect]}
    return {"definitions": {"rules": [{"name": "synthetic-gamma-call", "definition": body}]}}


def _startup_refusal(tmp_path: Path, entry: Mapping[str, Any]) -> tuple[str | None, int]:
    """Apply ``entry`` with the synthetic families; return the refusal and the writes begun."""
    database = _UnwritableDatabase()
    try:
        recorder_v3_startup.apply_pilot_startup(
            entry,
            database=database,
            home=tmp_path / ".gobby-home",
            project_root=tmp_path,
            machine_id="synthetic-machine",
            seed_dir=tmp_path,
            families=_families(),
        )
    except StartupError as error:
        return str(error), database.opened
    except _DatabaseReached:
        return None, database.opened
    return None, database.opened


def test_a_family_file_declaring_daemon_side_calls_and_pipelines_loads(tmp_path: Path) -> None:
    directory = tmp_path / "family_policy"
    _write_family(directory, FAMILY, daemon_side=copy.deepcopy(DAEMON_SIDE), pipelines=[PIPELINE])

    error = _load_error(directory)

    assert error is None, f"the loader refused daemon-side calls and pipelines: {error}"
    loaded = pilot_policy.load_family_policies(directory)[FAMILY]
    assert loaded["daemon_side"] == DAEMON_SIDE, "the loader changed the daemon-side entries"
    assert loaded["pipelines"] == [PIPELINE], "the loader changed the pipeline names"


@pytest.mark.parametrize(
    ("daemon_side", "message"),
    [
        ({"kind": "mcp_call", "server": SERVER, "tool": "t"}, "daemon_side must list call entries"),
        (["mcp_call"], "daemon_side must list call entries"),
        ([{"kind": "http_call", "server": SERVER, "tool": "t"}], "unknown daemon-side kind"),
        ([{"kind": ["mcp_call"], "server": SERVER, "tool": "t"}], "unknown daemon-side kind"),
        ([{"kind": {"mcp_call": 1}, "server": SERVER, "tool": "t"}], "unknown daemon-side kind"),
        ([{"kind": "mcp_call", "server": SERVER}], "may give only"),
        ([{"kind": "mcp_call", "server": "", "tool": "t"}], "names no server or no tool"),
        (
            [{"kind": "pipeline_mcp_step", "server": SERVER, "tool": "t", "arguments": {}}],
            "may give only",
        ),
        ([{"kind": "run_command", "argv": []}], "names no argv"),
        ([{"kind": "run_command", "argv": ["printf", 3]}], "names no argv"),
        ([copy.deepcopy(PILOT["daemon_side"][0])], "is already listed"),
    ],
    ids=[
        "not_a_list",
        "entry_not_a_mapping",
        "unknown_kind",
        "list_kind",
        "object_kind",
        "call_without_tool",
        "call_with_empty_server",
        "step_with_unknown_field",
        "command_without_argv",
        "command_with_non_text_argv",
        "entry_the_pilot_lists",
    ],
)
def test_a_malformed_daemon_side_entry_is_refused(
    tmp_path: Path, daemon_side: Any, message: str
) -> None:
    directory = tmp_path / "family_policy"
    _write_family(directory, FAMILY, daemon_side=daemon_side)

    error = _load_error(directory)

    assert error is not None and message in error, f"refused with {error!r}, not {message!r}"


@pytest.mark.parametrize(
    ("pipelines", "message"),
    [
        (PIPELINE, "pipelines must list pipeline names"),
        ([""], "pipelines must list pipeline names"),
        ([7], "pipelines must list pipeline names"),
        ([PILOT["pipelines"][0]], "is already listed"),
        ([PIPELINE, PIPELINE], "is already listed"),
    ],
    ids=["not_a_list", "empty_name", "non_text_name", "name_the_pilot_lists", "name_listed_twice"],
)
def test_a_malformed_pipelines_list_is_refused(
    tmp_path: Path, pipelines: Any, message: str
) -> None:
    directory = tmp_path / "family_policy"
    _write_family(directory, FAMILY, pipelines=pipelines)

    error = _load_error(directory)

    assert error is not None and message in error, f"refused with {error!r}, not {message!r}"


def test_a_pipeline_name_is_declared_once_across_families(tmp_path: Path) -> None:
    directory = tmp_path / "family_policy"
    _write_family(directory, FAMILY, pipelines=[PIPELINE])
    _write_family(directory, OTHER, pipelines=[PIPELINE])

    error = _load_error(directory)

    assert error is not None and "is already listed" in error, (
        f"a pipeline name listed by two families was refused with {error!r}"
    )


@pytest.mark.parametrize("key", ["pipelines", "daemon_side"])
@pytest.mark.parametrize(
    "index",
    range(len(BUNDLED_PIPELINES)),
    ids=[f"bundled_pipeline_{index}" for index in range(len(BUNDLED_PIPELINES))],
)
def test_a_bundled_pipeline_name_is_refused(tmp_path: Path, key: str, index: int) -> None:
    # Synthetic definitions only: a family may not list or call into a bundled pipeline. The
    # parameter is an index, so a failure report never prints the bundled name.
    bundled = BUNDLED_PIPELINES[index]
    directory = tmp_path / "family_policy"
    step = {"kind": "pipeline_mcp_step", "pipeline": bundled, "server": SERVER, "tool": "t"}
    declared: dict[str, list[Any]] = (
        {"pipelines": [bundled]} if key == "pipelines" else {"daemon_side": [step]}
    )
    _write_family(directory, FAMILY, **declared)

    error = _load_error(directory)

    # The message is checked by substring and the bundled name is never printed.
    refused = error is not None and "is a bundled definition" in error
    assert refused, f"a bundled pipeline name in {key} was not refused as bundled"
    known = bundled in bundled_references().names
    assert known, "the name is not in the shared bundled source"


def test_check_send_admits_a_declared_pipeline_for_the_declaring_family_only(
    tmp_path: Path,
) -> None:
    own = _pipeline_refusal(tmp_path / "own", FAMILY, PIPELINE)

    assert own is None, f"the declared pipeline run was refused: {own}"
    other = _pipeline_refusal(tmp_path / "other", OTHER, PIPELINE)
    assert other is not None and "names no listed pipeline" in other, (
        f"another family's case ran the declared pipeline: {other}"
    )
    undeclared = _pipeline_refusal(tmp_path / "undeclared", FAMILY, "synthetic-gamma-undeclared")
    assert undeclared is not None and "names no listed pipeline" in undeclared, (
        f"an undeclared pipeline name was admitted: {undeclared}"
    )
    pilot = _pipeline_refusal(tmp_path / "pilot", OTHER, PILOT["pipelines"][0])
    assert pilot is None, f"the pilot's own pipeline was refused: {pilot}"


def test_admitted_pipelines_scopes_family_names_to_the_declaring_family() -> None:
    # The corpus checks re-check pipeline names through this function, as check_send does.
    families = _families()

    own = pilot_family_calls.admitted_pipelines(PILOT, families, {"family": FAMILY})

    assert own == [*PILOT["pipelines"], PIPELINE], f"the declaring family's case admits {own}"
    other = pilot_family_calls.admitted_pipelines(PILOT, families, {"family": OTHER})
    assert other == PILOT["pipelines"], f"another family's case admits {other}"
    familyless = pilot_family_calls.admitted_pipelines(PILOT, families, {"name": "synthetic"})
    assert familyless == PILOT["pipelines"], f"a case with no family admits {familyless}"


def test_the_effective_policy_admits_a_family_daemon_side_call() -> None:
    policy = copy.deepcopy(PILOT)
    merged = pilot_policy.effective_policy(policy, _families())
    declared = _calling_rule(SERVER, "synthetic_lookup")["definitions"]

    problems = recorder_v3_startup.check_daemon_side_calls(declared, policy=merged)

    assert problems == [], f"a daemon-side call the family declares was refused: {problems}"
    moved = _calling_rule(SERVER, "synthetic_other")["definitions"]
    assert recorder_v3_startup.check_daemon_side_calls(moved, policy=merged), (
        "a call differing in its tool passed the merged daemon-side list"
    )
    assert policy == PILOT, "merging the family lists changed the pilot policy"
    assert merged["pipelines"] == PILOT["pipelines"], (
        "a family pipeline name joined the inventory for every family"
    )


def test_pilot_startup_checks_daemon_side_calls_against_the_family_files(tmp_path: Path) -> None:
    refusal, opened = _startup_refusal(
        tmp_path / "declared", _calling_rule(SERVER, "synthetic_lookup")
    )

    assert refusal is None and opened == 1, (
        f"the startup refused a daemon-side call a family declares: {refusal}"
    )
    refusal, opened = _startup_refusal(
        tmp_path / "undeclared", _calling_rule(SERVER, "synthetic_other")
    )
    assert refusal is not None and "not on the daemon_side list" in refusal and opened == 0, (
        f"an undeclared daemon-side call was not refused before any write: {refusal}"
    )
