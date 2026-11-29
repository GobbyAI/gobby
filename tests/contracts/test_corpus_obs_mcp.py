"""The metrics and feedback tool and route corpus: its cases, rows, pins, daemons, shapes and lint.

Every test reads the committed corpus and first requires the family's cases to exist, so none
passes on an absent corpus. ``CASES`` names every http case with its ledger key and the status
a probe recording of the Python routes answered, and ``MCP_CASES`` names every tool case with
whether it succeeds; a recording that answers otherwise is recorded as Python answers, and these
tables change with it. The two successes no recording daemon can reach are recorded in-process
(``feedback_inprocess``) and only named here.
"""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

from tests.contracts import feedback_inprocess, pilot_family, pilot_policy, pilot_scan, rules_corpus

FAMILY = "obs_mcp"
FAMILIES = (FAMILY,)
PREFIX = "obs_mcp_"
PIN = ("obs_mcp", "OBS_MCP")
# The feedback batch route and its run reads, keyed as the product's router declares them; a
# handler the router no longer has leaves its row empty, which the ledger-row test refuses.
_ROUTE_KEYS = feedback_inprocess.feedback_route_keys()
POST_REVIEW = _ROUTE_KEYS.get(feedback_inprocess.BATCH_HANDLER, "")
ENTRIES = "HTTP GET /api/feedback/entries"
RUNS = "HTTP GET /api/feedback/runs"
STATUS = "HTTP GET /api/feedback/status"
LATEST = _ROUTE_KEYS.get(feedback_inprocess.LATEST_HANDLER, "")
RUN = _ROUTE_KEYS.get(feedback_inprocess.RUN_HANDLER, "")
OBSERVATIONS = _ROUTE_KEYS.get(feedback_inprocess.OBSERVATIONS_HANDLER, "")
RESULTS = _ROUTE_KEYS.get(feedback_inprocess.RESULTS_HANDLER, "")
FEEDBACK_ROUTES = (POST_REVIEW, ENTRIES, RUNS, STATUS, LATEST, RUN, OBSERVATIONS, RESULTS)
FEEDBACK_TOOLS = ("get_review_observations", "get_review_results", "submit_review")
METRICS_TOOLS = (
    "get_tool_metrics",
    "get_provider_capacity",
    "get_top_tools",
    "get_failing_tools",
    "get_tool_success_rate",
    "reset_metrics",
    "reset_tool_metrics",
    "cleanup_old_metrics",
    "get_retention_stats",
    "get_usage_report",
    "get_usage_ledger",
    "get_session_tools",
    "get_rule_metrics",
    "get_skill_metrics",
    "get_metrics_timeseries",
)


def tool(server: str, name: str) -> str:
    return f"MCP {server}:{name}"


