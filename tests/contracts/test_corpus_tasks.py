"""The tasks HTTP, gobby-tasks and task-ops corpus: coverage, definitions, policy and lint.

Every test reads the committed corpus. Each one first requires its families or cases to exist,
so none passes on an absent corpus. Synthetic definitions only: the one bundled name the
startup declares is ``default``.
"""

from __future__ import annotations

import fnmatch
import json
from collections.abc import Iterator, Mapping
from pathlib import Path
from typing import Any
from unittest.mock import MagicMock

from gobby.config.tasks import TaskProtectionPolicyConfig
from gobby.mcp_proxy.tools.tasks._context import RegistryContext
from gobby.mcp_proxy.tools.tasks._expansion_registry import create_expansion_registry
from gobby.servers.routes.tasks import TaskCreateRequest, TaskUpdateRequest
from gobby.workflows.agent_models import AgentDefinitionBody
from gobby.workflows.definitions import RuleDefinitionBody
from tests.contracts import pilot_family, pilot_policy, pilot_scan

FAMILIES = ("tasks_http", "tasks_mcp")
PREFIXES = {"tasks_http": ("tasks_http_",), "tasks_mcp": ("tasks_mcp_", "tasks_ops_")}
PINS = {"tasks_http": ("tasks_http", "TASKS_HTTP"), "tasks_mcp": ("tasks_mcp", "TASKS_MCP")}
LISTED_SERVERS = ("gobby-tasks", "gobby-tasks-ops")
HUB_TOOLS = ("list_cross_project_tasks",)
SESSION_BOUND = ("session", "agent_run", "managed", "tool", "maintenance", "signed")
PROJECT_HEADER = "x-gobby-project-id"
SELECTOR = {"include": ["name:synthetic-close-*", "name:synthetic-fence-*"], "exclude": []}
SHARED: dict[str, Any] = {
    "prompts": {"agent": "Synthetic seat."},
    "workflows": {"rule_selectors": SELECTOR},
}


def _attesting(kind: str) -> dict[str, Any]:
    return {
        "task_attestation_writes": [kind],
        "task_attestation_kinds": {
            kind: {
                "allowed_results": ["approved", "rejected"],
                "guidance": "Record the observed result.",
            }
        },
    }


EXPECTED_AGENTS: dict[str, dict[str, Any]] = {
    "default": {},
    "synthetic-worker": _attesting("synthetic-implementation"),
    "synthetic-reviewer": _attesting("synthetic-review"),
    "synthetic-coordinator": {"capabilities": ["manage_task_claims", "coordinate_tasks"]},
    "synthetic-claimer-in": {
        "capabilities": ["manage_task_claims"],
        "task_claim_scope": {"task_types": ["task"]},
    },
    "synthetic-claimer-out": {
        "capabilities": ["manage_task_claims"],
        "task_claim_scope": {"task_types": ["bug"]},
    },
    "synthetic-releaser": {"capabilities": ["release_own_claim"]},
    "synthetic-team-seat": {"capabilities": ["add_team_task_labels"]},
    "synthetic-lander-in": {
        "capabilities": ["land_tasks"],
        "task_land_scope": {"categories": ["code"]},
    },
    "synthetic-lander-out": {
        "capabilities": ["land_tasks"],
        "task_land_scope": {"categories": ["docs"]},
    },
    "synthetic-closer-own": {"task_close_scope": {"own_claim_only": True}},
    "synthetic-protected": {"respect_task_protections": True},
    "synthetic-label-remover": {"capabilities": ["remove_security_review_label"]},
    "synthetic-plain": {},
}
CLOSE_RULE = {
    "event": "task_close",
    "when": (
        "reason == 'done' and 'synthetic-gated' in (task.get('labels') or []) and "
        "latest_attestation('synthetic-implementation').get('result') != 'approved'"
    ),
    "effects": [{"type": "block", "reason": "synthetic-close-needs-implementation"}],
}
EXPECTED_RULES = {"synthetic-close-needs-implementation", "synthetic-fence-selection"}
EXPECTED_PIPELINES = {"synthetic-claim-flow"}
# One row per caller of the authority table: (caller slug, transition slugs).
AUTHORITY: tuple[tuple[str, tuple[str, ...]], ...] = (
    ("owner", ("release", "close", "update")),
    ("lineage", ("claim", "close")),
    ("coordinator", ("claim_foreign", "release_foreign")),
    ("seat_claims", ("claim_foreign",)),
    ("claim_scope_in", ("claim_foreign",)),
    ("claim_scope_out", ("claim_foreign",)),
    ("releaser", ("release_own", "release_foreign")),
    # A seat labelling a task held by another seat of its team is not ported: Python
    # admits it only through a role variable the port does not carry, so no case is
    # recorded for it.
    ("team_seat", ("label_add_other",)),
    ("land_scope_in", ("land",)),
    ("land_scope_out", ("land",)),
    ("close_scope_in", ("close",)),
    ("close_scope_out", ("close",)),
    ("protected", ("close", "update", "label_remove")),
    ("label_remover", ("label_remove",)),
    ("label_non_holder", ("label_remove",)),
    ("coordinate_holder", ("coordinate",)),
    ("coordinate_non_holder", ("coordinate",)),
    ("operator_session", ("close",)),
    ("foreign_session", ("update", "close")),
    ("no_session_context", ("claim", "close")),
    ("http_operator", ("close", "claim")),
    ("foreign_project", ("get", "update")),
    ("force", ("claim",)),
)


