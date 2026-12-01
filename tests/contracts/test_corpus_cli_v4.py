"""Coverage and replay inputs for the V4 CLI goldens."""

import json
import os
import re
from collections import defaultdict
from collections.abc import Mapping
from pathlib import Path
from typing import Any
from uuid import uuid4

import pytest

from tests.contracts import pilot_family, pilot_scan
from tests.contracts.cli_golden_drift import stale_goldens
from tests.contracts.cli_send_policy import check_cli_send
from tests.contracts.v3_pins import CLI_V4
from tests.fixtures.hub_guard import harness_database_name

pytestmark = pytest.mark.unit

FAMILY = "cli_v4"
PREFIX = "CLI gobby "
SELECTOR = re.compile(
    r"^CLI gobby (memory|skills|embeddings|feedback|observations|test-quality|test-types)( |$)"
)
GROUPS = {
    "embeddings",
    "feedback",
    "memory",
    "memory dream",
    "observations",
    "skills",
    "skills hub",
    "skills meta",
    "test-quality",
    "test-types",
}
DEFERRED_ROWS = {
    f"{PREFIX}{row} success path"
    for row in (
        "embeddings doctor",
        "embeddings switch",
        "memory clear-graph",
        "memory graph-counts",
        "memory rebuild-graph",
        "memory reindex-embeddings",
        "skills search",
        "skills update",
    )
}
# The graph rebuild success the family cannot record, and the in-process tests that cover its
# result instead, each named as a pytest node id in the row's reason.
REBUILD_GRAPH_ROW = f"{PREFIX}memory rebuild-graph success path"
REBUILD_GRAPH_OWNER = "Rust memory graph chunk"
REBUILD_GRAPH_CAUSE = (
    "The CLI's --wait output depends on whether its first status poll sees the rebuild job"
    " still running (src/gobby/cli/memory/graph.py:245-264), so no deterministic golden exists."
)
REBUILD_GRAPH_COVERAGE = (
    "tests/cli/test_memory_coverage.py::TestRebuildGraph::test_rebuild_graph_success",
    "tests/memory/test_manager_knowledge_graph_wiring.py::TestGraphDelegation"
    "::test_rebuild_knowledge_graph_marks_successful_memories_processed",
)
WRITE_TABLES = {
    "memory create": "memories",
    "memory dedupe": "memories",
    "memory delete": "memories",
    "memory dream revert": "memory_dream_runs",
    "memory restore": "memories",
    "memory update": "memories",
    "skills disable": "skills",
    "skills enable": "skills",
    "skills hub add": "config_store",
    "skills install": "skills",
    "skills meta set": "skills",
    "skills meta unset": "skills",
    "skills remove": "skills",
}
FILE_WRITERS = {"memory backup", "skills init", "skills new"}
# The interval at which `memory dream` polls its run (src/gobby/cli/memory/dream.py).
DREAM_POLL_MS = 2000
# Cases whose CLI reports a failure yet exits 0, each with its known-bad tag.
FALSE_SUCCESSES = {
    "cli_v4_memory_reindex_embeddings_unconfigured": (
        "known_bad_candidate:cli-memory-reindex-unconfigured-exits-zero"
    ),
    "cli_v4_skills_search_unknown_hub": "known_bad_candidate:cli-skills-search-hides-unknown-hub",
}
MEMORY_BASELINES = {
    "cli_v4_memory_dream_unsupported_prompt_syntax",
    "cli_v4_memory_dream_status_unsupported_prompt_syntax",
    "cli_v4_memory_invalidate_tracked_rebuild",
    "cli_v4_memory_rebuild_graph_unsupported_prompt_syntax",
}


def _owned_rows() -> set[str]:
    return {key for key in pilot_family.ledger_keys() if SELECTOR.match(key)}


@pytest.fixture(scope="module")
def v4_cases() -> list[dict[str, Any]]:
    """Load the recorded cases through the corpus reader."""
    return pilot_family.family_cases(FAMILY)


@pytest.fixture(scope="module")
def cases_by_row(v4_cases: list[dict[str, Any]]) -> Mapping[str, list[dict[str, Any]]]:
    """Group the V4 recordings by ledger row."""
    grouped = defaultdict[str, list[dict[str, Any]]](list)
    for case in v4_cases:
        grouped[case["ledger_key"]].append(case)
    return grouped


