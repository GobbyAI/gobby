"""Replay target for the cron family's daemon cases: the /api/cron routes, the admin
protected-runs read and the gobby-cron tools, each on its group's daemon.

Each HTTP case is named with its ledger key and recorded status (a credential or CORS case
also with the credential recipe it sends), and each MCP case with its
tool, whether the tool answered with success, and the error code it carries. Route and tool
legs a live daemon cannot reach (no runner, no scheduler, a lease judged at a fixed instant)
are in-process cases of the same family, named in ``test_catalog_inproc_cron_routes.py``.
"""

from __future__ import annotations

import json
from collections.abc import Iterator, Mapping
from typing import Any

import pytest

from tests.contracts import pilot_family, pilot_policy, pilot_replay

FAMILY = "catalog_cron"
FAMILIES = (FAMILY,)
CASES = {str(case["name"]): case for case in pilot_family.family_cases(*FAMILIES)}
POLICY = pilot_policy.load_policy()
# The one parameter while no case is recorded, so the replay test fails rather than skipping.
NO_CASE = "no_recorded_case"
PIN_NAME = "CATALOG_CRON"
SERVER = "gobby-cron"
# The MCP restriction keys on a request principal: a session or agent-run token carries one.
TOKEN_KINDS = ("session", "agent_run")
FORBIDDEN = "forbidden"

JOBS = "/api/cron/jobs"
JOB = "/api/cron/jobs/{job_id}"
LIST = f"HTTP GET {JOBS}"
CREATE = f"HTTP POST {JOBS}"
GET = f"HTTP GET {JOB}"
PATCH = f"HTTP PATCH {JOB}"
DELETE = f"HTTP DELETE {JOB}"
TOGGLE = f"HTTP POST {JOB}/toggle"
RUN = f"HTTP POST {JOB}/run"
RUNS = f"HTTP GET {JOB}/runs"
GET_RUN = "HTTP GET /api/cron/runs/{run_id}"
PROTECTED = "HTTP GET /api/admin/cron/protected-runs"
# No Python route serves this path; the plan names it, so its 404 is recorded.
ACTIVE_RUN_COUNT = "HTTP GET /api/admin/cron/active-run-count"
CRON_ROUTES = (
    ("GET", JOBS),
    ("POST", JOBS),
    ("GET", JOB),
    ("PATCH", JOB),
    ("DELETE", JOB),
    ("POST", f"{JOB}/toggle"),
    ("POST", f"{JOB}/run"),
    ("GET", f"{JOB}/runs"),
    ("GET", "/api/cron/runs/{run_id}"),
)
# The mutation rows, each named by the verb its case names carry.
MUTATIONS = (
    ("create", "POST", JOBS),
    ("update", "PATCH", JOB),
    ("delete", "DELETE", JOB),
    ("toggle", "POST", f"{JOB}/toggle"),
    ("run", "POST", f"{JOB}/run"),
)
PREFLIGHT_ROUTES = tuple(("OPTIONS", route) for _, _, route in MUTATIONS)
# Each credential class sent to every mutation row: (name suffix, credential recipe, status).
# A foreign Origin on a cookie is admitted, because cron has no CSRF rejection.
CREDENTIAL_CLASSES = (
    ("none", "none", 401),
    ("grant", "grant", 200),
    ("cookie", "cookie:holder", 200),
    ("cookie_foreign_origin", "cookie:holder", 200),
    ("cookie_revoked", "cookie_revoked:holder", 401),
    ("browser", "browser:caller", 403),
    ("invalid_bearer_garbage", "invalid:bearer_garbage", 401),
    ("expired_token", "invalid:agent_expired", 401),
)