def _cases(*families: str) -> list[dict[str, Any]]:
    cases = pilot_family.family_cases(*families)
    assert cases, f"the {', '.join(families)} corpus has no recorded case"
    return cases


def _ops_expansion_tools() -> set[str]:
    registry = create_expansion_registry(RegistryContext(task_manager=MagicMock()))
    return {str(tool["name"]) for tool in registry.list_tools()}


def _tool_of(case: Mapping[str, Any]) -> tuple[str, str] | None:
    invocation = case.get("invocation")
    if case.get("kind") != "mcp" or not isinstance(invocation, Mapping):
        return None
    return str(invocation.get("server")), str(invocation.get("tool"))


def _exempt(name: str, policy: Mapping[str, Any]) -> bool:
    rows = [row for row in policy.get("global_state", []) if isinstance(row, Mapping)]
    patterns = [
        str(pattern)
        for row in rows
        if row.get("handling") == "case_project_exempt"
        for pattern in row.get("cases", [])
    ]
    return any(fnmatch.fnmatchcase(name, pattern) for pattern in patterns)


def _listed_tools(node: Any) -> Iterator[str]:
    if isinstance(node, str):
        try:
            yield from _listed_tools(json.loads(node))
        except ValueError:
            return
    elif isinstance(node, Mapping):
        tools = node.get("tools")
        if isinstance(tools, list):
            yield from (str(t["name"]) for t in tools if isinstance(t, Mapping) and "name" in t)
        for value in node.values():
            yield from _listed_tools(value)
    elif isinstance(node, list):
        for value in node:
            yield from _listed_tools(value)


def _task_lists(node: Any, pointer: str = "") -> Iterator[tuple[str, list[Mapping[str, Any]]]]:
    if isinstance(node, list):
        if node and all(isinstance(item, Mapping) and "title" in item for item in node):
            yield pointer, node
        for index, item in enumerate(node):
            yield from _task_lists(item, f"{pointer}/{index}")
    elif isinstance(node, Mapping):
        for key, value in node.items():
            yield from _task_lists(value, f"{pointer}/{key}")


def _unordered_pointers(case: Mapping[str, Any]) -> set[str]:
    rules = case.get("normalizers") or {}
    return {
        str(pointer)
        for pointer, spec in rules.items()
        if isinstance(spec, Mapping) and spec.get("name") == "unordered"
    }


def test_tasks_families_in_manifest() -> None:
    manifest = pilot_family.manifest()
    for family in FAMILIES:
        declared = manifest.get("families", {}).get(family)
        assert declared == {"parity": "proxy", "origin": "python"}, (
            f"the manifest does not declare the {family} family as a python proxy family"
        )
        assert family in manifest.get("shared_families", []), f"{family} is not a shared family"
        entry = pilot_family.startup(family)
        assert {"definitions", "git_histories"} <= set(entry), (
            f"the {family} startup declares no definitions or git histories"
        )
        cases = _cases(family)
        wrong = [c["name"] for c in cases if not str(c["name"]).startswith(PREFIXES[family])]
        assert not wrong, f"{family} cases outside the family prefix: {wrong}"


