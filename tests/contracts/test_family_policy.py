"""Per-family policy files: their cannot-record rows join the index, and their admits entries
admit a success on a restricted route for a case of that family alone.

Every family file here is synthetic and written to a temporary directory; a counting transport
stands in for the socket, so a refused request never reaches it.
"""

from __future__ import annotations

import copy
import json
import re
import secrets
from collections.abc import Callable, Mapping
from pathlib import Path
from typing import Any

import httpx
import pytest

from tests.contracts import pilot_family, pilot_policy, recorder_v3_isolation
from tests.contracts.pilot_policy import FamilyPolicyError, SendRefusedError
from tests.contracts.pilot_send import PolicyTransport
from tests.contracts.recorder_v3_isolation import RoleIssuerError

pytestmark = pytest.mark.unit

ORIGIN = "http://127.0.0.1:47302"
FAMILY = "synthetic_alpha"
OTHER = "synthetic_beta"
REFUSAL_ONLY = ("POST", "/api/code-index/invalidate")
NEVER_SENT = ("POST", "/api/code-index/prune")
GRANT_REFUSAL_ONLY = ("GET", "/api/llm/status")
TOOL_CALL_ROUTE = ("POST", "/api/mcp/tools/call")
FAMILY_ROUTE = {"method": "POST", "route": "/api/synthetic-alpha/echo"}
FAMILY_TOOL = {"server": "corpus-stdio", "tool": "synthetic_alpha_ping"}
ROWS = [
    {"item": "A synthetic unrecordable answer", "reason": "No request reaches it", "owner": "x"},
    {"item": "A second synthetic gap", "reason": "Host state only", "owner": "y"},
]


class _Counting(httpx.BaseTransport):
    """Answers every request it receives and counts it."""

    def __init__(self) -> None:
        self.requests: list[httpx.Request] = []

    def handle_request(self, request: httpx.Request) -> httpx.Response:
        self.requests.append(request)
        return httpx.Response(200, json={})


def _write_family(
    directory: Path,
    family: str,
    *,
    admits: list[Any] | None = None,
    rows: list[dict[str, Any]] | None = None,
    stem: str | None = None,
    **extra: Any,
) -> Path:
    directory.mkdir(parents=True, exist_ok=True)
    document: dict[str, Any] = {
        "family": family,
        "cannot_record": rows if rows is not None else [],
        "admits": admits if admits is not None else [],
        **extra,
    }
    path = directory / f"{stem if stem is not None else family}.json"
    path.write_text(json.dumps(document))
    return path


def _run_root(tmp_path: Path) -> tuple[Path, str]:
    home = tmp_path / "run" / ".gobby-home"
    home.mkdir(parents=True)
    operator = "gobby_" + secrets.token_hex(24)
    (home / "bootstrap.yaml").write_text(f"api_key: {operator}\n")
    return home.parent, operator


def _case(name: str, method: str, path: str, family: str | None) -> dict[str, Any]:
    case: dict[str, Any] = {
        "name": name,
        "kind": "http",
        "credential": "operator",
        "request": {"method": method, "path": path, "query": {}, "headers": {}},
    }
    if family is not None:
        case["family"] = family
    return case


def _send(
    tmp_path: Path,
    case: Mapping[str, Any],
    families: Mapping[str, Mapping[str, Any]] | None,
    *,
    body: Mapping[str, Any] | None = None,
    policy: Mapping[str, Any] | None = None,
) -> tuple[int, str | None]:
    """Send ``case`` with the operator bearer; return what reached the transport and the refusal."""
    run_root, operator = _run_root(tmp_path)
    counting = _Counting()
    transport = PolicyTransport(
        counting, case=case, run_root=run_root, origin=ORIGIN, policy=policy, families=families
    )
    request = case["request"]
    headers = {"Authorization": f"Bearer {operator}"}
    with httpx.Client(transport=transport, trust_env=False) as client:
        try:
            client.request(
                request["method"], f"{ORIGIN}{request['path']}", headers=headers, json=body
            )
        except SendRefusedError as error:
            return len(counting.requests), str(error)
    return len(counting.requests), None


def _families(tmp_path: Path, *routes: tuple[str, str]) -> dict[str, dict[str, Any]]:
    directory = tmp_path / "family_policy"
    _write_family(directory, FAMILY, admits=[f"{method} {route}" for method, route in routes])
    _write_family(directory, OTHER, admits=[f"{GRANT_REFUSAL_ONLY[0]} {GRANT_REFUSAL_ONLY[1]}"])
    return pilot_policy.load_family_policies(directory)


