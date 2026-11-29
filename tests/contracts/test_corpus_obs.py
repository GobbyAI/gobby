"""The observability HTTP and status corpus: its cases, rows, pins, daemons, shapes and lint.

Every test reads the committed corpus and first requires the family's cases to exist, so none
passes on an absent corpus. ``CASES`` names every http case with its ledger key and the status
the read of the Python routes expects, and ``MCP_CASES`` names every tool case with whether it
succeeds; a recording that answers otherwise is recorded as Python answers, and these tables
change with it.
"""

from __future__ import annotations

import json
from collections.abc import Mapping
from pathlib import Path
from typing import Any

from tests.contracts import pilot_family, pilot_policy, pilot_scan

FAMILY = "obs"
FAMILIES = (FAMILY,)
PREFIX = "obs_"
PIN = ("obs", "OBS")
HEALTH = "HTTP GET /api/health"
CONFIG = "HTTP GET /api/admin/config"
METRICS = "HTTP GET /api/admin/metrics"
STATS = "HTTP GET /api/admin/stats"
STATUS = "HTTP GET /api/admin/status"
TIMESERIES = "HTTP GET /api/admin/tokens/timeseries"
USAGE = "HTTP GET /api/admin/usage"
LEDGER = "HTTP GET /api/admin/usage/ledger"
CURRENT = "HTTP GET /api/metrics/current"
SNAPSHOTS = "HTTP GET /api/metrics/snapshots"
TRACES = "HTTP GET /api/traces"
TRACE = "HTTP GET /api/traces/{trace_id}"
OBSERVATIONS = "HTTP GET /api/observations/unmodeled"
MCP_STATUS = "MCP HTTP gobby:status"
HUB_STATS = "MCP gobby-hub:hub_stats"
ROWS = (
    HEALTH,
    CONFIG,
    METRICS,
    STATS,
    STATUS,
    TIMESERIES,
    USAGE,
    LEDGER,
    CURRENT,
    SNAPSHOTS,
    TRACES,
    TRACE,
    OBSERVATIONS,
    MCP_STATUS,
    HUB_STATS,
)
# The health row keeps its two frozen schema 2 goldens, replayed unchanged: file to status.
HEALTH_GOLDENS = {"health_ok.json": 200, "health_backend_down.json": 503}
HTTP_GOLDENS = Path(__file__).parent / "http"
# Rows whose refusal no case can send; the family policy names each one as cannot-record.
UNREFUSABLE = {MCP_STATUS: "MCP HTTP gobby:status"}
CASES: dict[str, tuple[str, int]] = {
    "obs_admin_config_operator": (CONFIG, 200),
    "obs_admin_config_none": (CONFIG, 401),
    "obs_admin_status_operator": (STATUS, 200),
    "obs_admin_status_none": (STATUS, 401),
    "obs_admin_status_invalid_bearer_garbage": (STATUS, 401),
    "obs_admin_metrics_operator": (METRICS, 200),
    "obs_admin_metrics_metrics_off": (METRICS, 200),
    "obs_admin_metrics_prometheus_off": (METRICS, 200),
    "obs_admin_metrics_none": (METRICS, 401),
    "obs_admin_stats_project": (STATS, 200),
    "obs_admin_stats_days_out_of_range": (STATS, 422),
    "obs_admin_stats_none": (STATS, 401),
    "obs_tokens_timeseries_hourly": (TIMESERIES, 200),
    "obs_tokens_timeseries_half_hour": (TIMESERIES, 200),
    "obs_tokens_timeseries_bad_granularity": (TIMESERIES, 422),
    "obs_tokens_timeseries_none": (TIMESERIES, 401),
    "obs_usage_project": (USAGE, 200),
    "obs_usage_fallback_malformed_project": (USAGE, 200),
    "obs_usage_hours_out_of_range": (USAGE, 422),
    "obs_usage_none": (USAGE, 401),
    "obs_usage_ledger_session": (LEDGER, 200),
    "obs_usage_ledger_session_paged": (LEDGER, 200),
    "obs_usage_ledger_task": (LEDGER, 200),
    "obs_usage_ledger_no_scope": (LEDGER, 400),
    "obs_usage_ledger_both_scopes": (LEDGER, 400),
    "obs_usage_ledger_session_not_uuid": (LEDGER, 400),
    "obs_usage_ledger_malformed_cursor": (LEDGER, 400),
    "obs_usage_ledger_session_ref_operator": (LEDGER, 400),
    "obs_usage_ledger_scoped_foreign_session": (LEDGER, 403),
    "obs_usage_ledger_scoped_own_session": (LEDGER, 200),
    "obs_usage_ledger_browser_foreign_session": (LEDGER, 403),
    "obs_usage_ledger_browser_foreign_task": (LEDGER, 403),
    "obs_usage_ledger_browser_own_session": (LEDGER, 200),
    "obs_usage_ledger_none": (LEDGER, 401),
    "obs_metrics_current_operator": (CURRENT, 200),
    "obs_metrics_current_none": (CURRENT, 401),
    "obs_metrics_snapshots_oldest": (SNAPSHOTS, 200),
    "obs_metrics_snapshots_hours_zero": (SNAPSHOTS, 422),
    "obs_metrics_snapshots_limit_over": (SNAPSHOTS, 422),
    "obs_metrics_snapshots_none": (SNAPSHOTS, 401),
    "obs_traces_list": (TRACES, 200),
    "obs_traces_list_project": (TRACES, 200),
    "obs_traces_list_error_status": (TRACES, 200),
    "obs_traces_by_session": (TRACES, 200),
    "obs_traces_empty": (TRACES, 200),
    "obs_traces_limit_zero": (TRACES, 422),
    "obs_traces_none": (TRACES, 401),
    "obs_trace_detail": (TRACE, 200),
    "obs_trace_missing": (TRACE, 404),
    "obs_trace_none": (TRACE, 401),
    "obs_observations_source": (OBSERVATIONS, 200),
    "obs_observations_source_kind": (OBSERVATIONS, 200),
    "obs_observations_limit_zero": (OBSERVATIONS, 422),
    "obs_observations_none": (OBSERVATIONS, 401),
}
MCP_CASES: dict[str, tuple[str, bool]] = {
    "obs_mcp_status_operator": (MCP_STATUS, True),
    "obs_hub_stats_operator": (HUB_STATS, True),
    "obs_hub_stats_unknown_argument": (HUB_STATS, False),
}
# Cases whose answer counts every project's rows run on a daemon of their own.
OWN_DAEMON = ("obs_admin_stats_project", "obs_hub_stats_operator")
# Cases that share a named group's daemon, and the startup config each group applies.
GROUPED = {
    "obs_admin_metrics_metrics_off": "metrics_off",
    "obs_admin_metrics_prometheus_off": "prometheus_off",
    "obs_traces_list": "traces",
    "obs_traces_list_project": "traces",
    "obs_traces_list_error_status": "traces",
    "obs_traces_by_session": "traces",
    "obs_trace_detail": "traces",
}
GROUP_CONFIG: dict[str, dict[str, Any]] = {
    "metrics_off": {"telemetry.metrics_enabled": False},
    "prometheus_off": {"telemetry.exporter.prometheus_enabled": False},
    "traces": {},
}
# The Prometheus text answers: the only obs cases that need the platform body form.
METRICS_TEXT = (
    "obs_admin_metrics_operator",
    "obs_admin_metrics_metrics_off",
    "obs_admin_metrics_prometheus_off",
)
PROMETHEUS_CONTENT_TYPE = "text/plain; version=1.0.0; charset=utf-8"
# The traces group's shared seed holds three traces of five spans; two traces carry the session.
SEEDED_SPANS = 5
SEEDED_TRACES = 3
SESSION_TRACES = 2
SCOPE_REFUSALS = (
    "obs_usage_ledger_scoped_foreign_session",
    "obs_usage_ledger_browser_foreign_session",
    "obs_usage_ledger_browser_foreign_task",
)
ZERO_TOTALS = {
    "input_tokens": 0,
    "output_tokens": 0,
    "cache_read_tokens": 0,
    "cache_creation_tokens": 0,
    "session_count": 0,
}
ACTIVATION_ROUTES = ("/api/admin/restart", "/api/admin/shutdown")