def test_every_tasks_ledger_row_has_success_and_refusal() -> None:
    cases = _cases(*FAMILIES)
    policy = pilot_policy.load_policy()
    stale = {str(item["tool"]) for item in policy["tools"].get("gobby-tasks-unknown", [])}
    expansion = _ops_expansion_tools()
    rows = [
        key
        for key in pilot_family.ledger_keys()
        if key.startswith(("HTTP GET /api/tasks", "HTTP POST /api/tasks"))
        or key.startswith(("HTTP PATCH /api/tasks", "HTTP DELETE /api/tasks"))
        or key.startswith("MCP gobby-tasks:")
        or (key.startswith("MCP gobby-tasks-ops:") and key.split(":", 1)[1] not in expansion)
        or key in {f"MCP gobby-hub:{tool}" for tool in HUB_TOOLS}
    ]
    assert rows, "the ledger holds no tasks row"
    front = [case for case in cases if case.get("target", "front_door") != "backend"]
    missing: list[str] = []
    for key in rows:
        matching = [case for case in front if case.get("ledger_key") == key]
        outcomes = {pilot_family.succeeded(case) for case in matching}
        needed = {False} if key.rsplit(":", 1)[-1] in stale else {True, False}
        if not needed <= outcomes:
            missing.append(key)
    assert not missing, f"ledger rows without a success and a refusal case: {missing}"


def test_live_tool_listing_complete() -> None:
    cases = _cases("tasks_mcp")
    expansion = _ops_expansion_tools()
    missing: list[str] = []
    for server in LISTED_SERVERS:
        listings = [
            case
            for case in cases
            if _tool_of(case) is not None
            and _tool_of(case) == ("gobby", "list_tools")
            and (case["invocation"].get("arguments") or {}).get("server_name") == server
        ]
        assert listings, f"no recorded list_tools case for {server}"
        listed = set(_listed_tools(listings[0].get("response"))) - expansion
        assert listed, f"the recorded listing of {server} names no tool"
        for tool in sorted(listed):
            calls = [case for case in cases if _tool_of(case) == (server, tool)]
            if {pilot_family.succeeded(case) for case in calls} != {True, False}:
                missing.append(f"{server}:{tool} success and refusal")
            schemas = [
                case
                for case in cases
                if _tool_of(case) == ("gobby", "get_tool_schema")
                and (case["invocation"].get("arguments") or {}).get("tool_name") == tool
            ]
            if not schemas:
                missing.append(f"{server}:{tool} schema")
    assert not missing, f"listed tools without their cases: {missing}"


def test_tasks_definitions_declared_and_inventory_holds(tmp_path: Path) -> None:
    for family in FAMILIES:
        entry = pilot_family.startup(family)
        agents = {str(a["name"]): a for a in pilot_family.definitions(entry, "agents")}
        assert set(agents) == set(EXPECTED_AGENTS), (
            f"the {family} startup declares agents {sorted(agents)}"
        )
        for name, extra in EXPECTED_AGENTS.items():
            body = agents[name].get("definition", {})
            assert body == {"name": name, **SHARED, **extra}, f"{family}: {name} differs"
            AgentDefinitionBody.model_validate(body)
        rules = {str(r["name"]): r for r in pilot_family.definitions(entry, "rules")}
        assert set(rules) == EXPECTED_RULES, f"the {family} startup declares rules {sorted(rules)}"
        assert rules["synthetic-close-needs-implementation"]["definition"] == CLOSE_RULE
        fence = RuleDefinitionBody.model_validate(rules["synthetic-fence-selection"]["definition"])
        assert "pending_selection_fence_calls" in str(fence.when), "the fence rule calls no fence"
        assert pilot_family.definition_names(entry, "pipelines") == EXPECTED_PIPELINES
        check = pilot_family.check_inventory(entry, tmp_path / family)
        assert check.undeclared == (), f"{family}: undeclared rows {check.undeclared}"
        assert check.control_flagged, "the inventory check misses an undeclared row"
    policies = [
        step["project"]["policy"]
        for case in _cases(*FAMILIES)
        for step in case.get("seed", []) or []
        if isinstance(step, Mapping)
        and isinstance(step.get("project"), Mapping)
        and step["project"].get("policy")
    ]
    assert policies, "no tasks case seeds a protection policy"
    for policy in policies:
        parsed = TaskProtectionPolicyConfig.model_validate(policy)
        assert parsed.model_dump(mode="json") == policy, "a seeded protection policy changes"