def test_family_rows_join_the_cannot_record_index_tagged_with_their_family(
    tmp_path: Path,
) -> None:
    directory = tmp_path / "family_policy"
    _write_family(directory, FAMILY, rows=ROWS)
    policy = pilot_policy.load_policy()
    families = pilot_policy.load_family_policies(directory, policy=policy)
    index = pilot_policy.cannot_record_index(policy, families)
    pilot_rows = policy["cannot_record"]
    assert index[: len(pilot_rows)] == pilot_rows, "the pilot rows are not the head of the index"
    assert index[len(pilot_rows) :] == [{**row, "family": FAMILY} for row in ROWS], (
        "the family rows are missing from the index or not tagged with their family"
    )
    tags = [row.get("family") for row in index]
    assert tags == [None] * 37 + [FAMILY, FAMILY], f"the index carries the family tags {tags}"
    loaded = families[FAMILY]["cannot_record"]
    assert all("family" not in row for row in loaded), "the index tagged the loaded rows in place"
    family_index = index[len(pilot_rows) :]
    shared = [row for row in loaded if any(row is tagged for tagged in family_index)]
    assert shared == [], f"the index holds the loaded family rows themselves: {shared}"
    assert len(policy["cannot_record"]) == 37, "loading a family file changed the pilot rows"


@pytest.mark.parametrize(
    "route",
    [REFUSAL_ONLY, NEVER_SENT],
    ids=["refusal_only_pair", "never_sent_route"],
)
def test_family_admits_a_success_for_its_own_family_only(
    tmp_path: Path, route: tuple[str, str]
) -> None:
    families = _families(tmp_path, route)
    method, path = route
    own = _case(f"{FAMILY}_admitted", method, path, FAMILY)
    reached, refusal = _send(tmp_path / "own", own, families)
    assert (reached, refusal) == (1, None), f"the family's own case was not admitted: {refusal}"
    other = _case(f"{OTHER}_refused", method, path, OTHER)
    reached, refusal = _send(tmp_path / "other", other, families)
    assert reached == 0 and refusal is not None, "another family's case was admitted"
    pilot = _case("synthetic_pilot_refused", method, path, None)
    reached, refusal = _send(tmp_path / "pilot", pilot, families)
    assert reached == 0 and refusal is not None, "a pilot case was admitted"


def test_family_admits_a_success_on_a_refusal_only_grant_status_row(tmp_path: Path) -> None:
    families = _families(tmp_path, REFUSAL_ONLY)
    method, path = GRANT_REFUSAL_ONLY
    reached, refusal = _send(tmp_path / "own", _case("other_ok", method, path, OTHER), families)
    assert (reached, refusal) == (1, None), f"the admitting family's case was refused: {refusal}"
    reached, refusal = _send(tmp_path / "alpha", _case("alpha", method, path, FAMILY), families)
    assert reached == 0 and refusal is not None, "a family without the entry was admitted"


def test_declared_seed_step_keeps_the_case_family(tmp_path: Path) -> None:
    families = _families(tmp_path, NEVER_SENT)
    run_root, operator = _run_root(tmp_path)
    counting = _Counting()
    owner = _case(f"{FAMILY}_owner", "GET", "/api/tasks", FAMILY)
    transport = PolicyTransport(
        counting, case=owner, run_root=run_root, origin=ORIGIN, families=families
    )
    method, path = NEVER_SENT
    refusal: str | None = None
    with httpx.Client(transport=transport, trust_env=False) as client:
        with transport.declaring({"method": method, "path": path}, credential="operator"):
            try:
                client.request(
                    method, f"{ORIGIN}{path}", headers={"Authorization": f"Bearer {operator}"}
                )
            except SendRefusedError as error:
                refusal = str(error)
    assert refusal is None and len(counting.requests) == 1, (
        f"a declared seed step lost its case's family: {refusal}"
    )