def test_v4_covers_every_owned_row(cases_by_row: Mapping[str, list[dict[str, Any]]]) -> None:
    """Each ledger row, including each deferred success, records a CLI invocation."""
    owned = _owned_rows()
    assert len(owned) == 61, f"V4 ledger row count changed: {len(owned)}"
    recorded = set(cases_by_row)
    assert recorded == owned, (
        f"V4 recording coverage differs from the ledger: "
        f"missing {sorted(owned - recorded)}, extra {sorted(recorded - owned)}"
    )


def test_v4_groups_pin_help_and_unknown_commands(
    cases_by_row: Mapping[str, list[dict[str, Any]]],
) -> None:
    """Each group records both help and an unknown subcommand."""
    missing = []
    for group in sorted(GROUPS):
        words = group.split()
        cases = cases_by_row.get(f"{PREFIX}{group}", [])
        if not any(
            case["invocation"]["argv"] == [*words, "--help"] and case["response"]["exit"] == 0
            for case in cases
        ):
            missing.append(f"{group}: help")
        if not any(
            case["response"]["exit"] == 2 and "No such command" in case["response"]["stderr"]
            for case in cases
        ):
            missing.append(f"{group}: unknown subcommand")
    assert not missing, f"V4 group recordings missing: {missing}"


def test_v4_leaves_pin_successes_and_refusals(
    cases_by_row: Mapping[str, list[dict[str, Any]]],
) -> None:
    """Each leaf records a refusal and either a successful verb or a policy deferral."""
    missing = []
    for key in sorted(_owned_rows() - {f"{PREFIX}{group}" for group in GROUPS}):
        cases = cases_by_row.get(key, [])
        if not any(case["response"]["exit"] != 0 for case in cases):
            missing.append(f"{key}: refusal")
        if f"{key} success path" in DEFERRED_ROWS:
            continue
        if not any(
            case["response"]["exit"] == 0 and "--help" not in case["invocation"]["argv"]
            for case in cases
        ):
            missing.append(f"{key}: successful verb")
    assert not missing, f"V4 leaf recordings missing: {missing}"


def test_v4_writers_pin_recorded_changes(
    cases_by_row: Mapping[str, list[dict[str, Any]]],
) -> None:
    """Persisted writes carry their observed database or file change."""
    missing_tables = [
        row
        for row, table in WRITE_TABLES.items()
        if not any(
            case["response"]["exit"] == 0
            and entry["table"] == table
            and pilot_family.has_recorded_delta({"db_delta": [entry]})
            for case in cases_by_row.get(f"{PREFIX}{row}", [])
            for entry in case.get("db_delta", [])
        )
    ]
    missing_files = [
        row
        for row in sorted(FILE_WRITERS)
        if not any(
            case["response"]["exit"] == 0
            and entry["channel"] == "cli_files_write"
            and entry.get("recorded")
            and (
                row != "skills init"
                or {"change": "created", "path": ".gobby/skills/"} in entry["recorded"]
            )
            for case in cases_by_row.get(f"{PREFIX}{row}", [])
            for entry in case.get("side_effects", [])
        )
    ]
    assert not (missing_tables or missing_files), (
        f"V4 writes missing observed changes: {missing_tables + missing_files}"
    )


def test_v4_invalidate_and_dream_apply_pin_memory_effects(
    v4_cases: list[dict[str, Any]],
) -> None:
    """Require the observed link removal and the non-dry-run dream's applied journal."""
    cases = {case["name"]: case for case in v4_cases}
    invalidate_name = "cli_v4_memory_invalidate_tracked_rebuild"
    dream_name = "cli_v4_memory_dream_apply"
    seeded_memory_id = "b4440000-0000-4000-8000-000000000001"
    assert {invalidate_name, dream_name} <= cases.keys(), "Missing V4 memory writer goldens"

    invalidate = cases[invalidate_name]
    assert invalidate["invocation"]["argv"] == ["memory", "invalidate", "--yes"]
    assert invalidate["response"]["exit"] == 0
    assert any(
        table == "memory_crossrefs"
        and row["source_id"] == seeded_memory_id
        and row["target_id"] == "b4440000-0000-4000-8000-000000000002"
        for table, row in pilot_family.recorded_rows(invalidate, "removed")
    ), "Expected memory invalidate to remove the seeded cross-reference"

    dream = cases[dream_name]
    assert "--dry-run" not in dream["invocation"]["argv"]
    assert dream["response"]["exit"] == 0
    assert any(
        table == "memory_dream_runs" and row["status"] == "completed" and row["dry_run"] is False
        for table, row in pilot_family.recorded_rows(dream, "added")
    ), "Expected a completed applying dream run"
    assert any(
        table == "cli_v4_dream_journal"
        and row["memory_id"] == seeded_memory_id
        and row["action"] == "keep"
        and row["applied"] is True
        and row["status"] == "completed"
        and row["dry_run"] is False
        for table, row in pilot_family.recorded_rows(dream, "added")
    ), "Expected an applied keep action for the seeded memory in a completed applying run"
    assert any(
        table == "memories"
        and row["key"]["id"] == seeded_memory_id
        and row["column"] == "last_dreamed_at"
        and row["before"] is None
        and row["after"] is not None
        for table, row in pilot_family.recorded_rows(dream, "changed")
    ), "Expected the applying dream to stamp the seeded memory"