SUBMIT = tool("gobby-feedback", "submit_review")
ROWS = (
    *FEEDBACK_ROUTES,
    *(tool("gobby-feedback", name) for name in FEEDBACK_TOOLS),
    *(tool("gobby-metrics", name) for name in METRICS_TOOLS),
)
# Rows whose success only the in-process recording holds, with that recording's name.
INPROCESS_SUCCESS = {SUBMIT: feedback_inprocess.SUBMIT_ACCEPTED}
CASES: dict[str, tuple[str, int]] = {
    "obs_mcp_feedback_entries_seeded": (ENTRIES, 200),
    "obs_mcp_feedback_entries_filtered": (ENTRIES, 200),
    "obs_mcp_feedback_entries_bad_kind": (ENTRIES, 422),
    "obs_mcp_feedback_entries_bad_limit": (ENTRIES, 400),
    "obs_mcp_feedback_entries_none": (ENTRIES, 401),
    "obs_mcp_feedback_runs_seeded": (RUNS, 200),
    "obs_mcp_feedback_runs_bad_limit": (RUNS, 400),
    "obs_mcp_feedback_runs_none": (RUNS, 401),
    "obs_mcp_feedback_status_seeded": (STATUS, 200),
    "obs_mcp_feedback_status_none": (STATUS, 401),
    "obs_mcp_feedback_latest_seeded": (LATEST, 200),
    "obs_mcp_feedback_latest_empty": (LATEST, 404),
    "obs_mcp_feedback_latest_none": (LATEST, 401),
    "obs_mcp_feedback_run_by_id": (RUN, 200),
    "obs_mcp_feedback_run_unknown": (RUN, 404),
    "obs_mcp_feedback_run_none": (RUN, 401),
    "obs_mcp_feedback_observations_first_page": (OBSERVATIONS, 200),
    "obs_mcp_feedback_observations_last_page": (OBSERVATIONS, 200),
    "obs_mcp_feedback_observations_unknown_run": (OBSERVATIONS, 400),
    "obs_mcp_feedback_observations_bad_limit": (OBSERVATIONS, 400),
    "obs_mcp_feedback_observations_none": (OBSERVATIONS, 401),
    "obs_mcp_feedback_results_completed": (RESULTS, 200),
    "obs_mcp_feedback_results_partial": (RESULTS, 200),
    "obs_mcp_feedback_results_unknown_run": (RESULTS, 400),
    "obs_mcp_feedback_results_none": (RESULTS, 401),
    "obs_mcp_feedback_review_no_rows": (POST_REVIEW, 200),
    "obs_mcp_feedback_review_run_in_progress": (POST_REVIEW, 200),
    "obs_mcp_feedback_review_prompt_missing": (POST_REVIEW, 500),
    "obs_mcp_feedback_review_dry_run_prompt_missing": (POST_REVIEW, 500),
    "obs_mcp_feedback_review_reviewer_unset": (POST_REVIEW, 500),
    "obs_mcp_feedback_review_dry_run_reviewer_unset": (POST_REVIEW, 500),
    "obs_mcp_feedback_review_none": (POST_REVIEW, 401),
}
_FB = "gobby-feedback"
_M = "gobby-metrics"
MCP_CASES: dict[str, tuple[str, bool]] = {
    "obs_mcp_feedback_tool_observations_seeded": (tool(_FB, "get_review_observations"), True),
    "obs_mcp_feedback_tool_observations_unknown_run": (
        tool(_FB, "get_review_observations"),
        False,
    ),
    "obs_mcp_feedback_tool_results_completed": (tool(_FB, "get_review_results"), True),
    "obs_mcp_feedback_tool_results_partial": (tool(_FB, "get_review_results"), False),
    "obs_mcp_feedback_tool_submit_no_session": (SUBMIT, False),
    "obs_mcp_feedback_tool_submit_unknown_run": (SUBMIT, False),
    "obs_mcp_metrics_tool_metrics_project": (tool(_M, "get_tool_metrics"), True),
    "obs_mcp_metrics_tool_metrics_unknown_argument": (tool(_M, "get_tool_metrics"), False),
    "obs_mcp_metrics_top_tools_by_success": (tool(_M, "get_top_tools"), True),
    "obs_mcp_metrics_top_tools_unknown_argument": (tool(_M, "get_top_tools"), False),
    "obs_mcp_metrics_failing_tools_threshold": (tool(_M, "get_failing_tools"), True),
    "obs_mcp_metrics_failing_tools_unknown_argument": (tool(_M, "get_failing_tools"), False),
    "obs_mcp_metrics_success_rate_hit": (tool(_M, "get_tool_success_rate"), True),
    "obs_mcp_metrics_success_rate_miss": (tool(_M, "get_tool_success_rate"), True),
    "obs_mcp_metrics_success_rate_no_project": (tool(_M, "get_tool_success_rate"), True),
    "obs_mcp_metrics_success_rate_unknown_argument": (tool(_M, "get_tool_success_rate"), False),
    "obs_mcp_metrics_reset_metrics_by_tool": (tool(_M, "reset_metrics"), True),
    "obs_mcp_metrics_reset_metrics_no_filter": (tool(_M, "reset_metrics"), False),
    "obs_mcp_metrics_reset_metrics_no_project": (tool(_M, "reset_metrics"), False),
    "obs_mcp_metrics_reset_metrics_project_argument": (tool(_M, "reset_metrics"), False),
    "obs_mcp_metrics_reset_tool_metrics_project_wide": (tool(_M, "reset_tool_metrics"), True),
    "obs_mcp_metrics_reset_tool_metrics_no_project": (tool(_M, "reset_tool_metrics"), False),
    "obs_mcp_metrics_cleanup_old_metrics": (tool(_M, "cleanup_old_metrics"), True),
    "obs_mcp_metrics_cleanup_old_metrics_zero_days": (tool(_M, "cleanup_old_metrics"), False),
    "obs_mcp_metrics_retention_stats_seeded": (tool(_M, "get_retention_stats"), True),
    "obs_mcp_metrics_retention_stats_empty": (tool(_M, "get_retention_stats"), True),
    "obs_mcp_metrics_retention_stats_unknown_argument": (tool(_M, "get_retention_stats"), False),
    "obs_mcp_metrics_usage_report_seeded": (tool(_M, "get_usage_report"), True),
    "obs_mcp_metrics_usage_report_unknown_argument": (tool(_M, "get_usage_report"), False),
    "obs_mcp_metrics_usage_ledger_session": (tool(_M, "get_usage_ledger"), True),
    "obs_mcp_metrics_usage_ledger_no_project": (tool(_M, "get_usage_ledger"), False),
    "obs_mcp_metrics_usage_ledger_both_refs": (tool(_M, "get_usage_ledger"), False),
    "obs_mcp_metrics_usage_ledger_bad_cursor": (tool(_M, "get_usage_ledger"), False),
    "obs_mcp_metrics_usage_ledger_foreign_session": (tool(_M, "get_usage_ledger"), False),
    "obs_mcp_metrics_session_tools_seeded": (tool(_M, "get_session_tools"), True),
    "obs_mcp_metrics_session_tools_missing_session": (tool(_M, "get_session_tools"), False),
    "obs_mcp_metrics_rule_metrics_session": (tool(_M, "get_rule_metrics"), True),
    "obs_mcp_metrics_rule_metrics_unknown_argument": (tool(_M, "get_rule_metrics"), False),
    "obs_mcp_metrics_skill_metrics_session": (tool(_M, "get_skill_metrics"), True),
    "obs_mcp_metrics_skill_metrics_unknown_argument": (tool(_M, "get_skill_metrics"), False),
    "obs_mcp_metrics_timeseries_tool_calls": (tool(_M, "get_metrics_timeseries"), True),
    "obs_mcp_metrics_timeseries_rule_blocks": (tool(_M, "get_metrics_timeseries"), True),
    "obs_mcp_metrics_timeseries_bad_argument": (tool(_M, "get_metrics_timeseries"), False),
    "obs_mcp_metrics_provider_capacity_unknown": (tool(_M, "get_provider_capacity"), True),
    "obs_mcp_metrics_provider_capacity_missing_provider": (
        tool(_M, "get_provider_capacity"),
        False,
    ),
}
# Cases whose answer reads or writes rows of every project run on a daemon of their own.
OWN_DAEMON = (
    "obs_mcp_feedback_review_run_in_progress",
    "obs_mcp_feedback_review_prompt_missing",
    "obs_mcp_feedback_review_dry_run_prompt_missing",
    "obs_mcp_feedback_review_reviewer_unset",
    "obs_mcp_feedback_review_dry_run_reviewer_unset",
    "obs_mcp_metrics_cleanup_old_metrics",
    "obs_mcp_metrics_retention_stats_seeded",
    "obs_mcp_metrics_retention_stats_empty",
    "obs_mcp_metrics_usage_report_seeded",
)
FEEDBACK_GROUP = "feedback"
GROUPED = dict.fromkeys(
    (
        "obs_mcp_feedback_entries_seeded",
        "obs_mcp_feedback_entries_filtered",
        "obs_mcp_feedback_runs_seeded",
        "obs_mcp_feedback_status_seeded",
        "obs_mcp_feedback_latest_seeded",
        "obs_mcp_feedback_run_by_id",
        "obs_mcp_feedback_observations_first_page",
        "obs_mcp_feedback_observations_last_page",
        "obs_mcp_feedback_results_completed",
        "obs_mcp_feedback_results_partial",
        "obs_mcp_feedback_tool_observations_seeded",
        "obs_mcp_feedback_tool_results_completed",
        "obs_mcp_feedback_tool_results_partial",
    ),
    FEEDBACK_GROUP,
)
GROUP_CONFIG: dict[str, dict[str, Any]] = {FEEDBACK_GROUP: {}}
# The project-scoped tools take their project from a seeded caller session, whose synthetic
# definition the family's startup declares.
CALLER_AGENT = "synthetic-metrics-caller"
# The feedback group's shared seed: three runs, newest first, and four rows, three unreviewed.
SEEDED_RUNS = (
    "0b5f0000-0000-4000-8000-000000000fc1",
    "0b5f0000-0000-4000-8000-000000000fb1",
    "0b5f0000-0000-4000-8000-000000000fa1",
)
SEEDED_ROWS = 4
SEEDED_BACKLOG = 3
# The recording daemon syncs no bundled prompt, so the default prompt path does not load.
PROMPT_MISSING = f"Prompt template not found: {feedback_inprocess.prompt_path()}"
# With a prompt seeded, the batch reaches the reviewer launch, which no configured agent serves.
LAUNCH_FAILED = "feedback reviewer launch failed: "
ACTIVATION_ROUTES = ("/api/admin/restart", "/api/admin/shutdown")
# The product's own route, prompt and config words, which name no bundled definition.
PRODUCT_WORDS = feedback_inprocess.product_words()