def test_tasks_cases_pinned() -> None:
    every = pilot_family.pin(None, "ALL")
    for family, (module, name) in PINS.items():
        files = pilot_family.case_file_names(_cases(family))
        pinned = pilot_family.pin(module, name)
        assert pinned is not None, f"the {family} pin module is absent"
        assert sorted(pinned) == sorted(files), f"the {family} pin differs from its case files"
        assert every is not None and set(files) <= set(every), f"{family} is not in the full pin"


def test_tasks_cases_pass_pilot_lint() -> None:
    policy = pilot_policy.load_policy()
    problems = {
        str(case["name"]): found
        for case in _cases(*FAMILIES)
        if (found := pilot_scan.lint_pilot_case(case, policy=policy))
    }
    assert not problems, f"tasks cases break the pilot lint: {problems}"


def _route_known(policy: Mapping[str, Any], method: str, path: str) -> bool:
    return any(
        pair.get("method") in (method, "*") and pilot_policy.route_matches(pair["route"], path)
        for pairs in policy.get("routes", {}).values()
        for pair in pairs
    )


def test_tasks_cases_pass_send_policy() -> None:
    policy = pilot_policy.load_policy()
    tools = {
        (str(item["server"]), str(item["tool"]))
        for entries in policy.get("tools", {}).values()
        for item in entries
    }
    path_arguments = {
        (str(item["server"]), str(item["tool"])): str(item["argument"])
        for item in policy.get("path_arguments", [])
    }
    refused: list[str] = []
    for case in _cases(*FAMILIES):
        name = str(case["name"])
        steps = [
            s["http"] for s in case.get("seed", []) or [] if isinstance(s, Mapping) and "http" in s
        ]
        request = case.get("request")
        if isinstance(request, Mapping):
            steps.append(request)
        for step in steps:
            if not _route_known(policy, str(step.get("method")), str(step.get("path"))):
                refused.append(f"{name}: {step.get('method')} {step.get('path')}")
        tool = _tool_of(case)
        if tool is not None:
            if tool not in tools:
                refused.append(f"{name}: {tool[0]}:{tool[1]}")
            argument = path_arguments.get(tool)
            value = (case["invocation"].get("arguments") or {}).get(argument or "")
            if isinstance(value, str) and not value.startswith("@run@/"):
                refused.append(f"{name}: {argument} outside the run root")
    assert not refused, f"tasks cases the send policy refuses: {refused}"


def test_tasks_null_cases_enumerate_request_models() -> None:
    cases = _cases("tasks_http")
    models = (("POST", TaskCreateRequest, False), ("PATCH", TaskUpdateRequest, True))
    missing: list[str] = []
    for method, model, every_field in models:
        bodies = [
            pilot_family.request_body(case)
            for case in cases
            if isinstance(case.get("request"), Mapping) and case["request"].get("method") == method
        ]
        for field_name, info in model.model_fields.items():
            if not every_field and info.is_required():
                continue
            if not any(
                isinstance(b, Mapping) and field_name in b and b[field_name] is None for b in bodies
            ):
                missing.append(f"{method} {field_name}")
    assert not missing, f"request fields without a null case: {missing}"


def test_authority_table_rows_have_cases() -> None:
    names = [str(case["name"]) for case in _cases(*FAMILIES)]
    missing = [
        f"{caller}/{transition}"
        for caller, transitions in AUTHORITY
        for transition in transitions
        if not any(
            name.startswith(
                (
                    f"tasks_mcp_authority_{caller}_{transition}",
                    f"tasks_http_authority_{caller}_{transition}",
                )
            )
            for name in names
        )
    ]
    assert not missing, f"authority rows without a case: {missing}"