def test_v4_preserves_memory_baselines(v4_cases: list[dict[str, Any]]) -> None:
    """Pin the four Python baselines for comparison with the native memory commands."""
    actual = {case["name"]: case for case in v4_cases}
    assert not (missing := MEMORY_BASELINES - actual.keys()), (
        f"V4 memory baselines missing: {sorted(missing)}"
    )
    for name in MEMORY_BASELINES:
        assert actual[name].get("waiver") is None, name
    graph = actual["cli_v4_memory_rebuild_graph_unsupported_prompt_syntax"]
    assert graph["response"]["exit"] == 0
    assert "Done: ?/? memories extracted, 0 errors" in graph["response"]["stdout"]
    assert "known_bad_candidate:cli-memory-graph-rebuild-unconfigured-success" in graph.get(
        "tags", ()
    )


def test_v4_templates_and_goldens_pass_the_cli_send_policy(
    tmp_path: Path, v4_cases: list[dict[str, Any]]
) -> None:
    """Validate template invocations before recording and validate the goldens afterward."""
    templates = sorted((pilot_family.V3_DIR / "templates").glob("cli_v4_*.json"))
    authored = [json.loads(path.read_text(encoding="utf-8")) for path in templates]
    assert {case["ledger_key"] for case in authored} == _owned_rows()
    assert all(len(case["name"]) != 43 for case in authored)
    home, cwd = tmp_path.resolve() / "home", tmp_path.resolve() / "cwd"
    home.mkdir()
    cwd.mkdir()
    database = harness_database_name(os.getpid(), uuid4().hex[:12])
    database_url = f"postgresql://gobby_test:gobby_test@127.0.0.1:60892/{database}"
    for case in authored + v4_cases:
        check_cli_send(case, home=home, cwd=cwd, database_url=database_url)


def test_v4_policy_matches_deferrals() -> None:
    """The family documents every absent success with its cause and owner."""
    path = pilot_family.CONTRACTS_DIR / "family_policy" / f"{FAMILY}.json"
    policy = json.loads(path.read_text(encoding="utf-8"))
    entries = {entry["item"]: entry for entry in policy["cannot_record"]}
    assert entries.keys() == DEFERRED_ROWS
    assert all(entry["reason"] and entry["owner"] for entry in entries.values())
    rebuild = entries[REBUILD_GRAPH_ROW]
    assert rebuild["owner"] == REBUILD_GRAPH_OWNER
    assert rebuild["reason"].startswith(REBUILD_GRAPH_CAUSE), rebuild["reason"]
    missing = []
    for node in REBUILD_GRAPH_COVERAGE:
        test_file, *names = node.split("::")
        source = (pilot_family.REPO_ROOT / test_file).read_text(encoding="utf-8")
        if node not in rebuild["reason"] or not all(
            re.search(rf"^\s*(?:class|(?:async\s+)?def)\s+{name}\b", source, re.MULTILINE)
            for name in names
        ):
            missing.append(node)
    assert not missing, f"the rebuild-graph deferral names no covering test {missing}"


def test_v4_goldens_are_pinned_in_manifest_order(v4_cases: list[dict[str, Any]]) -> None:
    """Every recorded V4 file appears in manifest order in the family pin."""
    expected = tuple(f"{case['name']}.json" for case in v4_cases)
    assert expected, "V4 has no recordings to pin"
    assert CLI_V4 == expected