# Each HTTP case of the family: (case name, ledger key, recorded status).
EXPECTED_HTTP: tuple[tuple[str, str, int], ...] = (
    ("catalog_cron_http_list_all", LIST, 200),
    ("catalog_cron_http_list_project_filter", LIST, 200),
    ("catalog_cron_http_list_enabled_filter", LIST, 200),
    ("catalog_cron_http_list_hides_retired_rows", LIST, 200),
    ("catalog_cron_http_list_generated_display_name", LIST, 200),
    ("catalog_cron_http_list_fifty_five_jobs_unpaged", LIST, 200),
    ("catalog_cron_http_create_cron_shell", CREATE, 200),
    ("catalog_cron_http_create_interval_agent_spawn", CREATE, 200),
    ("catalog_cron_http_create_once_pipeline", CREATE, 200),
    ("catalog_cron_http_create_explicit_project", CREATE, 200),
    ("catalog_cron_http_create_display_name_and_description", CREATE, 200),
    ("catalog_cron_http_create_display_name_whitespace_is_none", CREATE, 200),
    ("catalog_cron_http_create_timezone_invalid_falls_back", CREATE, 200),
    ("catalog_cron_http_create_unknown_project", CREATE, 404),
    ("catalog_cron_http_create_no_project_context", CREATE, 400),
    ("catalog_cron_http_create_invalid_cron_expr", CREATE, 400),
    ("catalog_cron_http_create_missing_cron_expr", CREATE, 422),
    ("catalog_cron_http_create_blank_cron_expr", CREATE, 422),
    ("catalog_cron_http_create_missing_interval_seconds", CREATE, 422),
    ("catalog_cron_http_create_missing_run_at", CREATE, 422),
    ("catalog_cron_http_create_handler_action_refused", CREATE, 422),
    ("catalog_cron_http_create_name_taken_in_other_project", CREATE, 500),
    ("catalog_cron_http_get_existing", GET, 200),
    ("catalog_cron_http_get_missing", GET, 404),
    ("catalog_cron_http_get_malformed_id", GET, 404),
    ("catalog_cron_http_update_name", PATCH, 200),
    ("catalog_cron_http_update_null_field_left_unchanged", PATCH, 200),
    ("catalog_cron_http_update_cron_expr_only", PATCH, 200),
    ("catalog_cron_http_update_display_name_empty_resets", PATCH, 200),
    ("catalog_cron_http_update_no_fields", PATCH, 400),
    ("catalog_cron_http_update_only_null_fields", PATCH, 400),
    ("catalog_cron_http_update_missing", PATCH, 404),
    ("catalog_cron_http_update_schedule_type_without_field", PATCH, 422),
    ("catalog_cron_http_update_invalid_action_type", PATCH, 422),
    ("catalog_cron_http_update_invalid_cron_expr", PATCH, 500),
    ("catalog_cron_http_update_system_row", PATCH, 403),
    ("catalog_cron_http_delete_existing", DELETE, 200),
    ("catalog_cron_http_delete_missing", DELETE, 404),
    ("catalog_cron_http_delete_system_row", DELETE, 403),
    ("catalog_cron_http_toggle_disable", TOGGLE, 200),
    ("catalog_cron_http_toggle_enable_recomputes_next_run", TOGGLE, 200),
    ("catalog_cron_http_toggle_enable_past_one_shot", TOGGLE, 200),
    ("catalog_cron_http_toggle_missing", TOGGLE, 404),
    ("catalog_cron_http_toggle_system_row", TOGGLE, 403),
    ("catalog_cron_http_toggle_retired_disabled_row", TOGGLE, 403),
    ("catalog_cron_http_run_shell", RUN, 200),
    ("catalog_cron_http_run_already_running", RUN, 409),
    ("catalog_cron_http_run_max_concurrent_jobs", RUN, 429),
    ("catalog_cron_http_run_retired_job", RUN, 429),
    ("catalog_cron_http_run_missing", RUN, 404),
    ("catalog_cron_http_runs_list", RUNS, 200),
    ("catalog_cron_http_runs_list_child_hydration", RUNS, 200),
    ("catalog_cron_http_runs_empty", RUNS, 200),
    ("catalog_cron_http_runs_limit_max", RUNS, 200),
    ("catalog_cron_http_runs_limit_zero", RUNS, 422),
    ("catalog_cron_http_runs_limit_over_max", RUNS, 422),
    ("catalog_cron_http_run_get_existing", GET_RUN, 200),
    ("catalog_cron_http_run_get_missing", GET_RUN, 404),
    ("catalog_cron_http_run_get_malformed_id", GET_RUN, 404),
    ("catalog_cron_http_protected_runs_none", PROTECTED, 200),
    ("catalog_cron_http_protected_runs_other_daemon_lease", PROTECTED, 200),
    ("catalog_cron_http_active_run_count_absent", ACTIVE_RUN_COUNT, 404),
)
# Each credential and CORS case: (case name, ledger key, recorded status, credential recipe).
EXPECTED_HTTP_AUTH: tuple[tuple[str, str, int, str], ...] = (
    *(
        (f"catalog_cron_http_{verb}_{suffix}", f"HTTP {method} {route}", status, credential)
        for verb, method, route in MUTATIONS
        for suffix, credential, status in CREDENTIAL_CLASSES
    ),
    *(
        (f"catalog_cron_http_{verb}_preflight", f"HTTP OPTIONS {route}", 200, "none")
        for verb, _, route in MUTATIONS
    ),
    ("catalog_cron_http_create_preflight_disallowed_origin", f"HTTP OPTIONS {JOBS}", 400, "none"),
)
EXPECTED_HTTP_NAMES = tuple(name for name, _, _ in EXPECTED_HTTP) + tuple(
    name for name, _, _, _ in EXPECTED_HTTP_AUTH
)