def _cases() -> list[dict[str, Any]]:
    cases = pilot_family.family_cases(*FAMILIES)
    assert cases, "the obs corpus has no recorded case"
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


def _body(case: Mapping[str, Any] | None) -> Any:
    return _pointer(case, "/response/body") if case is not None else None


def _headers(case: Mapping[str, Any] | None) -> dict[str, Any]:
    headers = _pointer(case, "/response/headers") if case is not None else None
    return {str(key).lower(): value for key, value in (headers or {}).items()}


def test_obs_family_in_manifest() -> None:
    cases = _cases()
    manifest = pilot_family.manifest()
    declared = manifest.get("families", {}).get(FAMILY)
    assert declared == {"parity": "proxy", "origin": "python"}, (
        f"the manifest declares the obs family as {declared}, not a python proxy family"
    )
    assert FAMILY in manifest.get("shared_families", []), "obs is not a shared family"
    wrong = [case["name"] for case in cases if not str(case["name"]).startswith(PREFIX)]
    assert not wrong, f"obs cases outside the family prefix: {wrong}"


def test_every_named_obs_case_is_recorded() -> None:
    recorded = set(_by_name())
    named = set(CASES) | set(MCP_CASES)
    missing = sorted(named - recorded)
    extra = sorted(recorded - named)
    assert not missing, f"named obs cases with no recording: {missing}"
    assert not extra, f"recorded obs cases these tables do not name: {extra}"