def test_v4_files_use_synthetic_definitions(v4_cases: list[dict[str, Any]]) -> None:
    """Scan the definitions and recordings under the synthetic-only startup."""
    assert pilot_family.startup(FAMILY).get("synthetic_only") is True
    assert not (names := pilot_family.bundled_name_findings(v4_cases, (FAMILY,))), names
    templates = sorted((pilot_family.V3_DIR / "templates").glob("cli_v4_*.json"))
    seeds = sorted((pilot_family.V3_DIR / "seeds").glob("cli_v4_*.sql"))
    paths = {*templates, *seeds, *pilot_family.family_files(v4_cases, (FAMILY,))}
    assert not (findings := pilot_scan.scan_dirs(sorted(paths))), findings


def test_v4_error_reports_that_exit_zero_are_known_bad(v4_cases: list[dict[str, Any]]) -> None:
    """A refusal the CLI reports while exiting 0 is pinned as Python behaves, tagged known bad."""
    cases = {case["name"]: case for case in v4_cases}
    assert not (missing := FALSE_SUCCESSES.keys() - cases.keys()), sorted(missing)
    untagged = [
        name
        for name, tag in sorted(FALSE_SUCCESSES.items())
        if cases[name]["response"]["exit"] != 0 or tag not in cases[name].get("tags", ())
    ]
    assert not untagged, f"V4 exit-0 refusals without their known-bad tag: {untagged}"


def test_v4_loopback_model_replies_outlast_the_dream_status_poll() -> None:
    """Each scripted model reply is held past one status poll, so every poll order prints alike.

    `memory dream` prints each distinct checkpoint it sees while it polls the run, and the run
    holds its sweep-open checkpoint while the model call is in flight. A reply paced longer than
    one poll interval puts a poll inside that window on every run.
    """
    startup = pilot_family.manifest()["startup"][FAMILY]
    replies = [
        (name, reply)
        for name, fake in startup.get("loopback_fakes", {}).items()
        for reply in fake["replies"]
        if reply["path"].endswith("/chat/completions")
    ]
    assert replies, "the V4 startup scripts no loopback model reply"
    unpaced = [name for name, reply in replies if reply.get("delay_ms", 0) <= DREAM_POLL_MS]
    assert not unpaced, f"V4 loopback model replies not held past one status poll: {unpaced}"


def _generation_endpoint_fakes(config: Mapping[str, Any]) -> set[str]:
    """The loopback fakes a startup config serves as a generation endpoint's api_base."""
    return {
        match.group(1)
        for key, value in config.items()
        if key.startswith("ai.generation.endpoints.") and key.endswith(".api_base")
        if (match := re.fullmatch(r"@loopback:([a-z0-9_]+)@.*", str(value)))
    }


def test_v4_cases_capturing_a_generation_endpoint_fake_run_on_their_own_daemon() -> None:
    """A capture of a fake the startup serves as a generation endpoint never holds a probe.

    The daemon probes every configured generation endpoint's model list when it starts and once
    a minute after that (src/gobby/servers/generation_endpoint_health.py). On the family's
    shared daemon a probe lands inside whichever case is open when the minute turns, so its
    capture gains a GET that depends on how many cases ran first. A daemon of the case's own
    takes its start probe before the case opens, and the case ends before the next probe.
    """
    startup = pilot_family.manifest()["startup"][FAMILY]
    endpoint_fakes = _generation_endpoint_fakes(startup.get("config", {}))
    assert endpoint_fakes, "the V4 startup serves no loopback fake as a generation endpoint"
    capturing: dict[str, Any] = {}
    for path in sorted((pilot_family.V3_DIR / "templates").glob("cli_v4_*.json")):
        template = json.loads(path.read_text(encoding="utf-8"))
        captured = {
            str(name)
            for effect in template.get("side_effects", [])
            if effect["channel"] == "provider_loopback"
            for name in effect["match"]["fakes"]
        }
        if captured & endpoint_fakes:
            capturing[str(template["name"])] = template.get("daemon")
    assert capturing, "no V4 template captures a generation endpoint fake"
    shared = sorted(name for name, daemon in capturing.items() if daemon != "own")
    assert not shared, f"V4 generation endpoint captures on the shared daemon: {shared}"


def test_v4_goldens_match_their_templates(v4_cases: list[dict[str, Any]]) -> None:
    """Every V4 template has a golden recorded from its current text."""
    assert v4_cases, "V4 has no recordings"
    assert not (stale := stale_goldens(FAMILY)), f"V4 goldens need a re-record: {stale}"