# Each MCP case of the family: (case name, tool, succeeded, error code or None, token caller).
EXPECTED_MCP: tuple[tuple[str, str, bool, str | None, bool], ...] = (
    ("catalog_cron_mcp_list_jobs", "list_cron_jobs", True, None, False),
    ("catalog_cron_mcp_list_jobs_enabled_filter", "list_cron_jobs", True, None, False),
    ("catalog_cron_mcp_list_jobs_hides_retired_rows", "list_cron_jobs", True, None, False),
    ("catalog_cron_mcp_create_agent_spawn", "create_cron_job", True, None, False),
    ("catalog_cron_mcp_create_shell", "create_cron_job", True, None, False),
    ("catalog_cron_mcp_create_personal_project_default", "create_cron_job", True, None, False),
    ("catalog_cron_mcp_create_pipeline_task_ref_unknown", "create_cron_job", False, None, False),
    ("catalog_cron_mcp_create_invalid_cron_expr", "create_cron_job", False, None, False),
    ("catalog_cron_mcp_create_schedule_type_invalid", "create_cron_job", False, None, False),
    ("catalog_cron_mcp_create_name_taken", "create_cron_job", False, None, False),
    ("catalog_cron_mcp_create_handler_action_refused", "create_cron_job", False, None, False),
    ("catalog_cron_mcp_create_agent_spawn_token_caller", "create_cron_job", True, None, True),
    ("catalog_cron_mcp_create_shell_token_caller", "create_cron_job", False, FORBIDDEN, True),
    ("catalog_cron_mcp_get_job", "get_cron_job", True, None, False),
    ("catalog_cron_mcp_get_job_missing", "get_cron_job", False, None, False),
    ("catalog_cron_mcp_update_name", "update_cron_job", True, None, False),
    ("catalog_cron_mcp_update_no_fields", "update_cron_job", False, None, False),
    ("catalog_cron_mcp_update_missing", "update_cron_job", False, None, False),
    ("catalog_cron_mcp_update_system_row", "update_cron_job", False, None, False),
    ("catalog_cron_mcp_update_non_shell_token_caller", "update_cron_job", True, None, True),
    (
        "catalog_cron_mcp_update_convert_to_shell_token_caller",
        "update_cron_job",
        False,
        FORBIDDEN,
        True,
    ),
    ("catalog_cron_mcp_update_shell_job_token_caller", "update_cron_job", False, FORBIDDEN, True),
    ("catalog_cron_mcp_toggle_job", "toggle_cron_job", True, None, False),
    ("catalog_cron_mcp_toggle_job_missing", "toggle_cron_job", False, None, False),
    ("catalog_cron_mcp_toggle_system_row", "toggle_cron_job", False, None, False),
    ("catalog_cron_mcp_toggle_token_caller", "toggle_cron_job", False, FORBIDDEN, True),
    ("catalog_cron_mcp_delete_job", "delete_cron_job", True, None, False),
    ("catalog_cron_mcp_delete_job_missing", "delete_cron_job", False, None, False),
    ("catalog_cron_mcp_delete_system_row", "delete_cron_job", False, None, False),
    ("catalog_cron_mcp_delete_token_caller", "delete_cron_job", False, FORBIDDEN, True),
    ("catalog_cron_mcp_run_job", "run_cron_job", True, None, False),
    ("catalog_cron_mcp_run_job_missing", "run_cron_job", False, "cron_job_not_found", False),
    (
        "catalog_cron_mcp_run_job_already_running",
        "run_cron_job",
        False,
        "cron_job_already_running",
        False,
    ),
    (
        "catalog_cron_mcp_run_job_max_concurrent_jobs",
        "run_cron_job",
        False,
        "cron_max_concurrent_jobs",
        False,
    ),
    ("catalog_cron_mcp_run_job_retired", "run_cron_job", False, "cron_job_retired", False),
    ("catalog_cron_mcp_run_job_token_caller", "run_cron_job", False, FORBIDDEN, True),
    ("catalog_cron_mcp_list_runs", "list_cron_runs", True, None, False),
    ("catalog_cron_mcp_list_runs_empty", "list_cron_runs", True, None, False),
)
EXPECTED_MCP_NAMES = tuple(name for name, _, _, _, _ in EXPECTED_MCP)
CRON_TOOLS = tuple(sorted({tool for _, tool, _, _, _ in EXPECTED_MCP}))


