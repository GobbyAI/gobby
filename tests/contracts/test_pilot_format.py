"""The pilot case format: credential recipes, case keys, seeds, startup keys and rank normalizers.

Loader tests write synthetic corpora into a temporary directory. Tests that need a database use
a per-run database on the isolated test hub. The recorder's family-mode tests, which start
daemons, live in test_pilot_family_recording.py.
"""

from __future__ import annotations

import json
import secrets
import sys
import uuid
from collections.abc import Iterator, Mapping
from contextlib import contextmanager
from datetime import datetime
from pathlib import Path
from typing import Any

import httpx
import pytest

from gobby.agents.team_admission_records import team_binding
from gobby.storage.agents import ACTIVE_AGENT_RUN_STATUSES
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.mcp import LocalMCPManager
from gobby.storage.projects import GLOBAL_PROJECT_ID
from gobby.storage.sessions import LIVE_SESSION_STATUSES
from gobby.utils import api_key_format
from gobby.utils.break_glass import break_glass_path
from tests.contracts import (
    corpus_v3,
    normalizers_v3,
    pilot_family,
    pilot_policy,
    pilot_replay,
    pilot_scan,
    pilot_send,
    recorder_v3,
    recorder_v3_credentials,
    recorder_v3_seeds,
    recorder_v3_startup,
)
from tests.contracts.catalog.harness_startup import HARNESS_STARTUP_KEYS
from tests.contracts.normalizers_v3 import NormalizationError, Window
from tests.contracts.pilot_format_cases import FAMILY, _case, _load, _loads, _refused
from tests.contracts.recorder_daemon_v3 import _apply_schema, _seed_rows
from tests.contracts.recorder_v3_credentials import (
    CREDENTIAL_KINDS,
    INVALID_FORMS,
    VALUELESS,
    Credential,
    CredentialError,
    RecipeContext,
)
from tests.contracts.recorder_v3_redact import (
    MIN_SECRET_CHARS,
    SecretRegistry,
    seed_from_run_home,
)
from tests.contracts.recorder_v3_seeds import PILOT_NS, Principal, SeededCase, SeedError
from tests.contracts.recorder_v3_startup import StartupError
from tests.contracts.recorder_v3_support import E2E_MACHINE_ID, RecorderError, send_seed_http

CONTRACTS = Path(__file__).resolve().parent
VECTORS: dict[str, Any] = json.loads((CONTRACTS / "pilot_normalizer_vectors.json").read_text())
WINDOW = Window(
    start=datetime.fromisoformat(VECTORS["window"]["start"]),
    end=datetime.fromisoformat(VECTORS["window"]["end"]),
)
HEAD_TAG = "head:" + "0" * 40
RULE_BODY = {"event": "before_tool", "effects": [{"type": "block", "reason": "synthetic"}]}


def _run_home(tmp_path: Path) -> tuple[Path, str]:
    home = tmp_path / "run" / ".gobby-home"
    home.mkdir(parents=True)
    operator = "gobby_" + secrets.token_hex(24)
    (home / "bootstrap.yaml").write_text(f"api_key: {operator}\n")
    return home, operator


def _context(home: Path, operator: str, **principals: Principal) -> RecipeContext:
    client = httpx.Client(transport=httpx.MockTransport(lambda _r: httpx.Response(200, json={})))
    return RecipeContext(
        run_home=home,
        client=client,
        operator=operator,
        registry=SecretRegistry(),
        principals=principals,
    )


def _principal(label: str, kind: str = "session") -> Principal:
    return Principal(label=label, kind=kind, session_id=str(uuid.uuid4()), session_ref="#1")


def test_credential_recipes_parse_and_refuse_unknown(tmp_path: Path) -> None:
    for kind in sorted(CREDENTIAL_KINDS):
        parsed = recorder_v3_credentials.parse_credential(f"{kind}:holder")
        assert parsed == Credential(kind=kind, label="holder"), f"{kind}:holder does not parse"
    for form in sorted(INVALID_FORMS):
        parsed = recorder_v3_credentials.parse_credential(f"invalid:{form}")
        assert parsed == Credential(kind="invalid", form=form), f"invalid:{form} does not parse"
    for bare in ("none", "operator", "grant", "break_glass"):
        assert recorder_v3_credentials.parse_credential(bare) == Credential(kind=bare)
    for bad in ("wizard:holder", "session:Holder", "session:", "invalid:unknown_form", "root"):
        with pytest.raises(CredentialError):
            recorder_v3_credentials.parse_credential(bad)
    _loads(tmp_path / "ok", [_case("pilot_probe_session", credential="session:holder")], "a kind")
    _refused(tmp_path / "bad", [_case("pilot_probe_bad", credential="wizard:holder")], "a kind")


def _no_home(cls: type[Path]) -> Path:
    raise AssertionError("a recipe read Path.home()")