def test_obs_http_cases_carry_their_row_and_status() -> None:
    by_name = _by_name()
    wrong = [
        f"{name}: {case.get('ledger_key')} {pilot_family.http_status(case)}"
        for name, case in by_name.items()
        if name in CASES and (case.get("ledger_key"), pilot_family.http_status(case)) != CASES[name]
    ]
    assert not wrong, f"obs http cases off their ledger row or expected status: {wrong}"


def test_obs_tool_cases_carry_their_row_and_outcome() -> None:
    by_name = _by_name()
    wrong = [
        f"{name}: {case.get('ledger_key')} succeeded={pilot_family.succeeded(case)}"
        for name, case in by_name.items()
        if name in MCP_CASES
        and (case.get("ledger_key"), pilot_family.succeeded(case)) != MCP_CASES[name]
    ]
    assert not wrong, f"obs tool cases off their ledger row or expected outcome: {wrong}"


def test_every_obs_ledger_row_has_success_and_refusal() -> None:
    cases = _cases()
    ledger = set(pilot_family.ledger_keys())
    assert set(ROWS) <= ledger, f"obs rows absent from the ledger: {sorted(set(ROWS) - ledger)}"
    unrefusable = [str(row["item"]) for row in pilot_policy.cannot_record_index()]
    missing: list[str] = []
    for row in ROWS:
        if row == HEALTH:
            continue
        matching = [case for case in cases if case.get("ledger_key") == row]
        if not any(pilot_family.succeeded(case) for case in matching):
            missing.append(f"{row}: no success")
        if row in UNREFUSABLE:
            if not any(item.startswith(UNREFUSABLE[row]) for item in unrefusable):
                missing.append(f"{row}: no refusal and no cannot-record row")
        elif not any(not pilot_family.succeeded(case) for case in matching):
            missing.append(f"{row}: no refusal")
    assert not missing, f"obs ledger rows short of their cases: {missing}"


def test_health_row_replays_its_frozen_goldens() -> None:
    cases = _cases()
    stray = [case["name"] for case in cases if case.get("ledger_key") == HEALTH]
    assert not stray, f"obs records health cases beside the frozen goldens: {stray}"
    wrong: list[str] = []
    for file_name, status in HEALTH_GOLDENS.items():
        golden = json.loads((HTTP_GOLDENS / file_name).read_text())
        request = golden.get("request", {})
        if (request.get("method"), request.get("path")) != ("GET", "/api/health"):
            wrong.append(f"{file_name}: {request.get('method')} {request.get('path')}")
        if pilot_family.http_status(golden) != status:
            wrong.append(f"{file_name}: {pilot_family.http_status(golden)}")
    assert not wrong, f"the frozen health goldens changed: {wrong}"


def test_obs_cases_pinned() -> None:
    files = pilot_family.case_file_names(_cases())
    pinned = pilot_family.pin(*PIN)
    assert pinned is not None, "the obs pin module is absent"
    assert sorted(pinned) == sorted(files), "the obs pin differs from its case files"
    every = pilot_family.pin(None, "ALL")
    assert every is not None and set(files) <= set(every), "obs is not in the full pin"


def test_cross_project_counts_run_on_their_own_daemon() -> None:
    by_name = _by_name()
    wrong = [name for name in OWN_DAEMON if by_name.get(name, {}).get("daemon") != "own"]
    assert not wrong, f"obs cases counting every project outside a daemon of their own: {wrong}"


def test_grouped_cases_run_on_their_declared_group() -> None:
    by_name = _by_name()
    wrong = [
        f"{name}: {by_name.get(name, {}).get('group')}"
        for name, group in GROUPED.items()
        if by_name.get(name, {}).get("group") != group
    ]
    assert not wrong, f"obs cases off their named group: {wrong}"
    declared = pilot_family.groups(FAMILY)
    configs = {group: dict(declared.get(group, {}).get("config", {})) for group in GROUP_CONFIG}
    assert set(declared) == set(GROUP_CONFIG), f"obs declares the groups {sorted(declared)}"
    assert configs == GROUP_CONFIG, f"obs groups apply the startup config {configs}"