def _cases() -> list[dict[str, Any]]:
    cases = pilot_family.family_cases(*FAMILIES)
    assert cases, "the obs_mcp corpus has no recorded case"
    return cases


def _by_name() -> dict[str, dict[str, Any]]:
    return {str(case["name"]): case for case in _cases()}


def _pointer(document: Any, pointer: str) -> Any:
    node = document
    for part in pointer.strip("/").split("/"):
        if isinstance(node, Mapping) and part in node:
            node = node[part]
        elif isinstance(node, list) and part.isdigit() and int(part) < len(node):
            node = node[int(part)]
        else:
            return None
    return node


def _succeeded(case: Mapping[str, Any]) -> bool:
    """A tool case declaring a refused REST status is a refusal, whatever its body says."""
    invocation = case.get("invocation")
    if isinstance(invocation, Mapping) and invocation.get("expected_status", 200) != 200:
        return False
    return pilot_family.succeeded(case)


def _delta_rows(case: Mapping[str, Any] | None, table: str, part: str) -> list[Mapping[str, Any]]:
    return [row for found, row in pilot_family.recorded_rows(case or {}, part) if found == table]


def test_obs_mcp_family_in_manifest() -> None:
    cases = _cases()
    manifest = pilot_family.manifest()
    declared = manifest.get("families", {}).get(FAMILY)
    assert declared == {"parity": "proxy", "origin": "python"}, (
        f"the manifest declares the obs_mcp family as {declared}, not a python proxy family"
    )
    assert FAMILY in manifest.get("shared_families", []), "obs_mcp is not a shared family"
    wrong = [case["name"] for case in cases if not str(case["name"]).startswith(PREFIX)]
    assert not wrong, f"obs_mcp cases outside the family prefix: {wrong}"
    agents = pilot_family.definition_names(pilot_family.startup(FAMILY), "agents")
    assert agents == {CALLER_AGENT}, f"obs_mcp startup declares the agents {sorted(agents)}"