def test_ordered_lists_have_distinct_titles() -> None:
    checked = 0
    repeated: list[str] = []
    for case in _cases(*FAMILIES):
        skipped = {pointer.removeprefix("/response") for pointer in _unordered_pointers(case)}
        for pointer, items in _task_lists(case.get("response")):
            if pointer in skipped:
                continue
            checked += 1
            titles = [str(item["title"]) for item in items]
            if len(set(titles)) != len(titles):
                repeated.append(f"{case['name']}{pointer}")
    assert checked, "no tasks case records an ordered task list"
    assert not repeated, f"ordered task lists with repeated titles: {repeated}"


def test_unordered_only_on_dependency_children() -> None:
    found = 0
    wrong: list[str] = []
    for case in _cases(*FAMILIES):
        if not _unordered_pointers(case):
            continue
        found += 1
        request = case.get("request") or {}
        dependency_read = request.get("method") == "GET" and str(request.get("path", "")).endswith(
            "/dependencies"
        )
        tagged = "set_recorded:no-tie-break" in (case.get("tags") or [])
        if not (dependency_read and tagged):
            wrong.append(str(case["name"]))
    assert found, "no tasks case records the dependency children as a set"
    assert not wrong, f"unordered rules outside the tagged dependency reads: {wrong}"


def test_added_rows_carry_case_project() -> None:
    policy = pilot_policy.load_policy()
    checked = 0
    foreign: list[str] = []
    for case in _cases(*FAMILIES):
        name = str(case["name"])
        if _exempt(name, policy):
            continue
        for table, row in pilot_family.recorded_rows(case, "added"):
            if "project_id" not in row:
                continue
            checked += 1
            if row["project_id"] != pilot_family.case_project_id(name):
                foreign.append(f"{name}: {table}")
    assert checked, "no tasks case records an added row with a project"
    assert not foreign, f"added rows outside their case project: {foreign}"


def _names_case_project(case: Mapping[str, Any]) -> bool:
    project = pilot_family.case_project_id(str(case["name"]))
    credential = str(case.get("credential", "none"))
    if credential.split(":", 1)[0] in SESSION_BOUND:
        return True
    request = case.get("request")
    if isinstance(request, Mapping):
        headers = {str(k).lower(): v for k, v in (request.get("headers") or {}).items()}
        values = [
            headers.get(PROJECT_HEADER),
            (request.get("query") or {}).get("project_id"),
            (request.get("body") or {}).get("project_id")
            if isinstance(request.get("body"), Mapping)
            else None,
        ]
        return project in values
    arguments = (case.get("invocation") or {}).get("arguments") or {}
    return arguments.get("project_id") == project


def test_tasks_requests_carry_case_project() -> None:
    policy = pilot_policy.load_policy()
    unscoped = [
        str(case["name"])
        for case in _cases(*FAMILIES)
        if not _exempt(str(case["name"]), policy) and not _names_case_project(case)
    ]
    assert not unscoped, f"tasks requests that name no case project: {unscoped}"


def test_global_state_cases_scoped_or_isolated() -> None:
    for family in FAMILIES:
        cases = _cases(family)
        problems = pilot_scan.check_global_state(family, cases=cases)
        assert not problems, f"{family} cases touching global state: {problems}"


def test_tasks_bundled_name_scan() -> None:
    cases = _cases(*FAMILIES)
    assert pilot_family.bundled_definition_names(), "no bundled definition name was found"
    findings = pilot_family.bundled_name_findings(cases, FAMILIES)
    assert not findings, f"tasks files name bundled definitions: {findings}"


def _token_values(node: Any, key: str = "") -> Iterator[tuple[str, str]]:
    if isinstance(node, Mapping):
        for child, value in node.items():
            yield from _token_values(value, str(child))
    elif isinstance(node, list):
        for value in node:
            yield from _token_values(value, key)
    elif isinstance(node, str) and key.lower().endswith("token"):
        yield key, node


def test_sentinel_tasks_family_holds_no_server_minted_value() -> None:
    cases = _cases(*FAMILIES)
    hits = pilot_scan.scan_dirs(pilot_family.family_files(cases, FAMILIES))
    assert not hits, f"tasks files hold refused shapes: {hits}"
    raw = [
        f"{case['name']}: {key}"
        for case in cases
        for key, value in _token_values(case)
        if not value.startswith("@")
    ]
    assert not raw, f"token fields that are not placeholders: {raw}"