def test_prometheus_text_records_the_platform_form() -> None:
    by_name = _by_name()
    wrong = [
        f"{name}: platform_http={by_name.get(name, {}).get('platform_http')} "
        f"content-type={_headers(by_name.get(name)).get('content-type')}"
        for name in METRICS_TEXT
        if by_name.get(name, {}).get("platform_http") is not True
        or _headers(by_name.get(name)).get("content-type") != PROMETHEUS_CONTENT_TYPE
    ]
    assert not wrong, f"Prometheus answers outside the platform text form: {wrong}"
    plain = [
        name
        for name, case in by_name.items()
        if name not in METRICS_TEXT and case.get("platform_http") is not None
    ]
    assert not plain, f"obs JSON answers that take the platform form: {plain}"


def test_traces_total_counts_spans_or_session_traces() -> None:
    by_name = _by_name()
    listed = _body(by_name.get("obs_traces_list")) or {}
    by_session = _body(by_name.get("obs_traces_by_session")) or {}
    empty = _body(by_name.get("obs_traces_empty")) or {}
    found = {
        "list": (listed.get("total"), len(listed.get("traces") or [])),
        "by_session": (by_session.get("total"), len(by_session.get("traces") or [])),
        "empty": (empty.get("total"), len(empty.get("traces") or [])),
    }
    expected = {
        "list": (SEEDED_SPANS, SEEDED_TRACES),
        "by_session": (SESSION_TRACES, SESSION_TRACES),
        "empty": (0, 0),
    }
    assert found == expected, f"traces (total, listed) by branch: {found}"


def test_usage_answers_zero_totals_when_its_read_fails() -> None:
    body = _body(_by_name().get("obs_usage_fallback_malformed_project")) or {}
    found = (body.get("totals"), body.get("by_source"), body.get("by_model"))
    assert found == (ZERO_TOTALS, {}, {}), f"the usage fallback answers {found}"


def test_ledger_scope_refusals_name_the_reference() -> None:
    by_name = _by_name()
    wrong = [
        f"{name}: {_pointer(by_name.get(name), '/response/body/detail')}"
        for name in SCOPE_REFUSALS
        if not str(_pointer(by_name.get(name), "/response/body/detail") or "").endswith(
            " is not in the calling project"
        )
    ]
    assert not wrong, f"ledger scope refusals without the project refusal detail: {wrong}"


def test_status_payload_records_the_service_blocks() -> None:
    body = _body(_by_name().get("obs_admin_status_operator")) or {}
    loop = _pointer(body, "/system_services/automation_loop")
    servers = body.get("mcp_servers")
    problems = [
        label
        for label, ok in (
            (
                "generation_endpoints is not a list",
                isinstance(body.get("generation_endpoints"), list),
            ),
            ("automation_loop is not an object", isinstance(loop, Mapping)),
            ("mcp_servers is empty", isinstance(servers, Mapping) and bool(servers)),
        )
        if not ok
    ]
    internal = [
        name
        for name, entry in (servers or {}).items()
        if str(name).startswith("gobby-") and _pointer(entry, "/internal") is not True
    ]
    assert not problems, f"the status payload lacks its service blocks: {problems}"
    assert not internal, f"internal registries not marked internal: {internal}"


def test_obs_cases_pass_pilot_lint() -> None:
    policy = pilot_policy.load_policy()
    problems = {
        str(case["name"]): found
        for case in _cases()
        if (found := pilot_scan.lint_pilot_case(case, policy=policy))
    }
    assert not problems, f"obs cases break the pilot lint: {problems}"


def test_obs_cases_pass_send_policy() -> None:
    cases = _cases()
    policy = pilot_policy.load_policy()
    families = pilot_policy.load_family_policies(policy=policy)
    assert FAMILY in families, "the obs family policy file is absent"
    named = str(families[FAMILY])
    assert not any(route in named for route in ACTIVATION_ROUTES), (
        "the obs family policy names an activation route"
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
    assert not refused, f"obs requests the send policy refuses: {refused}"


def test_obs_bundled_name_scan() -> None:
    cases = _cases()
    assert pilot_family.bundled_definition_names(), "no bundled definition name was found"
    findings = pilot_family.bundled_name_findings(cases, FAMILIES)
    assert not findings, f"obs files name bundled definitions: {findings}"


def test_sentinel_obs_family_holds_no_server_minted_value() -> None:
    cases = _cases()
    hits = pilot_scan.scan_dirs(pilot_family.family_files(cases, FAMILIES))
    assert not hits, f"obs files hold refused shapes: {hits}"