def test_every_named_obs_mcp_case_is_recorded() -> None:
    recorded = set(_by_name())
    named = set(CASES) | set(MCP_CASES)
    missing = sorted(named - recorded)
    extra = sorted(recorded - named)
    assert not missing, f"named obs_mcp cases with no recording: {missing}"
    assert not extra, f"recorded obs_mcp cases these tables do not name: {extra}"


def test_obs_mcp_http_cases_carry_their_row_and_status() -> None:
    by_name = _by_name()
    wrong = [
        f"{name}: {case.get('ledger_key')} {pilot_family.http_status(case)}"
        for name, case in by_name.items()
        if name in CASES and (case.get("ledger_key"), pilot_family.http_status(case)) != CASES[name]
    ]
    assert not wrong, f"obs_mcp http cases off their ledger row or expected status: {wrong}"


def test_obs_mcp_tool_cases_carry_their_row_and_outcome() -> None:
    by_name = _by_name()
    wrong = [
        f"{name}: {case.get('ledger_key')} succeeded={_succeeded(case)}"
        for name, case in by_name.items()
        if name in MCP_CASES and (case.get("ledger_key"), _succeeded(case)) != MCP_CASES[name]
    ]
    assert not wrong, f"obs_mcp tool cases off their ledger row or expected outcome: {wrong}"