def _credential_kind(case: Mapping[str, Any]) -> str:
    return str(case.get("credential", "")).split(":", 1)[0]


def _family_policy() -> Mapping[str, Any]:
    families = pilot_policy.load_family_policies()
    assert FAMILY in families, f"family_policy/{FAMILY}.json is absent"
    return families[FAMILY]


@pytest.fixture(scope="module")
def groups(tmp_path_factory: pytest.TempPathFactory) -> Iterator[pilot_replay.ReplayGroups]:
    replay = pilot_replay.ReplayGroups(FAMILIES, scratch=tmp_path_factory.mktemp("replay"))
    try:
        yield replay
    finally:
        replay.close()


def test_replay_has_cases() -> None:
    assert CASES, f"the {FAMILY} family has no recorded case to replay"


def test_family_is_a_python_proxy_family() -> None:
    declared = pilot_family.manifest().get("families", {}).get(FAMILY)
    assert declared == {"parity": "proxy", "origin": "python"}, (
        f"the manifest does not declare the {FAMILY} family as a python proxy family"
    )


@pytest.mark.parametrize(("name", "ledger_key", "status"), EXPECTED_HTTP)
def test_http_case_is_recorded(name: str, ledger_key: str, status: int) -> None:
    assert name in CASES, f"{name} is not a recorded {FAMILY} case"
    case = CASES[name]
    assert case.get("kind") == "http", f"{name} is not an http case"
    assert case.get("ledger_key") == ledger_key, f"{name} records {case.get('ledger_key')!r}"
    assert pilot_family.http_status(case) == status, f"{name} records no {status} response"