def test_default_send_reads_the_family_policy_directory(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    directory = tmp_path / "family_policy"
    _write_family(directory, FAMILY, admits=[f"{NEVER_SENT[0]} {NEVER_SENT[1]}"])
    monkeypatch.setattr(pilot_policy, "FAMILY_POLICY_DIR", directory)
    case = _case(f"{FAMILY}_default", NEVER_SENT[0], NEVER_SENT[1], FAMILY)
    reached, refusal = _send(tmp_path, case, None)
    assert (reached, refusal) == (1, None), f"the default send ignored the family file: {refusal}"


@pytest.mark.parametrize(
    ("write", "message"),
    [
        (lambda d: _write_family(d, FAMILY, notes="x"), "unknown key"),
        (lambda d: (d / f"{FAMILY}.json").write_text('{"family": "synthetic_alpha"}'), "missing"),
        (lambda d: _write_family(d, FAMILY, stem=OTHER), "file stem"),
        (lambda d: _write_family(d, FAMILY, admits=["post /api/code-index/prune"]), "malformed"),
        (lambda d: _write_family(d, FAMILY, admits=["POST"]), "malformed"),
        (lambda d: _write_family(d, FAMILY, admits=["POST api/code-index/prune"]), "malformed"),
        (lambda d: _write_family(d, FAMILY, admits=[7]), "malformed"),
        (lambda d: _write_family(d, FAMILY, admits=["GET /api/tasks"]), "does not restrict"),
        (lambda d: _write_family(d, FAMILY, admits=["POST /api/admin/restart"]), "activation"),
    ],
    ids=[
        "unknown_key",
        "missing_key",
        "family_differs_from_stem",
        "lowercase_method",
        "no_route",
        "relative_route",
        "not_a_string",
        "unrestricted_route",
        "activation_route",
    ],
)
def test_malformed_family_file_is_refused(
    tmp_path: Path, write: Callable[[Path], object], message: str
) -> None:
    directory = tmp_path / "family_policy"
    directory.mkdir()
    write(directory)
    with pytest.raises(FamilyPolicyError, match=message):
        pilot_policy.load_family_policies(directory)


ACTIVATION_TEMPLATE = "POST /api/admin/{action}"
ACTIVATION_PATHS = ("/api/admin/restart", "/api/admin/shutdown")


def _pilot_restricting(method: str, route: str) -> dict[str, Any]:
    """The pilot policy with one more refusal-only pair, so an admits entry for it loads."""
    policy = copy.deepcopy(pilot_policy.load_policy())
    policy["routes"]["matrix_post_refusal_only"].append({"method": method, "route": route})
    return policy


@pytest.mark.parametrize(
    "restricted",
    [False, True],
    ids=["template_the_pilot_does_not_restrict", "template_the_pilot_restricts"],
)
def test_admits_template_covering_an_activation_route_is_a_load_error(
    tmp_path: Path, restricted: bool
) -> None:
    directory = tmp_path / "family_policy"
    _write_family(directory, FAMILY, admits=[ACTIVATION_TEMPLATE])
    method, route = ACTIVATION_TEMPLATE.split(" ", 1)
    policy = _pilot_restricting(method, route) if restricted else pilot_policy.load_policy()
    with pytest.raises(FamilyPolicyError, match="activation"):
        pilot_policy.load_family_policies(directory, policy=policy)


def test_family_admit_never_overrides_the_activation_rule(tmp_path: Path) -> None:
    families: dict[str, dict[str, Any]] = {
        FAMILY: {
            "family": FAMILY,
            "cannot_record": [],
            "admits": [ACTIVATION_TEMPLATE, "OPTIONS /api/admin/{action}"],
        }
    }
    reached_by: list[str] = []
    for method in ("POST", "OPTIONS"):
        for path in ACTIVATION_PATHS:
            case = _case(f"{FAMILY}_activation", method, path, FAMILY)
            directory = tmp_path / method.lower() / path.rsplit("/", 1)[1]
            reached, refusal = _send(directory, case, families)
            if reached != 0 or refusal is None:
                reached_by.append(f"{method} {path}")
    assert reached_by == [], f"a family admit let an operator send reach {reached_by}"


def test_a_family_loaded_from_disk_cannot_send_an_activation_route(tmp_path: Path) -> None:
    # The file itself is legal and loads; what is refused is the family case's send to an
    # activation route with the operator credential.
    directory = tmp_path / "family_policy"
    _write_family(
        directory,
        FAMILY,
        rows=ROWS,
        admits=[f"{REFUSAL_ONLY[0]} {REFUSAL_ONLY[1]}"],
        routes={"core": [FAMILY_ROUTE]},
    )
    families = pilot_policy.load_family_policies(directory)
    assert set(families) == {FAMILY}, f"the legal family file did not load: {sorted(families)}"
    sent: dict[str, tuple[int, str | None]] = {}
    for path in ACTIVATION_PATHS:
        case = _case(f"{FAMILY}_activation", "POST", path, FAMILY)
        sent[path] = _send(tmp_path / path.rsplit("/", 1)[1], case, families)
    admitted = {
        path: outcome
        for path, outcome in sent.items()
        if outcome[0] != 0 or outcome[1] is None or "session credential" not in outcome[1]
    }
    assert admitted == {}, f"an activation send was not refused for its credential: {admitted}"


@pytest.mark.parametrize(
    "pair",
    [
        {"method": "OPTIONS", "route": "/api/admin/{action}"},
        {"method": "POST", "route": "/api/admin/{action}"},
        {"method": "GET", "route": "/api/admin/restart"},
        {"method": "POST", "route": "/api/admin/shutdown"},
    ],
    ids=["options_template", "post_template", "other_method_literal", "activation_pair"],
)
def test_family_route_covering_an_activation_route_is_a_load_error(
    tmp_path: Path, pair: dict[str, str]
) -> None:
    directory = tmp_path / "family_policy"
    _write_family(directory, FAMILY, routes={"echo": [pair]})
    with pytest.raises(FamilyPolicyError, match="activation"):
        pilot_policy.load_family_policies(directory)


@pytest.mark.parametrize("where", ["routes", "admits"])
@pytest.mark.parametrize(
    "route",
    ["/api/{rest:path}", "/api/admin/{action:str}"],
    ids=["path_converter", "segment_converter"],
)
def test_converter_route_covering_an_activation_route_is_a_load_error(
    tmp_path: Path, route: str, where: str
) -> None:
    directory = tmp_path / "family_policy"
    policy = pilot_policy.load_policy()
    if where == "routes":
        _write_family(directory, FAMILY, routes={"echo": [{"method": "POST", "route": route}]})
    else:
        policy = _pilot_restricting("POST", route)
        _write_family(directory, FAMILY, admits=[f"POST {route}"])
    with pytest.raises(FamilyPolicyError, match="activation"):
        pilot_policy.load_family_policies(directory, policy=policy)


CONVERTER_ACTIVATION = "/api/synthetic-act/{rest:path}/stop"


@pytest.mark.parametrize(
    ("route", "covers"),
    [
        ("/api/{rest:path}/stop", True),
        ("/api/other/{rest:path}/stop", False),
        ("/api/{rest:path}/start", False),
    ],
    ids=["fixed_segments_agree", "differ_before_converter", "differ_after_converter"],
)
def test_path_converter_route_against_a_path_converter_activation_route(
    tmp_path: Path, route: str, covers: bool
) -> None:
    policy = copy.deepcopy(pilot_policy.load_policy())
    policy["routes"]["activation"] = [{"method": "POST", "route": CONVERTER_ACTIVATION}]
    directory = tmp_path / "family_policy"
    _write_family(directory, FAMILY, routes={"echo": [{"method": "POST", "route": route}]})
    families, refusal = _load_or_refusal(directory, policy)
    if covers:
        assert refusal is not None and "activation" in refusal, (
            f"{route} reaches {CONVERTER_ACTIVATION} yet loaded: {sorted(families)}"
        )
    else:
        assert refusal is None and set(families) == {FAMILY}, (
            f"{route} cannot reach {CONVERTER_ACTIVATION} yet was refused: {refusal}"
        )


def test_family_route_never_overrides_the_activation_rule(tmp_path: Path) -> None:
    families: dict[str, dict[str, Any]] = {
        FAMILY: {
            "family": FAMILY,
            "cannot_record": [],
            "admits": [],
            "routes": {"echo": [{"method": "OPTIONS", "route": "/api/admin/{action}"}]},
        }
    }
    reached_by: list[str] = []
    for family in (FAMILY, None):
        for path in ACTIVATION_PATHS:
            case = _case(f"{FAMILY}_activation", "OPTIONS", path, family)
            directory = tmp_path / str(family) / path.rsplit("/", 1)[1]
            reached, refusal = _send(directory, case, families)
            if reached != 0 or refusal is None:
                reached_by.append(f"{family} OPTIONS {path}")
    assert reached_by == [], f"a family route let an operator send reach {reached_by}"


def _tool_call(name: str, family: str | None) -> tuple[dict[str, Any], dict[str, Any]]:
    """A tool-route case for the family tool, and the body that names it."""
    body = {"server_name": FAMILY_TOOL["server"], "tool_name": FAMILY_TOOL["tool"], "arguments": {}}
    return _case(name, *TOOL_CALL_ROUTE, family), body


def test_family_route_is_refused_without_its_file_and_admitted_with_it(tmp_path: Path) -> None:
    case = _case(f"{FAMILY}_route", FAMILY_ROUTE["method"], FAMILY_ROUTE["route"], FAMILY)
    reached, refusal = _send(tmp_path / "without", case, {})
    assert reached == 0 and refusal is not None and "not in the inventory" in refusal, (
        f"a route no file declares was not refused as outside the inventory: {refusal}"
    )
    directory = tmp_path / "family_policy"
    _write_family(directory, FAMILY, routes={"core": [FAMILY_ROUTE]})
    families = pilot_policy.load_family_policies(directory)
    reached, refusal = _send(tmp_path / "with", case, families)
    assert (reached, refusal) == (1, None), f"the family's own route was not admitted: {refusal}"


def test_family_tool_is_refused_without_its_file_and_admitted_with_it(tmp_path: Path) -> None:
    case, body = _tool_call(f"{FAMILY}_tool", FAMILY)
    reached, refusal = _send(tmp_path / "without", case, {}, body=body)
    named = f"{FAMILY_TOOL['server']}:{FAMILY_TOOL['tool']}"
    assert reached == 0 and refusal is not None and named in refusal, (
        f"a tool no file declares was not refused as outside the inventory: {refusal}"
    )
    directory = tmp_path / "family_policy"
    _write_family(directory, FAMILY, tools={"core": [FAMILY_TOOL]})
    families = pilot_policy.load_family_policies(directory)
    reached, refusal = _send(tmp_path / "with", case, families, body=body)
    assert (reached, refusal) == (1, None), f"the family's own tool was not admitted: {refusal}"


def _pilot_with_block(section: str, name: str) -> dict[str, Any]:
    """The pilot policy with one more synthetic block named ``name`` in ``section``."""
    policy = copy.deepcopy(pilot_policy.load_policy())
    entry = {"method": "GET", "route": "/api/synthetic-pilot/only"}
    if section == "tools":
        entry = {"server": "corpus-stdio", "tool": "synthetic_pilot_only"}
    policy[section][name] = [entry]
    return policy


@pytest.mark.parametrize(
    ("files", "pilot_block", "message"),
    [
        (
            [(FAMILY, {"routes": {"core": [FAMILY_ROUTE]}})],
            ("routes", f"{FAMILY}.core"),
            f"{FAMILY}.core",
        ),
        (
            [(FAMILY, {"tools": {"core": [FAMILY_TOOL]}})],
            ("tools", f"{FAMILY}.core"),
            f"{FAMILY}.core",
        ),
        (
            [(FAMILY, {"routes": {"core": [{"method": "GET", "route": "/api/tasks"}]}})],
            None,
            "GET /api/tasks",
        ),
        (
            [
                (FAMILY, {"routes": {"core": [FAMILY_ROUTE]}}),
                (OTHER, {"routes": {"echo": [FAMILY_ROUTE]}}),
            ],
            None,
            f"{FAMILY_ROUTE['method']} {FAMILY_ROUTE['route']}",
        ),
        (
            [(FAMILY, {"tools": {"core": [{"server": "gobby-tasks", "tool": "create_task"}]}})],
            None,
            "gobby-tasks:create_task",
        ),
        (
            [
                (FAMILY, {"tools": {"core": [FAMILY_TOOL]}}),
                (OTHER, {"tools": {"ping": [FAMILY_TOOL]}}),
            ],
            None,
            f"{FAMILY_TOOL['server']}:{FAMILY_TOOL['tool']}",
        ),
    ],
    ids=[
        "route_block_name",
        "tool_block_name",
        "route_in_the_pilot",
        "route_in_another_family",
        "tool_in_the_pilot",
        "tool_in_another_family",
    ],
)
def test_family_inventory_collision_is_a_load_error(
    tmp_path: Path,
    files: list[tuple[str, dict[str, Any]]],
    pilot_block: tuple[str, str] | None,
    message: str,
) -> None:
    directory = tmp_path / "family_policy"
    for family, keys in files:
        _write_family(directory, family, **keys)
    policy = pilot_policy.load_policy() if pilot_block is None else _pilot_with_block(*pilot_block)
    with pytest.raises(FamilyPolicyError, match=re.escape(message)):
        pilot_policy.load_family_policies(directory, policy=policy)


def test_family_inventory_leaves_the_pilot_inventory_and_its_counts_unchanged(
    tmp_path: Path,
) -> None:
    policy = pilot_policy.load_policy()
    snapshot = copy.deepcopy(policy)
    directory = tmp_path / "family_policy"
    _write_family(
        directory,
        FAMILY,
        rows=ROWS,
        admits=[f"{REFUSAL_ONLY[0]} {REFUSAL_ONLY[1]}"],
        routes={"core": [FAMILY_ROUTE]},
        tools={"core": [FAMILY_TOOL]},
    )
    families = pilot_policy.load_family_policies(directory, policy=policy)
    route = _case(f"{FAMILY}_route", FAMILY_ROUTE["method"], FAMILY_ROUTE["route"], FAMILY)
    reached, refusal = _send(tmp_path / "route", route, families, policy=policy)
    assert (reached, refusal) == (1, None), f"the family route was not admitted: {refusal}"
    tool, body = _tool_call(f"{FAMILY}_tool", FAMILY)
    reached, refusal = _send(tmp_path / "tool", tool, families, body=body, policy=policy)
    assert (reached, refusal) == (1, None), f"the family tool was not admitted: {refusal}"
    pilot = _case("synthetic_pilot_refused", *REFUSAL_ONLY, None)
    reached, refusal = _send(tmp_path / "pilot", pilot, families, policy=policy)
    assert reached == 0 and refusal is not None, "a pilot case was admitted on a refusal-only pair"
    assert policy == snapshot, "loading or applying a family file changed the pilot policy"
    assert len(policy["routes"]["matrix_post_refusal_only"]) == 7, "the refusal-only count moved"
    assert len(policy["cannot_record"]) == 37, "the pilot cannot-record count moved"


ROLE_PREFIX = "synthetic_role_"
FAMILY_ISSUER = f"{FAMILY}_mint_ok"
OTHER_ISSUER = f"{OTHER}_mint_ok"


def _load_or_refusal(
    directory: Path,
    policy: Mapping[str, Any] | None = None,
    manifest_families: list[str] | None = None,
) -> tuple[dict[str, dict[str, Any]], str | None]:
    """The loaded family files, or the loader's refusal as text."""
    try:
        loaded = pilot_policy.load_family_policies(
            directory, policy=policy, manifest_families=manifest_families
        )
    except FamilyPolicyError as error:
        return {}, str(error)
    return loaded, None


def _issued_or_refusal(
    case_name: str, issued: list[str], issuers: Mapping[str, list[str]]
) -> tuple[tuple[str, ...], str | None]:
    """The classes the role issuer check returns for ``case_name``, or its refusal as text."""
    try:
        return recorder_v3_isolation.check_role_issuers(case_name, issued, issuers), None
    except RoleIssuerError as error:
        return (), str(error)


def test_family_role_issuers_join_the_pilot_role_issuer_block(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    pilot = pilot_policy.load_policy()["role_issuers"]
    shared = next(iter(pilot))
    shared_issuer = f"{FAMILY}_shared_ok"
    directory = tmp_path / "family_policy"
    _write_family(
        directory, FAMILY, role_issuers={ROLE_PREFIX: [FAMILY_ISSUER], shared: [shared_issuer]}
    )
    _write_family(directory, OTHER, role_issuers={ROLE_PREFIX: [OTHER_ISSUER]})
    families, refusal = _load_or_refusal(directory)
    assert refusal is None, f"a family file declaring its own role issuers was refused: {refusal}"
    assert set(families) == {FAMILY, OTHER}, f"the family files loaded as {sorted(families)}"
    monkeypatch.setattr(pilot_policy, "FAMILY_POLICY_DIR", directory)
    block = recorder_v3_isolation.role_issuer_block()
    expected = {prefix: set(names) for prefix, names in pilot.items()}
    expected[ROLE_PREFIX] = {FAMILY_ISSUER, OTHER_ISSUER}
    expected[shared] = expected[shared] | {shared_issuer}
    found = {prefix: set(names) for prefix, names in block.items()}
    assert found == expected, (
        "the role issuer block is not the union of the pilot block and every family block"
    )
    assert len(block[shared]) == len(expected[shared]), "the merged block lists a case twice"
    assert pilot_policy.load_policy()["role_issuers"] == pilot, "the pilot block changed"


def test_family_role_issuer_still_refuses_a_class_it_did_not_list(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    other_class = next(iter(pilot_policy.load_policy()["role_issuers"]))
    directory = tmp_path / "family_policy"
    _write_family(directory, FAMILY, role_issuers={ROLE_PREFIX: [FAMILY_ISSUER]})
    monkeypatch.setattr(pilot_policy, "FAMILY_POLICY_DIR", directory)
    block = recorder_v3_isolation.role_issuer_block()
    outcome = _issued_or_refusal(FAMILY_ISSUER, [f"{ROLE_PREFIX}one"], block)
    assert outcome == ((ROLE_PREFIX,), None), (
        f"the family-listed issuer was not admitted for its own class: {outcome[1]}"
    )
    classes, refusal = _issued_or_refusal(FAMILY_ISSUER, [f"{other_class}one"], block)
    assert refusal is not None and f"the block lists {ROLE_PREFIX}" in refusal, (
        f"a family-listed issuer minting a class it did not list was not refused: {classes}"
    )
    _classes, refusal = _issued_or_refusal(FAMILY_ISSUER, [], block)
    assert refusal is not None and "issued no role" in refusal, (
        "a family-listed issuer that minted nothing was not refused"
    )
    _classes, refusal = _issued_or_refusal(OTHER_ISSUER, [f"{ROLE_PREFIX}two"], block)
    assert refusal is not None and "not a listed issuer" in refusal, (
        "an unlisted case minting the family's class was not refused"
    )


@pytest.mark.parametrize(
    ("role_issuers", "message"),
    [
        ({ROLE_PREFIX: [OTHER_ISSUER]}, "outside the family"),
        ({ROLE_PREFIX: ["synthetic_pilot_mint_ok"]}, "outside the family"),
        ({ROLE_PREFIX: [f"{FAMILY}x_mint_ok"]}, "outside the family"),
        ({ROLE_PREFIX: [FAMILY]}, "outside the family"),
        ([FAMILY_ISSUER], "must map each role class prefix"),
        ({ROLE_PREFIX: FAMILY_ISSUER}, "must map each role class prefix"),
        ({ROLE_PREFIX: [7]}, "must map each role class prefix"),
    ],
    ids=[
        "case_of_another_family",
        "case_of_no_family",
        "family_name_without_separator",
        "bare_family_name",
        "not_a_mapping",
        "names_not_a_list",
        "name_not_a_string",
    ],
)
def test_family_role_issuers_refused_when_foreign_or_malformed(
    tmp_path: Path, role_issuers: Any, message: str
) -> None:
    directory = tmp_path / "family_policy"
    _write_family(directory, FAMILY, role_issuers=role_issuers)
    with pytest.raises(FamilyPolicyError, match=re.escape(message)):
        pilot_policy.load_family_policies(directory)


SECOND_PREFIX = "synthetic_second_role_"


def test_family_role_issuer_listed_under_a_second_class_in_its_own_file_is_refused(
    tmp_path: Path,
) -> None:
    directory = tmp_path / "family_policy"
    _write_family(
        directory,
        FAMILY,
        role_issuers={ROLE_PREFIX: [FAMILY_ISSUER], SECOND_PREFIX: [FAMILY_ISSUER]},
    )
    families, refusal = _load_or_refusal(directory)
    assert refusal is not None, f"a case listed under two classes was loaded: {sorted(families)}"
    assert refusal == (
        f"{FAMILY}.json: role issuer {FAMILY_ISSUER} is already listed under {ROLE_PREFIX}"
    ), f"the refusal does not name the case and its first class: {refusal}"


def test_family_role_issuer_listed_by_the_pilot_under_another_class_is_refused(
    tmp_path: Path,
) -> None:
    policy = copy.deepcopy(pilot_policy.load_policy())
    policy.setdefault("role_issuers", {})[SECOND_PREFIX] = [FAMILY_ISSUER]
    directory = tmp_path / "family_policy"
    _write_family(directory, FAMILY, role_issuers={ROLE_PREFIX: [FAMILY_ISSUER]})
    families, refusal = _load_or_refusal(directory, policy)
    assert refusal is not None, (
        f"a case the pilot lists under another class was loaded: {sorted(families)}"
    )
    assert refusal == (
        f"{FAMILY}.json: role issuer {FAMILY_ISSUER} is already listed under {SECOND_PREFIX}"
    ), f"the refusal does not name the case and the pilot's class: {refusal}"
    agreeing = {**policy, "role_issuers": {ROLE_PREFIX: [FAMILY_ISSUER]}}
    same, refusal = _load_or_refusal(directory, agreeing)
    assert refusal is None and set(same) == {FAMILY}, (
        f"a case listed under the same class by the pilot and its family was refused: {refusal}"
    )


LONGER_FAMILY = f"{FAMILY}_nodefault"
LONGER_ISSUER = f"{LONGER_FAMILY}_mint_ok"


def test_family_cannot_list_a_case_of_a_longer_family_it_prefixes(tmp_path: Path) -> None:
    names = [FAMILY, LONGER_FAMILY]
    shorter = tmp_path / "shorter"
    _write_family(shorter, FAMILY, role_issuers={ROLE_PREFIX: [LONGER_ISSUER]})
    families, refusal = _load_or_refusal(shorter, manifest_families=names)
    assert refusal == (
        f"{FAMILY}.json: role issuer {LONGER_ISSUER} is outside the family {FAMILY}"
    ), f"{FAMILY} listed a case of {LONGER_FAMILY}: loaded {sorted(families)}, refusal {refusal}"
    longer = tmp_path / "longer"
    _write_family(longer, LONGER_FAMILY, role_issuers={ROLE_PREFIX: [LONGER_ISSUER]})
    _write_family(longer, FAMILY, role_issuers={SECOND_PREFIX: [FAMILY_ISSUER]})
    families, refusal = _load_or_refusal(longer, manifest_families=names)
    assert refusal is None and set(families) == set(names), (
        f"each family listing its own case was refused: {refusal}"
    )


def _prefixing_manifest_families() -> list[tuple[str, str]]:
    """Each pair of committed manifest families where the first name prefixes the second."""
    names = sorted(pilot_family.manifest().get("families", {}))
    return [(short, long) for short in names for long in names if long.startswith(f"{short}_")]


def test_family_membership_defaults_to_the_committed_manifest_families(tmp_path: Path) -> None:
    pairs = _prefixing_manifest_families()
    assert pairs, "no committed manifest family name prefixes another"
    short, long = pairs[0]
    case = f"{long}_synthetic_mint_ok"
    directory = tmp_path / "family_policy"
    _write_family(directory, short, role_issuers={ROLE_PREFIX: [case]})
    families, refusal = _load_or_refusal(directory)
    assert refusal == f"{short}.json: role issuer {case} is outside the family {short}", (
        f"{short} listed a case of the manifest family {long}: loaded {sorted(families)}, "
        f"refusal {refusal}"
    )


TWO_CONVERTERS = "/api/synthetic-alpha/{head:path}/mid/{tail:path}"


def _two_converter_files(
    directory: Path, where: str, route: str = TWO_CONVERTERS
) -> Mapping[str, Any]:
    """A family directory and pilot policy that place ``route`` in ``where``."""
    pair = {"method": "POST", "route": route}
    if where == "routes":
        _write_family(directory, FAMILY, routes={"echo": [pair]})
        return pilot_policy.load_policy()
    policy = copy.deepcopy(pilot_policy.load_policy())
    if where == "admits":
        # The pilot restricts the template only through a never-sent row, so no routes
        # block anywhere holds it and the family's admits entry is its one placement.
        _write_family(directory, FAMILY, admits=[f"POST {route}"])
        policy["cannot_record"].append(
            {"item": f"POST {route}", "reason": "synthetic", "owner": "synthetic"}
        )
        return policy
    _write_family(directory, FAMILY)
    policy["routes"]["synthetic_two_converters"] = [pair]
    return policy


def _routes_holding(policy: Mapping[str, Any], directory: Path, route: str) -> list[str]:
    """The pilot and family routes blocks that hold ``route``."""
    blocks = [("pilot", policy.get("routes", {}))]
    for path in sorted(directory.glob("*.json")):
        blocks.append((path.name, json.loads(path.read_text()).get("routes", {})))
    return [
        f"{owner}:{block}"
        for owner, routes in blocks
        for block, pairs in routes.items()
        if any(pair.get("route") == route for pair in pairs)
    ]


@pytest.mark.parametrize("where", ["routes", "admits", "pilot"])
def test_route_template_with_two_path_converters_is_a_load_error(
    tmp_path: Path, where: str
) -> None:
    directory = tmp_path / "family_policy"
    policy = _two_converter_files(directory, where)
    if where == "admits":
        held = _routes_holding(policy, directory, TWO_CONVERTERS)
        assert held == [], f"the admits-only template is also in routes blocks: {held}"
    families, refusal = _load_or_refusal(directory, policy)
    assert refusal is not None and "path converter" in refusal and TWO_CONVERTERS in refusal, (
        f"a {where} route with two path converters loaded: {sorted(families)}, refusal {refusal}"
    )
    if where == "admits":
        entry = f"POST {TWO_CONVERTERS}"
        assert f"{FAMILY}.json" in refusal and entry in refusal, (
            f"the refusal does not name the admits entry {entry} of {FAMILY}.json: {refusal}"
        )


# Path converter placements the path alone cannot split, or that route_matches cannot match
# because the converter does not fill its whole segment.
UNSPLITTABLE_CONVERTERS = [
    pytest.param("/api/synthetic-alpha/x{head:path}/{tail:path}", id="text_then_two"),
    pytest.param("/api/synthetic-alpha/{head:path}{tail:path}", id="two_in_one_segment"),
    pytest.param("/api/synthetic-alpha/{head1:path}/{tail:path}", id="digit_in_name"),
    pytest.param("/api/synthetic-alpha/{Head:path}/{tail:path}", id="uppercase_name"),
    pytest.param("/api/synthetic-alpha/x{head:path}", id="one_after_text"),
    pytest.param("/api/synthetic-alpha/{head:path}.json", id="one_before_text"),
]


@pytest.mark.parametrize("where", ["routes", "admits", "pilot"])
@pytest.mark.parametrize("route", UNSPLITTABLE_CONVERTERS)
def test_route_template_with_an_unsplittable_path_converter_is_a_load_error(
    tmp_path: Path, where: str, route: str
) -> None:
    directory = tmp_path / "family_policy"
    policy = _two_converter_files(directory, where, route)
    families, refusal = _load_or_refusal(directory, policy)
    assert refusal is not None and "path converter" in refusal and route in refusal, (
        f"a {where} route {route} loaded: {sorted(families)}, refusal {refusal}"
    )