def test_every_obs_mcp_ledger_row_has_success_and_refusal() -> None:
    cases = _cases()
    ledger = set(pilot_family.ledger_keys())
    assert set(ROWS) <= ledger, f"obs_mcp rows absent from the ledger: {sorted(set(ROWS) - ledger)}"
    assert len(set(FEEDBACK_ROUTES)) == len(FEEDBACK_ROUTES) == 8, (
        f"the feedback router declares {sorted(set(FEEDBACK_ROUTES))}, not eight distinct routes"
    )
    inprocess = feedback_inprocess.recorded_cases()
    unrecordable = [str(row["item"]) for row in pilot_policy.cannot_record_index()]
    missing: list[str] = []
    for row in ROWS:
        matching = [case for case in cases if case.get("ledger_key") == row]
        if row in INPROCESS_SUCCESS:
            if INPROCESS_SUCCESS[row] not in inprocess:
                missing.append(f"{row}: no in-process success")
            if not any(row.removeprefix("MCP ") in item for item in unrecordable):
                missing.append(f"{row}: no cannot-record row for its daemon success")
        elif not any(_succeeded(case) for case in matching):
            missing.append(f"{row}: no success")
        if not any(not _succeeded(case) for case in matching):
            missing.append(f"{row}: no refusal")
    assert not missing, f"obs_mcp ledger rows short of their cases: {missing}"


def test_obs_mcp_cases_pinned() -> None:
    files = pilot_family.case_file_names(_cases())
    pinned = pilot_family.pin(*PIN)
    assert pinned is not None, "the obs_mcp pin module is absent"
    assert sorted(pinned) == sorted(files), "the obs_mcp pin differs from its case files"
    every = pilot_family.pin(None, "ALL")
    assert every is not None and set(files) <= set(every), "obs_mcp is not in the full pin"


def test_global_reads_and_writes_run_on_their_own_daemon() -> None:
    by_name = _by_name()
    wrong = [name for name in OWN_DAEMON if by_name.get(name, {}).get("daemon") != "own"]
    assert not wrong, f"obs_mcp cases reading every project outside a daemon of their own: {wrong}"


def test_grouped_cases_run_on_their_declared_group() -> None:
    by_name = _by_name()
    wrong = [
        f"{name}: {by_name.get(name, {}).get('group')}"
        for name, group in GROUPED.items()
        if by_name.get(name, {}).get("group") != group
    ]
    assert not wrong, f"obs_mcp cases off their named group: {wrong}"
    stray = sorted(
        name
        for name, case in by_name.items()
        if case.get("group") is not None and name not in GROUPED
    )
    assert not stray, f"obs_mcp cases on a group these tables do not name: {stray}"
    declared = pilot_family.groups(FAMILY)
    configs = {group: dict(declared.get(group, {}).get("config", {})) for group in declared}
    assert configs == GROUP_CONFIG, f"obs_mcp groups apply the startup config {configs}"