@pytest.mark.parametrize(("name", "ledger_key", "status", "credential"), EXPECTED_HTTP_AUTH)
def test_http_credential_case_is_recorded(
    name: str, ledger_key: str, status: int, credential: str
) -> None:
    assert name in CASES, f"{name} is not a recorded {FAMILY} case"
    case = CASES[name]
    assert case.get("kind") == "http", f"{name} is not an http case"
    assert case.get("ledger_key") == ledger_key, f"{name} records {case.get('ledger_key')!r}"
    assert case.get("credential") == credential, (
        f"{name} records credential {case.get('credential')!r}"
    )
    assert pilot_family.http_status(case) == status, f"{name} records no {status} response"
    if ledger_key.startswith("HTTP OPTIONS "):
        assert case.get("cors_headers") is True, f"{name} records no CORS headers"


def test_recorded_http_cases_are_exactly_the_named_cases() -> None:
    recorded = sorted(name for name, case in CASES.items() if case.get("kind") == "http")
    assert recorded == sorted(EXPECTED_HTTP_NAMES), "the recorded HTTP cases differ from the list"


@pytest.mark.parametrize(("name", "tool", "ok", "code", "token"), EXPECTED_MCP)
def test_mcp_case_is_recorded(
    name: str, tool: str, ok: bool, code: str | None, token: bool
) -> None:
    assert name in CASES, f"{name} is not a recorded {FAMILY} case"
    case = CASES[name]
    assert case.get("kind") == "mcp", f"{name} is not an mcp case"
    assert case.get("ledger_key") == f"MCP {SERVER}:{tool}", (
        f"{name} records {case.get('ledger_key')!r}"
    )
    assert pilot_family.succeeded(case) is ok, f"{name} does not record success={ok}"
    if code is not None:
        assert code in json.dumps(case.get("response")), f"{name} records no {code} answer"
    assert (_credential_kind(case) in TOKEN_KINDS) is token, (
        f"{name} records credential {case.get('credential')!r}"
    )


def test_recorded_mcp_cases_are_exactly_the_named_cases() -> None:
    recorded = sorted(name for name, case in CASES.items() if case.get("kind") == "mcp")
    assert recorded == sorted(EXPECTED_MCP_NAMES), "the recorded MCP cases differ from the list"


def test_family_policy_lists_the_cron_routes_and_tools() -> None:
    policy = _family_policy()
    pairs = {
        (str(pair.get("method")), str(pair.get("route")))
        for block in policy.get("routes", {}).values()
        for pair in block
    }
    missing_routes = [pair for pair in CRON_ROUTES + PREFLIGHT_ROUTES if pair not in pairs]
    assert not missing_routes, f"family_policy/{FAMILY}.json omits {missing_routes}"
    tools = {
        str(entry.get("tool"))
        for block in policy.get("tools", {}).values()
        for entry in block
        if entry.get("server") == SERVER
    }
    missing_tools = [tool for tool in CRON_TOOLS if tool not in tools]
    assert not missing_tools, f"family_policy/{FAMILY}.json omits the tools {missing_tools}"


def test_pin_lists_every_case_in_manifest_order() -> None:
    pinned = pilot_family.pin(FAMILY, PIN_NAME)
    assert pinned is not None, f"the {FAMILY} pin module is not written"
    assert list(pinned) == pilot_family.case_file_names(list(CASES.values())), (
        f"the {FAMILY} pin differs from the manifest's case order"
    )
    assert pilot_family.pin(None, PIN_NAME) == pinned, f"the {FAMILY} pin is not exported"


@pytest.mark.parametrize("name", list(CASES) or [NO_CASE])
def test_replay_case(name: str, groups: pilot_replay.ReplayGroups) -> None:
    assert name in CASES, f"the {FAMILY} family has no recorded case to replay"
    case = CASES[name]
    heads = [tag for tag in case.get("tags", []) if str(tag).startswith("head:")]
    assert len(heads) == 1, f"{name} carries no single recording head to replay against"
    pilot_replay.replay_case(
        case,
        daemon=groups.daemon_for(case),
        after_pass_observation=POLICY["after_pass_observation"],
        response_secret_fields=POLICY["RESPONSE_SECRET_FIELDS"],
    )