def test_recipe_headers_come_from_run_home(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    home, operator = _run_home(tmp_path)
    context = _context(home, operator)
    # Each comparison is made before its assert, so a failure prints no run-generated value.
    headers = recorder_v3_credentials.credential_headers("operator", context=context)
    is_run_key = headers == {"Authorization": f"Bearer {operator}"}
    assert is_run_key, "the operator is not the run's key"
    glass = secrets.token_urlsafe(32)
    path = break_glass_path(home)
    path.write_text(glass)
    path.chmod(0o600)
    monkeypatch.setattr(Path, "home", classmethod(_no_home))
    headers = recorder_v3_credentials.credential_headers("break_glass", context=context)
    is_home_file = headers == {"X-Gobby-Break-Glass": glass}
    assert is_home_file, "break-glass is not the run home's file"
    garbage = recorder_v3_credentials.credential_headers("invalid:bearer_garbage", context=context)
    value = garbage["Authorization"].removeprefix("Bearer ")
    long_enough = len(value) >= MIN_SECRET_CHARS
    assert long_enough, "a built value is shorter than the minimum"
    registered = value in {entry.value for entry in context.registry.entries()}
    assert registered, "not registered"


def test_mcp_case_sends_case_credential(tmp_path: Path) -> None:
    home, operator = _run_home(tmp_path)
    caller = _principal("caller")
    context = _context(home, operator, caller=caller)
    rest: dict[str, Any] = {
        "name": "pilot_probe_rest",
        "kind": "mcp",
        "credential": "session:caller",
        "invocation": {
            "server": "gobby-tasks",
            "tool": "get_task",
            "arguments": {},
            "transport": "rest",
        },
    }
    headers = recorder_v3_credentials.case_send_headers(rest, context=context)
    bearer = headers.get("Authorization", "")
    session_bearer = bearer.startswith("Bearer ") and operator not in bearer
    assert session_bearer, "the operator is sent"
    assert headers.get("X-Gobby-Session-Id") == caller.session_id, "the session is not bound"
    http = {**rest, "invocation": {**rest["invocation"], "transport": "http"}}
    assert pilot_scan.lint_pilot_case(http), "a non-operator /mcp case passes the lint"
    assert pilot_scan.lint_pilot_case({**http, "credential": "operator"}) == []
    sent = _send_mcp_http_case({**http, "credential": "operator"}, home=home, context=context)
    assert len(sent) == 3, "the initialize, notification and call were not all sent"
    carries_operator = [
        request.headers.get("authorization") == f"Bearer {operator}" for request in sent
    ]
    assert all(carries_operator), "an http /mcp request does not carry the operator mapping"
    selectors = [name for request in sent for name in request.headers if name.lower() in SELECTORS]
    assert selectors == [], "an http /mcp request carries a session selector header"


SELECTORS = frozenset({"x-gobby-session-id", "x-gobby-agent-run-id"})


def _mcp_answer(request: httpx.Request) -> httpx.Response:
    message = json.loads(request.content)
    if message.get("method") == "initialize":
        result = {"protocolVersion": recorder_v3.MCP_PROTOCOL_VERSION}
        body = {"jsonrpc": "2.0", "id": message["id"], "result": result}
        return httpx.Response(200, headers={"mcp-session-id": "synthetic"}, json=body)
    if "id" not in message:
        return httpx.Response(202)
    return httpx.Response(200, json={"jsonrpc": "2.0", "id": message["id"], "result": {}})


def _send_mcp_http_case(
    case: Mapping[str, Any], *, home: Path, context: RecipeContext
) -> list[httpx.Request]:
    """Send an http /mcp case through the recorder's sender and the policy transport.

    The case's proxy call is wrapped as the /mcp ``call_tool`` it is on the wire; every
    request the policy admits reaches the answering transport and is returned.
    """
    sent: list[httpx.Request] = []

    def answer(request: httpx.Request) -> httpx.Response:
        sent.append(request)
        return _mcp_answer(request)

    target = case["invocation"]
    invocation = {
        "tool": "call_tool",
        "arguments": {
            "server_name": target["server"],
            "tool_name": target["tool"],
            "arguments": target["arguments"],
        },
    }
    mapping = recorder_v3_credentials.case_send_headers(case, context=context)
    pool = pilot_send.ClientPool(
        "http://127.0.0.1:1", run_root=home.parent, transport=httpx.MockTransport(answer)
    )
    try:
        recorder_v3.send_mcp_http(pool.client(case), invocation, operator=mapping)
    finally:
        pool.close()
    return sent


def test_target_key_and_backend_twin_and_coverage_label(tmp_path: Path) -> None:
    twin = _case("pilot_probe_status")
    backend = _case("pilot_probe_backend_status", target="backend")
    _loads(tmp_path / "pair", [twin, backend], "a backend case with its twin")
    _refused(tmp_path / "value", [_case("pilot_probe_x", target="sideways")], "a bad target")
    _refused(tmp_path / "alone", [backend], "a backend case without a twin")
    covered = pilot_scan.covered_ledger_keys([backend])
    assert "HTTP GET /api/auth/status" not in covered, "a backend case counts as coverage"
    assert pilot_scan.covered_ledger_keys([twin, backend]) == {"HTTP GET /api/auth/status"}


def test_ledger_path_converter_matches_nested_request_path(tmp_path: Path) -> None:
    nested = _case("synthetic_nested_path", ledger_key="HTTP GET /api/probe/{name:path}")
    nested["request"]["path"] = "/api/probe/alpha/beta"
    _loads(tmp_path / "nested", [nested], "a path converter with two segments")

    single = {**nested, "ledger_key": "HTTP GET /api/probe/{name}"}
    refused = _load(tmp_path / "single", [single])
    assert isinstance(refused, str) and "ledger_key route" in refused

    empty = {**nested, "request": {**nested["request"], "path": "/api/probe/"}}
    refused = _load(tmp_path / "empty", [empty])
    assert isinstance(refused, str) and "ledger_key route" in refused


def test_simulated_peer_backend_case_loads_without_a_twin(tmp_path: Path) -> None:
    forwarded = {"X-Forwarded-For": "203.0.113.9"}
    request = {"method": "GET", "path": "/api/auth/status", "query": {}, "headers": forwarded}
    untagged = _case("pilot_probe_backend_peer", target="backend", tags=[HEAD_TAG])
    untagged["request"] = {**request, "body": None}
    _refused(tmp_path / "untagged", [untagged], "an untagged backend case without a twin")
    other_scope = {**untagged, "tags": [HEAD_TAG, "scope:peer-resolvable"]}
    _refused(tmp_path / "scope", [other_scope], "a backend case of another scope without a twin")
    peer = {**untagged, "tags": [HEAD_TAG, "scope:simulated-peer"]}
    loaded = _load(tmp_path / "peer", [peer])
    assert isinstance(loaded, list), f"the simulated-peer backend case is refused: {loaded}"
    assert [case["name"] for case in loaded] == [peer["name"]], "the peer case is not loaded"


@contextmanager
def _migrated(tmp_path: Path) -> Iterator[tuple[PostgresHubDatabase, str]]:
    """A per-run database with the checkout's schema applied; yields it and its run token."""
    home = tmp_path / "schema-home"
    home.mkdir(parents=True, exist_ok=True)
    with recorder_v3.open_run_database() as run:
        _apply_schema(run.url, home)
        database = PostgresHubDatabase(run.url)
        try:
            yield database, run.name.rsplit("_", 1)[1][:8]
        finally:
            database.close()


SEEDS = [
    {"project": {"policy": {}}},
    {"principal": {"label": "caller", "kind": "session", "status": "active", "agent": "agent"}},
    {"principal": {"label": "seat", "kind": "agent_run", "status": "active", "agent": "agent"}},
]


def test_seed_kinds_apply_with_fixed_ids(tmp_path: Path) -> None:
    name = "pilot_probe_seeded"
    assert recorder_v3_seeds.case_project_id(name) == str(uuid.uuid5(PILOT_NS, name)), (
        "the case project id is not fixed by the case name"
    )
    assert recorder_v3_seeds.SEED_KINDS >= {"project", "principal", "git", "team"}
    case = {"name": name, "seed": SEEDS}
    with _migrated(tmp_path) as (database, token):
        first = recorder_v3_seeds.apply_case_seeds(
            case, database=database, run_root=tmp_path / "run", run_token=token
        )
        assert first.project_id == recorder_v3_seeds.case_project_id(name)
        assert set(first.principals) == {"caller", "seat"}, "a principal is not seeded"
        with pytest.raises(SeedError):
            recorder_v3_seeds.apply_case_seeds(
                {"name": "pilot_probe_unknown", "seed": [{"wizard": {}}]},
                database=database,
                run_root=tmp_path / "run",
                run_token=token,
            )


def test_startup_keys_apply_and_inventory_holds(tmp_path: Path) -> None:
    changed = {**RULE_BODY, "unknown_field": 1}
    with pytest.raises(StartupError):
        recorder_v3_startup.validate_definition("rules", changed)
    recorder_v3_startup.validate_definition("rules", RULE_BODY)
    entry = {"definitions": {"rules": [{"name": "synthetic-probe-rule", "definition": RULE_BODY}]}}
    with _migrated(tmp_path) as (database, _token):
        recorder_v3_startup.apply_pilot_startup(
            entry,
            database=database,
            home=tmp_path / "home",
            project_root=tmp_path / "project",
            machine_id=str(uuid.uuid4()),
        )
        inventory = recorder_v3_startup.definition_inventory(database)
        assert "synthetic-probe-rule" in inventory.get("rules", []), "the declared rule is absent"


def test_an_engines_startup_key_provisions_its_stores_once(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """Each provisioning mints fresh run stores and rewrites the config, so a second one replaces
    the first."""
    from tests.contracts import recorder_v3_engines

    provisioned: list[Mapping[str, Any]] = []
    monkeypatch.setattr(
        recorder_v3_engines, "apply_engines", lambda switches, **_: provisioned.append(switches)
    )
    switches = {"memory": True}
    with _migrated(tmp_path) as (database, _token):
        recorder_v3_startup.apply_pilot_startup(
            {"engines": switches},
            database=database,
            home=tmp_path / "home",
            project_root=tmp_path / "project",
            machine_id=str(uuid.uuid4()),
        )
    assert provisioned == [switches], f"one engines key provisioned {len(provisioned)} times"


SEAT_BODY = {
    "name": "synthetic-probe-seat",
    "prompts": {"agent": "Synthetic seat."},
    "workflows": {"rule_selectors": {"include": ["name:synthetic-probe-*"], "exclude": []}},
}
FLOW_BODY = {
    "name": "synthetic-probe-flow",
    "type": "pipeline",
    "steps": [{"id": "only", "exec": "true"}],
}
PROBE_DEFINITIONS = {
    "rules": [{"name": "synthetic-probe-rule", "definition": RULE_BODY}],
    "agents": [
        {"name": "default", "definition": {**SEAT_BODY, "name": "default"}},
        {"name": "synthetic-probe-seat", "definition": SEAT_BODY},
    ],
    "pipelines": [{"name": "synthetic-probe-flow", "definition": FLOW_BODY}],
}


def test_startup_agents_and_pipelines_apply_and_inventory_lists_three_kinds(
    tmp_path: Path,
) -> None:
    for kind, body in (("agents", SEAT_BODY), ("pipelines", FLOW_BODY)):
        recorder_v3_startup.validate_definition(kind, body)
        with pytest.raises(StartupError):
            recorder_v3_startup.validate_definition(kind, {**body, "misspelt_field": 1})
    with _migrated(tmp_path) as (database, _token):
        recorder_v3_startup.apply_pilot_startup(
            {"definitions": PROBE_DEFINITIONS},
            database=database,
            home=tmp_path / "home",
            project_root=tmp_path / "project",
            machine_id=str(uuid.uuid4()),
        )
        inventory = recorder_v3_startup.definition_inventory(database)
    assert inventory == {
        "rules": ["synthetic-probe-rule"],
        "agents": ["default", "synthetic-probe-seat"],
        "pipelines": ["synthetic-probe-flow"],
    }, f"the inventory after a three-kind startup is {inventory}"


TEAM_FLOW = {
    "name": "synthetic-team-flow",
    "definition": {**FLOW_BODY, "name": "synthetic-team-flow"},
}
TEAM_SEED = {
    "team": {
        "pipeline": "synthetic-team-flow",
        "seats": {"build": {"label": "builder", "agent": "synthetic-probe-seat"}},
        "holder": "build",
    }
}


def test_team_seed_records_a_treeless_single_task_binding(tmp_path: Path) -> None:
    from gobby.agents.team_admission_records import admission_step, recorded_team
    from gobby.storage.pipelines import LocalPipelineExecutionManager

    case = {"name": "pilot_probe_team", "seed": [{"project": {}}, TEAM_SEED]}
    with _migrated(tmp_path) as (database, token):
        recorder_v3_startup.apply_pilot_startup(
            {"definitions": {"pipelines": [TEAM_FLOW]}},
            database=database,
            home=tmp_path / "home",
            project_root=tmp_path / "project",
            machine_id=str(uuid.uuid4()),
        )
        seeded = recorder_v3_seeds.apply_case_seeds(
            case, database=database, run_root=tmp_path / "run", run_token=token
        )
        with database.transaction() as connection:
            rows = connection.execute(
                "SELECT id FROM pipeline_executions WHERE pipeline_name = %s",
                (TEAM_FLOW["name"],),
            ).fetchall()
        assert len(rows) == 1
        execution_id = str(rows[0]["id"])
        binding = team_binding(database, execution_id)
        executions = LocalPipelineExecutionManager(database, None)
        team_record = recorded_team(admission_step(executions, execution_id)) or {}
    assert set(seeded.principals) == {"builder"}, "the team seed does not seat its one seat"
    assert binding is not None, "the team seed leaves no readable admission binding"
    recorded = {
        "branch": binding.branch,
        "base_branch": binding.base_branch,
        "mode": binding.mode,
        "worktree_id": binding.worktree_id,
    }
    expected = {"branch": "main", "base_branch": "main", "mode": "single", "worktree_id": None}
    assert recorded == expected, f"the team seed's binding records {recorded}"
    assert team_record.get("checkout_mode") == "none"


def test_family_startup_sends_landed_and_pilot_keys_to_their_appliers(tmp_path: Path) -> None:
    entry = {"config": {}, "secrets": [], "definitions": {"rules": PROBE_DEFINITIONS["rules"]}}
    with _migrated(tmp_path) as (database, _token):
        refusal: str | None = None
        try:
            recorder_v3_startup.apply_family_startup(
                entry,
                database=database,
                home=tmp_path / "home",
                project_root=tmp_path / "project",
                machine_id=str(uuid.uuid4()),
            )
        except StartupError as error:
            refusal = str(error)
        assert refusal is None, f"a startup with landed and pilot keys is refused: {refusal}"
        rules = recorder_v3_startup.definition_inventory(database).get("rules")
        assert rules == ["synthetic-probe-rule"], f"the startup rules are {rules}"


def test_manifest_startup_accepts_definitions_and_refuses_unknown_kind(tmp_path: Path) -> None:
    case = _case("pilot_probe_startup")
    good = {FAMILY: {"definitions": PROBE_DEFINITIONS}}
    loaded = _load(tmp_path / "good", [case], startup=good)
    assert isinstance(loaded, list), f"a startup with definitions is refused: {loaded}"
    wizard: dict[str, Any] = {FAMILY: {"definitions": {"wizards": []}}}
    kind = _load(tmp_path / "kind", [case], startup=wizard)
    assert isinstance(kind, str) and "wizards" in kind, "an unknown definition kind is accepted"
    nameless = {FAMILY: {"definitions": {"rules": [{"definition": RULE_BODY}]}}}
    name = _load(tmp_path / "name", [case], startup=nameless)
    assert isinstance(name, str) and "name" in name, "a definition without a name is accepted"
    grouped: dict[str, Any] = {FAMILY: {"variant": {"definitions": {"wizards": []}}}}
    group = _load(tmp_path / "group", [case], groups=grouped)
    assert isinstance(group, str) and "wizards" in group, "a group's unknown kind is accepted"


PILOT_STARTUP = {
    "mcp_servers": [
        {
            "name": "corpus-stdio",
            "transport": "stdio",
            "command": "@python@",
            "args": ["-I", "@fixtures@/gateway/fixture_mcp_server.py"],
        }
    ],
    "break_glass": True,
    "git_histories": {
        "base": {
            "commits": [
                {"branch": "trunk", "message": "synthetic-base", "files": {"README.md": "x\n"}}
            ],
            "expected_shas": ["0" * 40],
        }
    },
    "sql": ["synthetic_trigger.sql"],
}
BAD_PILOT_SHAPES: dict[str, Any] = {
    "mcp_servers": [{"name": "corpus-stdio", "transport": "stdio", "url": "http://x"}],
    "break_glass": "yes",
    "git_histories": {"base": {"commits": [], "expected_shas": ["abc"]}},
    "sql": ["../outside.sql"],
}


def test_loader_and_applier_agree_on_the_startup_key_set() -> None:
    from tests.contracts.recorder_v3_agents import FAKE_AGENTS_KEY
    from tests.contracts.recorder_v3_mcp_fixtures import MCP_FIXTURES_KEY
    from tests.contracts.recorder_v3_stores import ENGINES_KEY

    landed = {"config", "channels", "secrets"}
    run = {ENGINES_KEY, FAKE_AGENTS_KEY, MCP_FIXTURES_KEY}
    expected = (
        landed
        | recorder_v3_startup.PILOT_STARTUP_KEYS
        | set(recorder_v3_startup.DAEMON_VARIABLE_KEYS)
        # The recorder daemon applies these before the start; the applier refuses them.
        | HARNESS_STARTUP_KEYS
        | run
        # The recorder daemon applies these before the start; the applier refuses them.
        | HARNESS_STARTUP_KEYS
    )
    assert corpus_v3.STARTUP_KEYS == expected, (
        f"the loader keys {sorted(corpus_v3.STARTUP_KEYS)} differ from {sorted(expected)}"
    )


@pytest.mark.parametrize("key", sorted(PILOT_STARTUP))
def test_manifest_accepts_each_pilot_startup_key_in_a_family_and_a_group(
    tmp_path: Path, key: str
) -> None:
    case = _case("pilot_probe_startup")
    entry = {key: PILOT_STARTUP[key]}
    family = _load(tmp_path / "family", [case], startup={FAMILY: entry})
    assert isinstance(family, list), f"a family startup with {key} is refused: {family}"
    grouped = {FAMILY: {"variant": entry}}
    group = _load(tmp_path / "group", [case], groups=grouped)
    assert isinstance(group, list), f"a group addition with {key} is refused: {group}"


@pytest.mark.parametrize("key", sorted(BAD_PILOT_SHAPES))
def test_manifest_refuses_a_misshapen_pilot_startup_key(tmp_path: Path, key: str) -> None:
    case = _case("pilot_probe_startup")
    entry = {key: BAD_PILOT_SHAPES[key]}
    family = _load(tmp_path / "family", [case], startup={FAMILY: entry})
    assert isinstance(family, str) and key in family, f"a misshapen {key} startup is accepted"
    grouped = {FAMILY: {"variant": entry}}
    group = _load(tmp_path / "group", [case], groups=grouped)
    assert isinstance(group, str) and key in group, f"a misshapen {key} group is accepted"


def test_group_startup_adds_its_definitions_to_the_family_startup() -> None:
    family = {"definitions": {"rules": [{"name": "synthetic-a"}], "agents": [{"name": "default"}]}}
    added = {"definitions": {"rules": [{"name": "synthetic-b", "source": "custom"}]}}
    manifest = {"startup": {FAMILY: family}, "groups": {FAMILY: {"variant": added}}}
    merged = pilot_replay.group_startup(f"{FAMILY}/variant", FAMILY, manifest) or {}
    definitions = merged.get("definitions", {})
    assert [r["name"] for r in definitions.get("rules", [])] == ["synthetic-a", "synthetic-b"], (
        "a group's rules replace the family's rather than adding to them"
    )
    assert definitions.get("agents") == [{"name": "default"}], "the family agents are dropped"
    assert pilot_replay.group_startup(FAMILY, FAMILY, manifest) == family


OWN_SQL_CASE = "pilot_probe_own_sql"


def test_own_daemon_startup_adds_the_entry_named_after_its_case() -> None:
    family = {"definitions": {"rules": [{"name": "synthetic-a"}]}, "break_glass": True}
    added = {"sql": ["make_marker.sql", "fill_marker.sql"]}
    manifest = {"startup": {FAMILY: family}, "groups": {FAMILY: {OWN_SQL_CASE: added}}}
    group = pilot_replay.group_key(_case(OWN_SQL_CASE, daemon="own"), manifest)
    merged = dict(pilot_replay.group_startup(group, FAMILY, manifest) or {})
    assert merged.get("sql") == added["sql"], (
        f"an own-daemon case's daemon does not apply the sql named after the case: {merged}"
    )
    assert merged.get("definitions") == family["definitions"], "the family definitions are dropped"
    assert merged.get("break_glass") is True, "the family break_glass key is dropped"


FIXTURE_SERVER = {
    "name": "corpus-stdio",
    "transport": "stdio",
    "command": "@python@",
    "args": ["-I", "@fixtures@/gateway/fixture_mcp_server.py"],
}
# The file that creates the table sorts after the file that fills it, so a run in sorted order
# fails where the listed order (make, then fill) applies.
STARTUP_SQL = {
    "make_marker.sql": "CREATE TABLE synthetic_startup_marker (label text);\n",
    "fill_marker.sql": "INSERT INTO synthetic_startup_marker VALUES ('applied');\n",
    "broken.sql": "SELECT label FROM synthetic_absent_table;\n",
}


def _startup_seed_dir(tmp_path: Path) -> Path:
    seed_dir = tmp_path / "seeds"
    seed_dir.mkdir(parents=True, exist_ok=True)
    for name, text in STARTUP_SQL.items():
        (seed_dir / name).write_text(text)
    return seed_dir


def _apply_family_startup(
    entry: Mapping[str, Any], tmp_path: Path, database: PostgresHubDatabase
) -> str | None:
    """Apply ``entry`` as one daemon's startup; the refusal text, or None when it applies."""
    try:
        recorder_v3_startup.apply_family_startup(
            entry,
            database=database,
            home=tmp_path / "home",
            project_root=tmp_path / "project",
            machine_id=str(uuid.uuid4()),
            seed_dir=_startup_seed_dir(tmp_path),
        )
    except StartupError as error:
        return str(error)
    return None


def _startup_markers(database: PostgresHubDatabase) -> list[str]:
    with database.transaction() as connection:
        table = connection.execute(
            "SELECT to_regclass('synthetic_startup_marker') AS name"
        ).fetchone()
        if table is None or table["name"] is None:
            return []
        rows = connection.execute("SELECT label FROM synthetic_startup_marker").fetchall()
    return [str(row["label"]) for row in rows]


def _stored_fixture_server_problems(database: PostgresHubDatabase) -> list[str]:
    """What is wrong with the stored fixture server row, as text that names no host path."""
    server = LocalMCPManager(database).get_server("corpus-stdio", project_id=GLOBAL_PROJECT_ID)
    if server is None:
        return ["the startup MCP server row is not stored as a global server"]
    problems: list[str] = []
    if server.transport != "stdio":
        problems.append(f"the stored transport is {server.transport!r}")
    if server.command != sys.executable:
        problems.append("the stored command is not the running interpreter")
    fixture = str(CONTRACTS / "gateway" / "fixture_mcp_server.py")
    if list(server.args or []) != ["-I", fixture]:
        problems.append("the stored arguments do not name the fixture server under the contracts")
    stored = [server.command or "", *(server.args or [])]
    if any("@python@" in text or "@fixtures@" in text for text in stored):
        problems.append("a placeholder is stored unresolved")
    return problems


def test_startup_mcp_server_row_is_stored_with_interpreter_and_fixture_directory_resolved(
    tmp_path: Path,
) -> None:
    entry = {"mcp_servers": [dict(FIXTURE_SERVER)]}
    declared = json.dumps(entry, sort_keys=True)
    with _migrated(tmp_path) as (database, _token):
        refusal = _apply_family_startup(entry, tmp_path, database)
        problems = _stored_fixture_server_problems(database)
    assert refusal is None, f"a startup with an MCP server row is refused: {refusal}"
    assert problems == [], f"the stored MCP server row is wrong: {problems}"
    unchanged = json.dumps(entry, sort_keys=True) == declared
    assert unchanged, "the applier wrote a resolved value back into the declared entry"


def test_startup_sql_files_run_in_listed_order_before_the_daemon_starts(tmp_path: Path) -> None:
    entry = {"sql": ["make_marker.sql", "fill_marker.sql"]}
    with _migrated(tmp_path) as (database, _token):
        refusal = _apply_family_startup(entry, tmp_path, database)
        markers = _startup_markers(database)
    assert refusal is None, f"a startup with sql files is refused: {refusal}"
    assert markers == ["applied"], f"the startup sql left the markers {markers}"


def test_a_failing_startup_sql_file_is_refused_by_its_name(tmp_path: Path) -> None:
    with _migrated(tmp_path) as (database, _token):
        refusal = _apply_family_startup({"sql": ["broken.sql"]}, tmp_path, database)
    named = refusal is not None and "broken.sql" in refusal
    assert named, f"a failing startup sql file is not refused by its name: {refusal}"


def test_group_addition_sql_applies_with_the_family_mcp_servers_and_definitions(
    tmp_path: Path,
) -> None:
    family = {
        "mcp_servers": [dict(FIXTURE_SERVER)],
        "definitions": {"rules": PROBE_DEFINITIONS["rules"]},
    }
    added = {"sql": ["make_marker.sql", "fill_marker.sql"]}
    manifest = {"startup": {FAMILY: family}, "groups": {FAMILY: {"variant": added}}}
    merged = dict(pilot_replay.group_startup(f"{FAMILY}/variant", FAMILY, manifest) or {})
    with _migrated(tmp_path) as (database, _token):
        refusal = _apply_family_startup(merged, tmp_path, database)
        markers = _startup_markers(database)
        problems = _stored_fixture_server_problems(database)
        rules = recorder_v3_startup.definition_inventory(database).get("rules")
    assert refusal is None, f"a group startup with sql is refused: {refusal}"
    assert markers == ["applied"], f"the group's startup sql left the markers {markers}"
    assert problems == [], f"the family MCP server row under the group is wrong: {problems}"
    assert rules == ["synthetic-probe-rule"], f"the group startup rules are {rules}"


def test_own_daemon_case_sql_applies_with_the_family_mcp_servers_and_definitions(
    tmp_path: Path,
) -> None:
    family = {
        "mcp_servers": [dict(FIXTURE_SERVER)],
        "definitions": {"rules": PROBE_DEFINITIONS["rules"]},
    }
    added = {"sql": ["make_marker.sql", "fill_marker.sql"]}
    manifest = {"startup": {FAMILY: family}, "groups": {FAMILY: {OWN_SQL_CASE: added}}}
    group = pilot_replay.group_key(_case(OWN_SQL_CASE, daemon="own"), manifest)
    merged = dict(pilot_replay.group_startup(group, FAMILY, manifest) or {})
    with _migrated(tmp_path) as (database, _token):
        refusal = _apply_family_startup(merged, tmp_path, database)
        markers = _startup_markers(database)
        problems = _stored_fixture_server_problems(database)
        rules = recorder_v3_startup.definition_inventory(database).get("rules")
    assert refusal is None, f"an own-daemon startup with the case's sql is refused: {refusal}"
    assert markers == ["applied"], f"the own-daemon case's startup sql left the markers {markers}"
    assert problems == [], f"the family MCP server row under the own daemon is wrong: {problems}"
    assert rules == ["synthetic-probe-rule"], f"the own-daemon startup rules are {rules}"


def test_seed_accepts_201() -> None:
    created = httpx.MockTransport(lambda _request: httpx.Response(201, json={"id": "t-1"}))
    step = {"method": "POST", "path": "/api/tasks", "credential": "operator", "body": {}}
    refusal: str | None = None
    with httpx.Client(transport=created, base_url="http://127.0.0.1:1") as client:
        try:
            send_seed_http(client, step, operator={"Authorization": "Bearer probe"})
        except RecorderError as error:
            refusal = str(error)
    assert refusal is None, f"a 201 seed answer is refused: {refusal}"


def test_as_recorded_keeps_snapshot_order() -> None:
    entry = {"table": "tasks", "key": ["id"], "columns": "all", "order": "as_recorded"}
    after = [{"id": "b", "title": "second"}, {"id": "a", "title": "first"}]
    delta = recorder_v3.table_delta([], after, entry, window=WINDOW)
    assert [row["id"] for row in delta["added"]] == ["b", "a"], "added rows are sorted by key"
    before = [{"id": "z", "title": "x"}, {"id": "y", "title": "x"}]
    removed = recorder_v3.table_delta(before, [], entry, window=WINDOW)
    assert [row["id"] for row in removed["removed"]] == ["z", "y"], "removed rows are sorted"


@pytest.mark.parametrize("name", ["monotonic", "timestamp"])
def test_pilot_lint_refuses_monotonic_and_timestamp(name: str) -> None:
    case = _case("pilot_probe_lint", normalizers={"/response/body/at": name})
    assert pilot_scan.lint_pilot_case(case), f"the lint passes a {name} normalizer"
    ranked = _case("pilot_probe_lint", normalizers={"/response/body/at": "ts_rank"})
    assert pilot_scan.lint_pilot_case(ranked) == [], "the lint refuses ts_rank"


def _run_vector(vector: Mapping[str, Any]) -> Any:
    kind = vector["kind"]
    if kind == "rows":
        return normalizers_v3.normalize_rows(
            vector["rows"],
            key=vector["key"],
            order=vector["order"],
            normalizers=vector["normalizers"],
            window=WINDOW,
        )
    if kind == "captures":
        return normalizers_v3.normalize_captures(
            vector["items"], vector["normalizers"], window=WINDOW
        )
    return normalizers_v3.normalize_document(
        vector["document"], vector["normalizers"], window=WINDOW
    )


def _vector_problem(vector: Mapping[str, Any]) -> str | None:
    """Why the vector does not hold, or None when it does."""
    try:
        result: Any = _run_vector(vector)
    except NormalizationError as error:
        result = error
    if vector["expect"] == "pass":
        return None if result == vector["normalized"] else f"{vector['id']}: {result}"
    if not isinstance(result, NormalizationError):
        return f"{vector['id']} does not fail"
    if vector["error"] not in str(result):
        return f"{vector['id']}: {result} lacks {vector['error']!r}"
    return None


def _vectors(name: str) -> list[dict[str, Any]]:
    return [vector for vector in VECTORS["vectors"] if name in json.dumps(vector["normalizers"])]


@pytest.mark.parametrize("vector", _vectors("ts_rank"), ids=lambda vector: vector["id"])
def test_ts_rank_vectors(vector: dict[str, Any]) -> None:
    assert _vector_problem(vector) is None, "a ts_rank vector does not hold"


@pytest.mark.parametrize("vector", _vectors("seq_rank"), ids=lambda vector: vector["id"])
def test_seq_rank_vectors(vector: dict[str, Any]) -> None:
    assert _vector_problem(vector) is None, "a seq_rank vector does not hold"


@pytest.mark.parametrize("vector", _vectors("alias"), ids=lambda vector: vector["id"])
def test_alias_vectors(vector: dict[str, Any]) -> None:
    assert _vector_problem(vector) is None, "an alias vector does not hold"


@pytest.mark.parametrize("vector", _vectors("seconds_text"), ids=lambda vector: vector["id"])
def test_seconds_text_vectors(vector: dict[str, Any]) -> None:
    assert _vector_problem(vector) is None, "a seconds_text vector does not hold"


PATTERN_VECTORS: dict[str, Any] = json.loads(
    (CONTRACTS / "pattern_normalizer_vectors.json").read_text()
)


@pytest.mark.parametrize("vector", PATTERN_VECTORS["vectors"], ids=lambda vector: vector["id"])
def test_pattern_normalizer_vectors(vector: dict[str, Any]) -> None:
    assert PATTERN_VECTORS["window"] == VECTORS["window"], "the two vector files differ in window"
    problem = _vector_problem(vector)
    assert problem is None, f"a pattern vector does not hold: {problem}"


def _pattern_rule_problem(rule: Mapping[str, Any]) -> str | None:
    """Why a pattern declaration from the shared rules list does not hold in the normalizer."""
    try:
        normalizers_v3.pattern_of(rule["spec"])
    except NormalizationError as error:
        if rule["expect"] == "fail" and rule["error"] in str(error):
            return None
        return f"refused with {error}"
    return None if rule["expect"] == "pass" else "admitted"


def test_a_pattern_rule_needs_its_sample_and_refuses_a_zero_width_match() -> None:
    problems = {
        rule["id"]: problem
        for rule in PATTERN_VECTORS["rules"]
        if (problem := _pattern_rule_problem(rule)) is not None
    }
    assert problems == {}, f"these pattern declarations do not hold: {problems}"


# Per kind: the ledger key, the request or invocation key and its value, and the response.
_PLACED_KINDS: dict[str, tuple[str, str, Any, Any]] = {
    "http": (
        "HTTP GET /api/auth/status",
        "request",
        {"method": "GET", "path": "/api/auth/status", "query": {}, "headers": {}, "body": None},
        {"status": 200, "headers": {}, "body": {}},
    ),
    "mcp": (
        "MCP HTTP gobby:list_tasks",
        "invocation",
        {"transport": "http", "server": "gobby", "tool": "list_tasks", "arguments": {}},
        {"jsonrpc": "2.0", "id": 2, "result": {}},
    ),
    "ws": ("WS message ping", "invocation", {"frames": ['{"type": "ping"}']}, ['{"type": "pong"}']),
    "cli": (
        "CLI gobby status",
        "invocation",
        {"argv": ["status"], "stdin": None},
        {"exit": 0, "stdout": "", "stderr": ""},
    ),
}


def _placed_case(row: Mapping[str, Any], spec: Mapping[str, Any]) -> dict[str, Any]:
    """A synthetic case of the row's kind carrying the pattern rule where the row places it."""
    ledger_key, call_key, call, response = _PLACED_KINDS[row["kind"]]
    pointer = row["pointer"]
    placed: dict[str, Any] = {}
    if row["at"] == "db_delta":
        placed["db_delta"] = [
            {
                "table": "probe_rows",
                "key": ["id"],
                "columns": ["id", pointer],
                "normalizers": {pointer: spec},
                "order": "set",
            }
        ]
    elif row["at"] == "side_effect":
        placed["side_effects"] = [
            {
                "channel": "pg_notify",
                "match": {"channels": ["probe_events"]},
                "normalizers": {pointer: spec},
            }
        ]
    else:
        placed["normalizers"] = {pointer: spec}
    return {
        "schema_version": 3,
        "name": f"{FAMILY}_place_{row['id'].lower()}",
        "kind": row["kind"],
        "family": FAMILY,
        "backend": "up",
        "credential": "operator",
        "ledger_key": ledger_key,
        call_key: call,
        "response": response,
        **placed,
        "mask": [],
    }


def test_a_pattern_rule_points_only_at_an_http_or_mcp_response(tmp_path: Path) -> None:
    rules = {rule["id"]: rule["spec"] for rule in PATTERN_VECTORS["rules"]}
    problems: dict[str, str] = {}
    for row in PATTERN_VECTORS["placements"]:
        loaded = _load(tmp_path / row["id"], [_placed_case(row, rules[row["rule"]])])
        refusal = loaded if isinstance(loaded, str) else None
        if row["expect"] == "pass" and refusal is not None:
            problems[row["id"]] = f"refused with {refusal}"
        elif row["expect"] == "fail" and (refusal is None or row["error"] not in refusal):
            problems[row["id"]] = f"refused with {refusal}" if refusal else "admitted"
    assert problems == {}, f"the loader does not hold these pattern placements: {problems}"


def test_a_case_level_pattern_rule_points_under_the_response(tmp_path: Path) -> None:
    """On an http or mcp case, a pattern rule whose pointer leaves /response is refused."""
    rules = {rule["id"]: rule["spec"] for rule in PATTERN_VECTORS["rules"]}
    outside = [
        row
        for row in PATTERN_VECTORS["placements"]
        if row["at"] == "response"
        and row["kind"] in {"http", "mcp"}
        and not row["pointer"].startswith("/response")
    ]
    assert {row["kind"] for row in outside} == {"http", "mcp"}, (
        "the placements list needs an http and an mcp row outside /response"
    )
    problems: dict[str, str] = {}
    for row in outside:
        loaded = _load(tmp_path / row["id"], [_placed_case(row, rules[row["rule"]])])
        if not isinstance(loaded, str):
            problems[row["id"]] = "admitted"
        elif row["error"] not in loaded:
            problems[row["id"]] = f"refused with {loaded}"
    assert problems == {}, f"a pattern rule outside /response is not refused: {problems}"


def test_a_pointer_that_only_shares_the_response_text_prefix_is_refused(tmp_path: Path) -> None:
    """/responsefoo and /responses are not under /response, so a pattern rule there is refused."""
    rules = {rule["id"]: rule["spec"] for rule in PATTERN_VECTORS["rules"]}
    lookalikes = [
        row
        for row in PATTERN_VECTORS["placements"]
        if row["at"] == "response"
        and row["kind"] in {"http", "mcp"}
        and row["pointer"].startswith("/response")
        and row["pointer"] != "/response"
        and not row["pointer"].startswith("/response/")
    ]
    assert {row["kind"] for row in lookalikes} == {"http", "mcp"}, (
        "the placements list needs an http and an mcp row that only shares the /response prefix"
    )
    problems: dict[str, str] = {}
    for row in lookalikes:
        loaded = _load(tmp_path / row["id"], [_placed_case(row, rules[row["rule"]])])
        if not isinstance(loaded, str):
            problems[row["id"]] = "admitted"
        elif row["error"] not in loaded:
            problems[row["id"]] = f"refused with {loaded}"
    assert problems == {}, f"a pointer sharing only the /response prefix is admitted: {problems}"


def test_tags_key_vocabulary(tmp_path: Path) -> None:
    good = [
        HEAD_TAG,
        "intent_review:ir-1",
        "known_bad_candidate:kb-1",
        "set_recorded:unordered",
        "debt:d-1",
        "scope:project",
        "observed:after_tool_raised:SecurityError",
    ]
    loaded = _load(tmp_path / "good", [_case("pilot_probe_tags", tags=good)])
    assert isinstance(loaded, list), f"the tag vocabulary is refused: {loaded}"
    refused = {
        "no head": ["debt:d-1"],
        "two heads": [HEAD_TAG, "head:" + "1" * 40],
        "short head": ["head:abc"],
        "unknown prefix": [HEAD_TAG, "colour:red"],
        "bad class": [HEAD_TAG, "observed:after_tool_raised:securityError"],
    }
    for index, (what, tags) in enumerate(refused.items()):
        result = _load(tmp_path / f"bad-{index}", [_case("pilot_probe_tags", tags=tags)])
        assert isinstance(result, str), f"{what} is accepted"


def test_agent_run_seed_is_canonical_uuid_with_reverse_link(tmp_path: Path) -> None:
    name, label, token = "pilot_probe_run", "seat", secrets.token_hex(4)
    expected = str(uuid.UUID(hex=token + uuid.uuid5(PILOT_NS, f"{name}/{label}").hex[8:]))
    run_id = recorder_v3_seeds.agent_run_id(name, label, run_token=token)
    assert run_id == expected, "the run id is not the canonical run-token UUID"
    case = {"name": name, "seed": SEEDS[2:]}
    with _migrated(tmp_path) as (database, run_token):
        seeded = recorder_v3_seeds.apply_case_seeds(
            case, database=database, run_root=tmp_path / "run", run_token=run_token
        )
        principal = seeded.principals[label]
        assert principal.run_id == str(uuid.UUID(principal.run_id or "")), "not canonical"
        with database.transaction() as connection:
            row = connection.execute(
                "SELECT agent_run_id FROM sessions WHERE id = %s", (principal.session_id,)
            ).fetchone()
        assert row is not None and row["agent_run_id"] == principal.run_id, "no reverse link"
        envelope = {"run": f"@run_id:{label}@", "session": f"@session_id:{label}@"}
        resolved = recorder_v3_seeds.resolve_placeholders(envelope, seeded=seeded, case_name=name)
        assert resolved == {"run": principal.run_id, "session": principal.session_id}


def test_agent_run_principal_seed_can_leave_its_run_completed(tmp_path: Path) -> None:
    name = "pilot_probe_run_done"
    seeds = [
        {"principal": {"label": "done", "kind": "agent_run", "status": "completed", "agent": "a"}}
    ]
    with _migrated(tmp_path) as (database, run_token):
        refusal: str | None = None
        try:
            seeded = recorder_v3_seeds.apply_case_seeds(
                {"name": name, "seed": seeds},
                database=database,
                run_root=tmp_path / "run",
                run_token=run_token,
            )
        except SeedError as error:
            refusal = str(error)
            seeded = SeededCase()
        assert refusal is None, f"a completed agent-run principal is refused: {refusal}"
        principal = seeded.principals["done"]
        with database.transaction() as connection:
            run = connection.execute(
                "SELECT status FROM agent_runs WHERE id = %s", (principal.run_id,)
            ).fetchone()
            session = connection.execute(
                "SELECT status, agent_run_id FROM sessions WHERE id = %s", (principal.session_id,)
            ).fetchone()
    assert run is not None and session is not None, "the principal's run or session is absent"
    assert run["status"] not in ACTIVE_AGENT_RUN_STATUSES, (
        f"the seeded run is left {run['status']}, which the daemon counts as live"
    )
    assert session["status"] in LIVE_SESSION_STATUSES, (
        f"the session is left {session['status']}, so a refusal would be the session's"
    )
    assert session["agent_run_id"] == principal.run_id, "the run's reverse link is not kept"


# A case with no definitions, servers, histories or sql writes no row to a run database.
NO_RUN_DATABASE: Any = None


def test_break_glass_startup_ensures_the_run_home_credential_before_start(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    home, _operator = _run_home(tmp_path)
    monkeypatch.setattr(Path, "home", classmethod(_no_home))
    refusals: list[str] = []
    values: list[str] = []
    for _attempt in range(2):
        try:
            recorder_v3_startup.apply_pilot_startup(
                {"break_glass": True},
                database=NO_RUN_DATABASE,
                home=home,
                project_root=tmp_path / "project",
                machine_id=str(uuid.uuid4()),
            )
        except StartupError as error:
            refusals.append(str(error))
        path = break_glass_path(home)
        values.append(path.read_text().strip() if path.is_file() else "")
    assert refusals == [], f"the break_glass startup key is refused: {refusals}"
    made = len(values[0]) >= MIN_SECRET_CHARS
    assert made, "the run home holds no break-glass credential of the minimum length"
    kept = values[0] == values[1]
    assert kept, "a second startup replaces the run home's break-glass credential"
    registry = SecretRegistry()
    run_url = f"postgresql://127.0.0.1:1/gobby_harness_1_{secrets.token_hex(6)}"
    seed_from_run_home(registry, run_home=home, database_url=run_url)
    registered = any(
        entry.kind == "break_glass" and entry.value == values[0] for entry in registry.entries()
    )
    assert registered, "the break-glass credential is not registered before the first case"


def test_machine_bootstrap_recipe_sends_the_run_bootstrap_bearer(tmp_path: Path) -> None:
    home, operator = _run_home(tmp_path)
    context = _context(home, operator)
    refusal: str | None = None
    headers: dict[str, str] = {}
    try:
        headers = recorder_v3_credentials.credential_headers("machine:bootstrap", context=context)
    except CredentialError as error:
        refusal = str(error)
    assert refusal is None, f"the machine:bootstrap recipe refuses to build: {refusal}"
    same = headers == recorder_v3_credentials.credential_headers("operator", context=context)
    assert same, "machine:bootstrap does not send the operator recipe's bootstrap bearer"


@contextmanager
def _minting_home(tmp_path: Path) -> Iterator[tuple[RecipeContext, PostgresHubDatabase]]:
    """A run home whose bootstrap names a migrated run database holding the run machine."""
    home, operator = _run_home(tmp_path)
    with recorder_v3.open_run_database() as run:
        _apply_schema(run.url, tmp_path / "schema-home")
        (home / "bootstrap.yaml").write_text(f"api_key: {operator}\ndatabase_url: {run.url}\n")
        (home / "machine_id").write_text(E2E_MACHINE_ID)
        database = PostgresHubDatabase(run.url)
        try:
            _seed_rows(database, secrets.token_hex(32))
            yield _context(home, operator), database
        finally:
            database.close()


def _live_key_count(database: PostgresHubDatabase, plaintext: str) -> int:
    with database.transaction() as connection:
        rows = connection.execute(
            "SELECT id FROM api_keys WHERE key_hash = %s AND machine_id = %s"
            " AND revoked_at IS NULL",
            (api_key_format.hash(plaintext), E2E_MACHINE_ID),
        ).fetchall()
    return len(rows)


def test_minted_key_recipes_mint_one_live_run_key_per_label(tmp_path: Path) -> None:
    with _minting_home(tmp_path) as (context, database):
        refusal: str | None = None
        sent: dict[str, str] = {}
        try:
            for credential in ("api_key:minted", "machine:minted"):
                headers = recorder_v3_credentials.credential_headers(credential, context=context)
                sent[credential] = headers.get("Authorization", "")
        except CredentialError as error:
            refusal = str(error)
        assert refusal is None, f"a minted key recipe refuses to build: {refusal}"
        key = sent["api_key:minted"].removeprefix("Bearer ")
        twins = sent["machine:minted"] == sent["api_key:minted"] and key != context.operator
        assert twins, "machine:minted does not send the key api_key:minted minted"
        live = _live_key_count(database, key) == 1
        assert live, "the minted key is not one live key of the run machine in the run database"
    registered = any(
        entry.kind == "api_key" and entry.value == key for entry in context.registry.entries()
    )
    assert registered, "the minted key is not registered as an api_key secret"


def _rule_rows(database: PostgresHubDatabase) -> list[Any]:
    with database.transaction() as connection:
        return connection.execute("SELECT name, tags, source FROM rule_definitions").fetchall()


def test_pilot_rules_tagged_synthetic_never_default(tmp_path: Path) -> None:
    arguments = recorder_v3_startup.rule_create_arguments(
        {"name": "synthetic-probe-rule", "definition": RULE_BODY}
    )
    assert arguments.get("tags") == ["synthetic"], "a pilot rule is not tagged synthetic"
    entry = {"definitions": {"rules": [{"name": "synthetic-probe-rule", "definition": RULE_BODY}]}}
    with _migrated(tmp_path) as (database, _token):
        recorder_v3_startup.apply_pilot_startup(
            entry,
            database=database,
            home=tmp_path / "home",
            project_root=tmp_path / "project",
            machine_id=str(uuid.uuid4()),
        )
        rows = [row for row in _rule_rows(database) if row["name"] == "synthetic-probe-rule"]
        assert rows and all("synthetic" in row["tags"] for row in rows), "a rule lacks the tag"
        assert not [row for row in _rule_rows(database) if "default" in (row["tags"] or [])]


def test_startup_rule_source_and_daemon_side_calls() -> None:
    entry = {"name": "synthetic-probe-rule", "definition": RULE_BODY, "source": "custom"}
    arguments = recorder_v3_startup.rule_create_arguments(entry)
    assert arguments.get("source") == "custom", "the rule source is not passed through"
    assert (
        recorder_v3_startup.rule_create_arguments({**entry, "enabled": False}).get("enabled")
        is False
    )
    effect = {"type": "mcp_call", "server": "synthetic-unlisted", "tool": "anything"}
    definitions = {
        "rules": [{"name": "synthetic-call-rule", "definition": {**RULE_BODY, "effects": [effect]}}]
    }
    policy: dict[str, list[Any]] = {"daemon_side": []}
    assert recorder_v3_startup.check_daemon_side_calls(definitions, policy=policy), (
        "an unlisted daemon-side call passes"
    )
    listed = {
        "daemon_side": [{"kind": "mcp_call", "server": "synthetic-unlisted", "tool": "anything"}]
    }
    assert recorder_v3_startup.check_daemon_side_calls(definitions, policy=listed) == []


def _pipeline_step_calls(pipeline: str, server: str | None, tool: str) -> dict[str, Any]:
    step = {"id": "synthetic-step", "mcp": {"server": server, "tool": tool}}
    return {"pipelines": [{"name": pipeline, "definition": {"steps": [step]}}]}


def _listed_pipeline_step() -> dict[str, Any]:
    entries = pilot_policy.load_policy()["daemon_side"]
    return next(e for e in entries if e["kind"] == "pipeline_mcp_step" and "pipeline" in e)


def test_daemon_side_call_on_no_entry_is_refused() -> None:
    policy = pilot_policy.load_policy()
    listed = _listed_pipeline_step()
    unlisted = _pipeline_step_calls("synthetic-unlisted-flow", "synthetic", listed["tool"])
    assert recorder_v3_startup.check_daemon_side_calls(unlisted, policy=policy), (
        "a pipeline step on no daemon-side entry passes"
    )
    serverless = _pipeline_step_calls(listed["pipeline"], None, listed["tool"])
    assert recorder_v3_startup.check_daemon_side_calls(serverless, policy=policy), (
        "a pipeline step that names no server passes the daemon-side list"
    )


def test_daemon_side_call_differing_in_one_named_key_is_refused() -> None:
    policy = pilot_policy.load_policy()
    listed = _listed_pipeline_step()
    renamed = _pipeline_step_calls("synthetic-other-flow", listed.get("server"), listed["tool"])
    assert recorder_v3_startup.check_daemon_side_calls(renamed, policy=policy), (
        "a pipeline step under another pipeline name passes"
    )
    moved = _pipeline_step_calls(listed["pipeline"], "synthetic-other-server", listed["tool"])
    assert recorder_v3_startup.check_daemon_side_calls(moved, policy=policy), (
        "a pipeline step on another server passes the daemon-side list"
    )


def test_fail_once_key_resolves_to_case_name_at_send() -> None:
    template = {"request": {"body": {"key": "@fail_once_key@", "value": 1}}}
    text = json.dumps(template)
    seeded = SeededCase()
    names = ("pilot_probe_fail_a", "pilot_probe_fail_b")
    resolved = [
        recorder_v3_seeds.resolve_placeholders(json.loads(text), seeded=seeded, case_name=name)
        for name in names
    ]
    keys = [item["request"]["body"]["key"] for item in resolved]
    assert keys == list(names), "the fail-once key is not the case name at send time"
    assert keys[0] != keys[1]
    assert json.loads(text) == template and "@fail_once_key@" in text, "the template changed"
    assert VALUELESS == {"none", "invalid:bearer_empty"}


# A synthetic stand-in for a bundled definition name that is also a plain English word.
SCAN_WORD = "lanternfish"


def _tool_answer(tool: str, *, mentions: bool) -> dict[str, Any]:
    """A discovery answer whose brief, description and schema text mention the word or not."""
    text = f"Marks the {SCAN_WORD} step." if mentions else "Marks one step."
    if tool == "list_tools":
        return {"success": True, "tools": [{"name": "synthetic_mark", "brief": text}]}
    schema = {"type": "object", "properties": {"step": {"type": "string", "description": text}}}
    entry = {"name": "synthetic_mark", "description": text, "inputSchema": schema}
    return {"success": True, "tool": entry}


def _discovery_case(
    name: str,
    tool: str,
    *,
    text_mentions: bool = True,
    structured_mentions: bool = True,
    arguments: Mapping[str, Any] | None = None,
) -> dict[str, Any]:
    """A /mcp discovery case carrying its answer twice: as text content and as structured content."""
    text = json.dumps(_tool_answer(tool, mentions=text_mentions), indent=2)
    result = {
        "content": [{"type": "text", "text": text}],
        "isError": False,
        "structuredContent": _tool_answer(tool, mentions=structured_mentions),
    }
    return {
        "schema_version": 3,
        "name": name,
        "kind": "mcp",
        "family": FAMILY,
        "backend": "up",
        "credential": "operator",
        "ledger_key": f"MCP HTTP gobby:{tool}",
        "invocation": {
            "transport": "http",
            "server": "gobby",
            "tool": tool,
            "arguments": dict(arguments or {"server_name": "synthetic-tools"}),
        },
        "response": {"jsonrpc": "2.0", "id": 2, "result": result},
        "mask": [],
    }


def _name_scan_flags(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, cases: list[dict[str, Any]]
) -> list[str]:
    """The case names the family name scan flags, over a synthetic corpus and name list."""
    corpus = tmp_path / "v3"
    corpus.mkdir(parents=True)
    for case in cases:
        (corpus / f"{case['name']}.json").write_text(json.dumps(case, indent=2) + "\n")
    manifest = {
        "schema_version": 3,
        "cases": [f"{case['name']}.json" for case in cases],
        "families": {FAMILY: {"parity": "proxy", "origin": "python"}},
    }
    (corpus / "manifest.json").write_text(json.dumps(manifest))
    monkeypatch.setattr(pilot_family, "V3_DIR", corpus)
    monkeypatch.setattr(pilot_family, "MANIFEST_PATH", corpus / "manifest.json")
    monkeypatch.setattr(pilot_family, "bundled_definition_names", lambda: {SCAN_WORD})
    findings = pilot_family.bundled_name_findings(cases, (FAMILY,))
    names = [str(case["name"]) for case in cases]
    return [name for name in names if any(f"{name}.json" in finding for finding in findings)]


def test_discovery_text_is_exempt_from_the_name_scan_and_other_answers_are_not(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    schema = _discovery_case("pilot_probe_schema_mentions", "get_tool_schema")
    rest = _case("pilot_probe_rest_mentions", kind="mcp")
    rest.pop("request")
    rest["ledger_key"] = "MCP synthetic-tools:describe"
    rest["invocation"] = {
        "transport": "rest",
        "server": "synthetic-tools",
        "tool": "describe",
        "arguments": {},
    }
    rest["response"] = {
        "status": 200,
        "headers": {},
        "body": _tool_answer("get_tool_schema", mentions=True),
    }
    flagged = _name_scan_flags(tmp_path, monkeypatch, [schema, rest])
    assert flagged == ["pilot_probe_rest_mentions"], (
        "the exemption does not cover discovery text only"
    )


def test_discovery_exemption_blanks_the_structured_copy_too(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    structured = _discovery_case(
        "pilot_probe_structured_mentions", "get_tool_schema", text_mentions=False
    )
    flagged = _name_scan_flags(tmp_path, monkeypatch, [structured])
    assert flagged == [], "the structured copy of a discovery answer is still scanned"


def test_discovery_request_arguments_are_still_name_scanned(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    listing = _discovery_case("pilot_probe_listing_mentions", "list_tools")
    asked = _discovery_case(
        "pilot_probe_request_mentions",
        "get_tool_schema",
        arguments={"server_name": "synthetic-tools", "tool_name": SCAN_WORD},
    )
    flagged = _name_scan_flags(tmp_path, monkeypatch, [listing, asked])
    assert flagged == ["pilot_probe_request_mentions"], (
        "a discovery request's arguments are exempt from the name scan"
    )