def test_feedback_reads_list_the_seeded_runs_and_rows() -> None:
    by_name = _by_name()
    runs = _pointer(by_name.get("obs_mcp_feedback_runs_seeded"), "/response/body/runs") or []
    entries = (
        _pointer(by_name.get("obs_mcp_feedback_entries_seeded"), "/response/body/entries") or []
    )
    first = _pointer(by_name.get("obs_mcp_feedback_observations_first_page"), "/response/body")
    last = _pointer(by_name.get("obs_mcp_feedback_observations_last_page"), "/response/body")
    found = {
        "runs": tuple(run.get("id") for run in runs),
        "summaries_carry_observations": any("observations" in run for run in runs),
        "entries": len(entries),
        "backlog": _pointer(
            by_name.get("obs_mcp_feedback_status_seeded"), "/response/body/backlog"
        ),
        "latest": _pointer(by_name.get("obs_mcp_feedback_latest_seeded"), "/response/body/run/id"),
        "pages": (
            _pointer(first, "/next_offset"),
            _pointer(last, "/next_offset"),
            _pointer(first, "/total"),
        ),
    }
    expected = {
        "runs": SEEDED_RUNS,
        "summaries_carry_observations": False,
        "entries": SEEDED_ROWS,
        "backlog": SEEDED_BACKLOG,
        "latest": SEEDED_RUNS[0],
        "pages": (1, None, 2),
    }
    assert found == expected, f"the feedback group reads answer {found}"


def test_partial_results_answer_flat_failure_over_rest_and_200_over_http() -> None:
    by_name = _by_name()
    rest = _pointer(by_name.get("obs_mcp_feedback_tool_results_partial"), "/response") or {}
    http = by_name.get("obs_mcp_feedback_results_partial") or {}
    found = (
        "result" in rest,
        rest.get("status"),
        bool(rest.get("error")),
        pilot_family.http_status(http),
        bool(_pointer(http, "/response/body/error")),
    )
    assert found == (False, "partial", True, 200, True), (
        f"the partial run's results answer (wrapped, status, error, http, error) = {found}"
    )


def test_failed_review_records_a_failed_run_and_keeps_rows_unreviewed() -> None:
    by_name = _by_name()
    wrong: list[str] = []
    for name, prompt_seeded in (
        ("obs_mcp_feedback_review_prompt_missing", False),
        ("obs_mcp_feedback_review_dry_run_prompt_missing", False),
        ("obs_mcp_feedback_review_reviewer_unset", True),
        ("obs_mcp_feedback_review_dry_run_reviewer_unset", True),
    ):
        case = by_name.get(name)
        added = _delta_rows(case, "feedback_review_runs", "added")
        changed = _delta_rows(case, "session_feedback", "changed")
        detail = _pointer(case, "/response/body/detail")
        if prompt_seeded:
            if not (isinstance(detail, str) and detail.startswith(LAUNCH_FAILED)):
                wrong.append(f"{name}: detail {detail!r}")
        elif detail != PROMPT_MISSING:
            wrong.append(f"{name}: detail {detail!r}")
        if [(row.get("status"), row.get("error")) for row in added] != [("failed", detail)]:
            wrong.append(f"{name}: added runs {added}")
        if changed:
            wrong.append(f"{name}: changed feedback rows {changed}")
    in_progress = by_name.get("obs_mcp_feedback_review_run_in_progress")
    if _delta_rows(in_progress, "feedback_review_runs", "added"):
        wrong.append("a running run still admitted a batch")
    assert not wrong, f"the failed and refused reviews record {wrong}"


def test_reset_tool_metrics_without_filter_deletes_every_project_row() -> None:
    case = _by_name().get("obs_mcp_metrics_reset_tool_metrics_project_wide")
    removed = _delta_rows(case, "tool_metrics", "removed")
    found = (_pointer(case, "/response/result/deleted_count"), len(removed))
    assert found == (3, 3), f"the unfiltered reset deletes (count, rows) = {found}"


def test_project_scoped_tools_refuse_a_body_project() -> None:
    case = _by_name().get("obs_mcp_metrics_reset_metrics_project_argument")
    found = (
        _pointer(case, "/invocation/expected_status"),
        _pointer(case, "/response/detail/error_code"),
    )
    assert found == (400, "project_scope_unresolved"), f"a body project answers {found}"


def test_empty_retention_stats_answer_a_null_call_sum() -> None:
    stats = _pointer(
        _by_name().get("obs_mcp_metrics_retention_stats_empty"), "/response/result/stats"
    )
    assert stats == {
        "total_metrics": 0,
        "oldest_metric": None,
        "newest_metric": None,
        "total_calls_recorded": None,
    }, f"empty retention stats answer {stats}"


def test_obs_mcp_cases_pass_pilot_lint() -> None:
    policy = pilot_policy.load_policy()
    problems = {
        str(case["name"]): found
        for case in _cases()
        if (found := pilot_scan.lint_pilot_case(case, policy=policy))
    }
    assert not problems, f"obs_mcp cases break the pilot lint: {problems}"


def test_obs_mcp_cases_pass_send_policy() -> None:
    cases = _cases()
    policy = pilot_policy.load_policy()
    families = pilot_policy.load_family_policies(policy=policy)
    assert FAMILY in families, "the obs_mcp family policy file is absent"
    named = str(families[FAMILY])
    assert not any(route in named for route in ACTIVATION_ROUTES), (
        "the obs_mcp family policy names an activation route"
    )
    effective = pilot_policy.effective_policy(policy, families)
    routes = [pair for pairs in effective.get("routes", {}).values() for pair in pairs]
    tools = [entry for entries in effective.get("tools", {}).values() for entry in entries]
    refused: list[str] = []
    for case in cases:
        invocation = case.get("invocation")
        if isinstance(invocation, Mapping):
            pair = {"server": invocation.get("server"), "tool": invocation.get("tool")}
            if not any(
                entry.get("server") == pair["server"] and entry.get("tool") == pair["tool"]
                for entry in tools
            ):
                refused.append(f"{case['name']}: {pair['server']}:{pair['tool']}")
            continue
        request = case.get("request") or {}
        method, path = str(request.get("method")), str(request.get("path"))
        if not any(
            pair.get("method") == method and pilot_policy.route_matches(pair["route"], path)
            for pair in routes
        ):
            refused.append(f"{case['name']}: {method} {path}")
    assert not refused, f"obs_mcp requests the send policy refuses: {refused}"


def test_obs_mcp_bundled_name_scan() -> None:
    cases = _cases()
    names = sorted(pilot_family.bundled_definition_names())
    assert names, "no bundled definition name was found"
    by_file = {f"{case['name']}.json": case for case in cases}
    texts = [
        (
            path.name,
            PRODUCT_WORDS.sub(
                " ",
                pilot_family.name_scan_text(by_file[path.name])
                if path.parent == pilot_family.V3_DIR and path.name in by_file
                else path.read_text(),
            ),
        )
        for path in pilot_family.family_files(cases, FAMILIES)
    ]
    findings = rules_corpus.find_bundled_name_mentions_in_texts(texts, names)
    assert not findings, f"obs_mcp files name bundled definitions: {findings}"


def test_sentinel_obs_mcp_family_holds_no_server_minted_value() -> None:
    cases = _cases()
    hits = pilot_scan.scan_dirs(pilot_family.family_files(cases, FAMILIES))
    assert not hits, f"obs_mcp files hold refused shapes: {hits}"
