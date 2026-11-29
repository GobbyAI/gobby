"""The A1 corpus: runtime handshakes and grants, config and secrets, and publisher starts.

Every corpus test reads the committed corpus and the policy blocks of ``pilot_policy.json``.
Each one first requires the families or the cases it reads to exist, so none passes on an
absent corpus. The test of where the role issuer block comes from reads a synthetic family
file instead.
"""

from __future__ import annotations

import ast
import copy
import json
import re
import secrets
from collections.abc import Iterator, Mapping
from pathlib import Path
from typing import Any

import pytest

import gobby
from gobby.runtime_grants.handshake import HandshakeRejection
from gobby.runtime_grants.service import GrantRejection
from gobby.servers.routes.runtime_handshake import grant_error_response
from gobby.workflows.agent_models import AgentDefinitionBody
from tests.contracts import pilot_family, pilot_policy, pilot_scan, pilot_writer
from tests.contracts.recorder_v3_case import SECRET_VALUE_BYTES
from tests.contracts.recorder_v3_credentials import INVALID_FORMS
from tests.contracts.recorder_v3_isolation import presents_grant, role_issuer_block
from tests.contracts.recorder_v3_redact import (
    SecretRegistry,
    capture_response_secrets,
    dsn_password,
    placeholder,
)

FAMILIES = ("a1_runtime", "a1_config", "a1_publisher")
SHARED = ("a1_runtime", "a1_config")
PREFIX = "a1_"
RUNTIME_AGENTS = {"default", "synthetic-caller", "synthetic-activator"}
LANDED_CONFIG_CASE = "config_values_patch"
SEQ_RANK = "seq_rank"
REFUSED_RANK = "monotonic"
GLOBAL_CONFIG_STATE = "global config store and config revision"
PUBLISHER_STATE = "publisher start state"
SECRET_CASE = "a1_config_secret_create_ok"
SECRET_TEMPLATE_VALUE = "@secret_value@"
# A hex run at least as long as the run-generated secret value: the value or a copy holding it.
RUN_SECRET_SHAPE = re.compile(rf"[0-9a-f]{{{2 * SECRET_VALUE_BYTES},}}")
HANDSHAKE_PREFIX = "a1_runtime_handshake_"
# A backend case is named <prefix>backend_<rest>, and its front-door twin <prefix><rest>.
BACKEND_MARKER = "backend_"
PRINCIPAL_TABLE = "principal_bindings"
# The owner kind of the principal the recorder's own grant mint issues: its operator handshake
# is an interactive principal.
GRANT_MINT_OWNER_KIND = "interactive"
CONFINED_KIND = "deployment_token"
# The handshake answer's grant secrets: each recorded value is exactly one placeholder, and
# for the capability DSN its password component is.
SIGNATURE_POINTER = "/body/grant/signature"
CHECKSUM_POINTER = "/body/grant/payload_checksum"
DSN_POINTER = "/body/grant/capabilities/postgres/dsn"
FALKOR_PASSWORD_POINTER = "/body/grant/capabilities/falkordb/password"
QDRANT_KEY_POINTER = "/body/grant/capabilities/qdrant/api_key"
GRANT_SECRET_POINTERS = (
    SIGNATURE_POINTER,
    CHECKSUM_POINTER,
    FALKOR_PASSWORD_POINTER,
    QDRANT_KEY_POINTER,
)
# Leaves that carry key material: no route returns them today, and any answer that holds one
# must hold a placeholder there.
KEY_MATERIAL_LEAVES = frozenset(
    {"managed_api_token", "managed_signing_key", "grant_signing_secret"}
)
PLACEHOLDER_SHAPE = re.compile(r"@redacted:[a-z0-9_]+@")
# A raw dot-separated component left beside a placeholder: a partly redacted compound token.
COMPONENT_RESIDUE = re.compile(
    r"[A-Za-z0-9_-]{8,}\.@redacted:[a-z0-9_]+@|@redacted:[a-z0-9_]+@\.[A-Za-z0-9_-]{8,}"
)
# A 16-hex value of the confined shape that no run produces, for the writer's refusal.
SYNTHETIC_CONFINED = "0123456789abcdef"
UNLISTED_FIELD = "synthetic_unlisted_copy"
SOURCE_ROOT = Path(gobby.__file__).resolve().parent
# The grant_error_response codes no a1_runtime case can record, each with its reason.
UNRECORDABLE_GRANT_CODES = {
    "signing_key_unavailable": (
        "The challenge route answers its own 503 when managed_signing_key() is None "
        "(src/gobby/servers/routes/runtime_handshake.py) before challenge_proof can raise the "
        "code, and read_managed_signing_key creates the key when it is absent "
        "(src/gobby/utils/local_token.py). The maintenance.py raise is in the maintenance "
        "launch factory, not on a route."
    ),
    "wrong_capability": (
        "The only route that answers a GrantRejection, GET /api/runtime/config, calls "
        "present() with required=None (src/gobby/servers/routes/runtime_config.py), so the "
        "capability check never runs there."
    ),
}
RUNTIME_FAMILY = "a1_runtime"
# A cannot_record row of the runtime family file that names a grant_error_response code carries
# the code under this key; a row without it names no code.
GRANT_CODE_KEY = "grant_error_code"
# The grant_error_response codes no route can answer.
UNREACHABLE_GRANT_CODES = ("signing_key_unavailable", "wrong_capability")
# A maintenance-principal handshake that succeeds. The handshake refuses every maintenance
# token, so only the refusal can be observed.
MAINTENANCE_HANDSHAKE_CASE = "a1_runtime_handshake_maintenance_ok"
# The symbol that refuses the issue; the row's reason has to name it.
MAINTENANCE_REFUSER = "issue_maintenance_principal"
# A reason that explains a code names the source file that makes the code unreachable.
SOURCE_PREFIX = "src/gobby/"


def _cases(*families: str) -> list[dict[str, Any]]:
    cases = pilot_family.family_cases(*(families or FAMILIES))
    assert cases, f"the {', '.join(families or FAMILIES)} corpus has no recorded case"
    return cases


def _policy() -> dict[str, Any]:
    return pilot_policy.load_policy()


def _state_row(state: str) -> Mapping[str, Any]:
    rows: list[Mapping[str, Any]] = [
        row for row in _policy()["global_state"] if row.get("state") == state
    ]
    assert len(rows) == 1, f"the global_state block holds {len(rows)} rows for {state}"
    return rows[0]


def _route_known(policy: Mapping[str, Any], method: str, path: str) -> bool:
    return any(
        pair.get("method") in (method, "*") and pilot_policy.route_matches(pair["route"], path)
        for pairs in policy.get("routes", {}).values()
        for pair in pairs
    )


def _known_tools(policy: Mapping[str, Any]) -> set[tuple[str, str]]:
    return {
        (str(item["server"]), str(item["tool"]))
        for entries in policy.get("tools", {}).values()
        for item in entries
    }


def _normalizer_names(node: Any) -> Iterator[str]:
    if isinstance(node, Mapping):
        for key, value in node.items():
            if key == "normalizers" and isinstance(value, Mapping):
                for spec in value.values():
                    name = spec.get("name") if isinstance(spec, Mapping) else spec
                    if isinstance(name, str):
                        yield name
            else:
                yield from _normalizer_names(value)
    elif isinstance(node, list):
        for value in node:
            yield from _normalizer_names(value)


def _pointer(document: Any, pointer: str) -> Any:
    node = document
    for part in pointer.strip("/").split("/"):
        if not isinstance(node, Mapping) or part not in node:
            return None
        node = node[part]
    return node


def _leaves(node: Any, key: str = "") -> Iterator[tuple[str, Any]]:
    if isinstance(node, Mapping):
        for child, value in node.items():
            yield from _leaves(value, str(child))
    elif isinstance(node, list):
        for value in node:
            yield from _leaves(value, key)
    else:
        yield key, node


def _is_principal_table(table: Any) -> bool:
    return str(table).rpartition(".")[2] == PRINCIPAL_TABLE


def _selects_principal(case: Mapping[str, Any]) -> bool:
    return any(
        isinstance(entry, Mapping) and _is_principal_table(entry.get("table"))
        for entry in case.get("db_delta", []) or []
    )


def _added_principals(case: Mapping[str, Any]) -> list[Mapping[str, Any]]:
    return [
        row
        for table, row in pilot_family.recorded_rows(case, "added")
        if _is_principal_table(table)
    ]


def _adds_principal(case: Mapping[str, Any]) -> bool:
    return bool(_added_principals(case))


def _issues_grant_mint_role(case: Mapping[str, Any]) -> bool:
    """Whether a case presents a grant and every principal it adds is of the grant mint's kind.

    The recorded role name is an alias, so the role is read from the row's owner kind.
    """
    rows = _added_principals(case)
    return (
        presents_grant(case)
        and bool(rows)
        and all(row.get("owner_kind") == GRANT_MINT_OWNER_KIND for row in rows)
    )


def _is_placeholder(value: Any) -> bool:
    return isinstance(value, str) and PLACEHOLDER_SHAPE.fullmatch(value) is not None


def _carries_secret(value: Any) -> bool:
    """An absent, null or empty field carries no secret, so it needs no placeholder."""
    return value is not None and value != ""


def _grant_secret_problems(response: Any) -> list[str]:
    """Each handshake grant secret that is not exactly one placeholder, by pointer or leaf."""
    problems = [
        f"{pointer} is not exactly one placeholder"
        for pointer in GRANT_SECRET_POINTERS
        if _carries_secret(value := _pointer(response, pointer)) and not _is_placeholder(value)
    ]
    dsn = _pointer(response, DSN_POINTER)
    # The daemon writes the capability DSN in libpq keyword form, so the password is read by the
    # harness's own DSN parser, which also reads the URL form.
    if _carries_secret(dsn) and not _is_placeholder(dsn_password(dsn)):
        problems.append(f"{DSN_POINTER} holds no placeholder as its password component")
    problems.extend(
        f"the leaf {leaf} is not exactly one placeholder"
        for leaf, value in _leaves(response)
        if leaf in KEY_MATERIAL_LEAVES and _carries_secret(value) and not _is_placeholder(value)
    )
    return problems


def _synthetic_handshake_leaks(route: str, fields: list[Mapping[str, Any]]) -> list[str]:
    """Labels of synthetic grant secrets that survive capture by the declared fields and redaction.

    The answer carries a 64-hex signature and checksum, a DSN password, a FalkorDB password and a
    compound Qdrant key, each at its grant field and again in an unlisted echo field, so only a
    registered value (or component) is replaced there. A failure names labels, never values.
    """
    components = [secrets.token_hex(8) for _ in range(3)]
    password = secrets.token_urlsafe(24)
    values = {
        "signature": secrets.token_hex(32),
        "payload_checksum": secrets.token_hex(32),
        "dsn password": password,
        "falkordb password": secrets.token_urlsafe(24),
        "qdrant api_key": ".".join(components),
    }
    capabilities = {
        "postgres": {"mode": "direct", "dsn": f"postgresql://synthetic:{password}@127.0.0.1:1/db"},
        "falkordb": {"mode": "direct", "password": values["falkordb password"]},
        "qdrant": {"mode": "direct", "api_key": values["qdrant api_key"]},
    }
    grant = {
        "signature": values["signature"],
        "payload_checksum": values["payload_checksum"],
        "capabilities": capabilities,
    }
    echo = " ".join([*values.values(), *components])
    answer = {"status": 200, "headers": {}, "body": {"grant": grant, UNLISTED_FIELD: echo}}
    registry = SecretRegistry()
    capture_response_secrets(registry, copy.deepcopy(answer), route=route, fields=fields)
    text = json.dumps(registry.redact(answer))
    leaks = [label for label, value in values.items() if value in text]
    leaks.extend(
        f"qdrant api_key component {index}" for index, part in enumerate(components) if part in text
    )
    return leaks


def test_a1_families_in_manifest() -> None:
    manifest = pilot_family.manifest()
    for family in FAMILIES:
        declared = manifest.get("families", {}).get(family)
        assert declared == {"parity": "proxy", "origin": "python"}, (
            f"the manifest does not declare the {family} family as a python proxy family"
        )
        shared = family in manifest.get("shared_families", [])
        assert shared == (family in SHARED), f"{family} is shared: {shared}"
        cases = _cases(family)
        wrong = [c["name"] for c in cases if not str(c["name"]).startswith(f"{family}_")]
        assert not wrong, f"{family} cases outside the family prefix: {wrong}"
    entry = pilot_family.startup("a1_runtime")
    agents = {str(a["name"]): a for a in pilot_family.definitions(entry, "agents")}
    assert set(agents) == RUNTIME_AGENTS, f"the a1_runtime startup declares {sorted(agents)}"
    for agent in agents.values():
        AgentDefinitionBody.model_validate(agent["definition"])


def test_a1_global_writers_are_own_daemon() -> None:
    writers = [
        str(n) for n in _state_row(GLOBAL_CONFIG_STATE)["cases"] if str(n).startswith(PREFIX)
    ]
    assert writers, "the global config row names no A1 writer"
    cases = {str(c["name"]): c for c in pilot_family.family_cases(*FAMILIES)}
    absent = sorted(set(writers) - set(cases))
    assert not absent, f"global config writers that are not case files: {absent}"
    shared = [name for name in writers if cases[name].get("daemon") != "own"]
    assert not shared, f"global config writers on a shared daemon: {shared}"
    own = sorted(
        name
        for name, case in cases.items()
        if case.get("family") == "a1_config" and case.get("daemon") == "own"
    )
    assert own == sorted(writers), f"a1_config cases on their own daemon: {own}"
    publishers = [c for c in cases.values() if c.get("family") == "a1_publisher"]
    assert publishers, "the a1_publisher family has no case"
    assert "a1_publisher" not in pilot_family.manifest().get("shared_families", []), (
        "publisher starts share a daemon"
    )


def test_config_values_patch_uses_seq_rank() -> None:
    case_path = pilot_family.V3_DIR / f"{LANDED_CONFIG_CASE}.json"
    template_path = pilot_family.V3_DIR / "templates" / f"{LANDED_CONFIG_CASE}.json"
    for path in (case_path, template_path):
        names = list(_normalizer_names(json.loads(path.read_text())))
        assert REFUSED_RANK not in names, f"{path.name} still ranks with {REFUSED_RANK}"
        assert SEQ_RANK in names, f"{path.name} does not rank with {SEQ_RANK}"


def test_a1_cases_pass_send_policy() -> None:
    policy = _policy()
    tools = _known_tools(policy)
    activation = [(p["method"], p["route"]) for p in policy["routes"]["activation"]]
    refused: list[str] = []
    for case in _cases():
        name = str(case["name"])
        steps = [
            s["http"] for s in case.get("seed", []) or [] if isinstance(s, Mapping) and "http" in s
        ]
        if isinstance(case.get("request"), Mapping):
            steps.append(case["request"])
        for step in steps:
            method, path = str(step.get("method")), str(step.get("path"))
            if not _route_known(policy, method, path):
                refused.append(f"{name}: {method} {path}")
            if any(m == method and pilot_policy.route_matches(r, path) for m, r in activation):
                refused.append(f"{name}: an activation route")
        invocation = case.get("invocation")
        if case.get("kind") == "mcp" and isinstance(invocation, Mapping):
            tool = (str(invocation.get("server")), str(invocation.get("tool")))
            if tool not in tools:
                refused.append(f"{name}: {tool[0]}:{tool[1]}")
    assert not refused, f"A1 cases the send policy refuses: {refused}"


def test_a1_cases_pinned() -> None:
    files = pilot_family.case_file_names(_cases())
    pinned = pilot_family.pin("a1", "A1")
    assert pinned is not None, "the A1 pin module is absent"
    assert sorted(pinned) == sorted(files), "the A1 pin differs from its case files"
    every = pilot_family.pin(None, "ALL")
    assert every is not None and set(files) <= set(every), "A1 cases are not in the full pin"


def test_a1_backend_cases_have_named_front_door_twins() -> None:
    cases = {str(case["name"]): case for case in _cases("a1_runtime")}
    backend = [name for name, case in cases.items() if case.get("target") == "backend"]
    assert backend, "the a1_runtime family has no backend case"
    wrong: list[str] = []
    for name in backend:
        prefix, marker, rest = name.partition(BACKEND_MARKER)
        twin = cases.get(prefix + rest) if marker and rest else None
        if twin is None or twin.get("target", "front_door") == "backend":
            wrong.append(f"{name}: no front-door twin named {prefix + rest}")
        elif (twin.get("request"), twin.get("ledger_key"), twin.get("credential")) != (
            cases[name].get("request"),
            cases[name].get("ledger_key"),
            cases[name].get("credential"),
        ):
            wrong.append(f"{name}: its twin sends another request")
    assert not wrong, f"backend cases without a named front-door twin: {wrong}"


def test_a1_bundled_name_scan() -> None:
    cases = _cases()
    assert pilot_family.bundled_definition_names(), "no bundled definition name was found"
    findings = pilot_family.bundled_name_findings(cases, FAMILIES)
    assert not findings, f"A1 files name bundled definitions: {findings}"


def _role_issuers() -> Mapping[str, list[str]]:
    """The role issuer block the recorded cases are checked against: the pilot block united
    with every family file's block, as the recorder reads it."""
    return role_issuer_block()


def test_role_issuer_block_unites_the_pilot_and_family_blocks(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    directory = tmp_path / "family_policy"
    directory.mkdir()
    family, role, issuer = "synthetic_alpha", "synthetic_role_", "synthetic_alpha_mint_ok"
    document = {
        "family": family,
        "cannot_record": [],
        "admits": [],
        "role_issuers": {role: [issuer]},
    }
    (directory / f"{family}.json").write_text(json.dumps(document))
    monkeypatch.setattr(pilot_policy, "FAMILY_POLICY_DIR", directory)
    block = _role_issuers()
    assert issuer in block.get(role, []), (
        f"the role issuer block holds no family file's issuer: classes {sorted(block)}"
    )
    pilot = _policy()["role_issuers"]
    missing = sorted(
        n for prefix, names in pilot.items() for n in names if n not in block.get(prefix, [])
    )
    assert not missing, f"the role issuer block lost pilot issuers: {missing}"


def test_role_issuers_match_recorded_cases() -> None:
    issuers = {str(name): str(role) for role, names in _role_issuers().items() for name in names}
    assert any(name.startswith(PREFIX) for name in issuers), (
        "the role_issuers block names no A1 case"
    )
    _cases()
    every = pilot_family.family_cases(*pilot_family.manifest().get("families", {}))
    cases = {str(c["name"]): c for c in every}
    absent = sorted(set(issuers) - set(cases))
    assert not absent, f"listed role issuers that are not case files: {absent}"
    # A listed case whose db_delta does not select the table is checked at record time only.
    selecting = {name for name, case in cases.items() if _selects_principal(case)}
    issuing = {name for name in selecting if _adds_principal(cases[name])}
    silent = sorted((set(issuers) & selecting) - issuing)
    unlisted = sorted(n for n in issuing - set(issuers) if not _issues_grant_mint_role(cases[n]))
    assert not silent and not unlisted, (
        f"listed cases whose db_delta adds no {PRINCIPAL_TABLE} row: {silent}; "
        f"unlisted cases that add one outside the grant mint's role: {unlisted}"
    )


def _mint_principal_case(credential: str) -> dict[str, Any]:
    """A synthetic case sending ``credential`` whose db_delta adds one grant mint principal."""
    added = {"owner_kind": GRANT_MINT_OWNER_KIND}
    return {
        "name": "synthetic_mint_principal_status",
        "credential": credential,
        "db_delta": [{"table": f"synthetic.{PRINCIPAL_TABLE}", "recorded": {"added": [added]}}],
    }


def test_only_an_invalid_grant_form_case_issues_the_grant_mint_role() -> None:
    assert _issues_grant_mint_role(_mint_principal_case("grant")), (
        "a grant case that adds the mint's principal does not issue the mint's role"
    )
    issuing = {
        credential
        for credential in (f"invalid:{form}" for form in INVALID_FORMS)
        if _issues_grant_mint_role(_mint_principal_case(credential))
    }
    assert issuing == pilot_policy.INVALID_GRANT_FORMS, (
        "the invalid forms whose mint principal counts as the grant mint's role are "
        f"{sorted(issuing)}, not exactly the invalid grant forms"
    )


def test_a1_global_state_cases_scoped_or_isolated() -> None:
    for family in FAMILIES:
        problems = pilot_scan.check_global_state(family, cases=_cases(family))
        assert not problems, f"{family} cases touching global state: {problems}"


def test_sentinel_handshake_grant_redacted() -> None:
    cases = _cases("a1_runtime")
    handshakes = [
        c
        for c in cases
        if str(c["name"]).startswith(HANDSHAKE_PREFIX) and pilot_family.succeeded(c)
    ]
    assert handshakes, "no a1_runtime case records an admitted handshake"
    places = [
        str(place)
        for field in _policy()["CONFINED_FIELDS"]
        if field.get("kind") == CONFINED_KIND
        for place in field.get("places", [])
    ]
    assert places, "the confined deployment token has no listed place"
    confined = placeholder(CONFINED_KIND)
    wrong: list[str] = []
    for case in handshakes:
        name = str(case["name"])
        response = case.get("response")
        for place in places:
            if _pointer(response, place) != confined:
                wrong.append(f"{name}: {place} is not the placeholder")
        wrong.extend(f"{name}: {problem}" for problem in _grant_secret_problems(response))
        if COMPONENT_RESIDUE.search(json.dumps(case)):
            wrong.append(f"{name}: a raw dot-separated component stands beside a placeholder")
    assert not wrong, f"handshake answers that are not redacted: {wrong}"
    request = handshakes[0]["request"]
    route = f"{request['method']} {request['path']}"
    leaks = _synthetic_handshake_leaks(route, list(_policy()["RESPONSE_SECRET_FIELDS"]))
    assert not leaks, f"RESPONSE_SECRET_FIELDS leaves these {route} grant secrets raw: {leaks}"
    hits = pilot_scan.scan_dirs(pilot_family.family_files(cases, ("a1_runtime",)))
    assert not hits, f"a1_runtime files hold refused shapes: {hits}"
    registry = SecretRegistry()
    registry.confine(SYNTHETIC_CONFINED, CONFINED_KIND)
    copied = copy.deepcopy(handshakes[0])
    copied["response"]["body"][UNLISTED_FIELD] = SYNTHETIC_CONFINED
    path = pilot_family.V3_DIR / f"{handshakes[0]['name']}.json"
    refusals = pilot_writer.refusals(path, copied, registry=registry)
    assert refusals, "the writer accepts a confined value copied into an unlisted field"


def _run_value_files(paths: list[Path]) -> list[str]:
    """Names of the files that hold a hex run of the run-generated secret value's length.

    The value is generated at send time and never stored, so its shape stands in for it. A
    failure names files, never the matched text.
    """
    return sorted(path.name for path in paths if RUN_SECRET_SHAPE.search(path.read_text()))


def test_sentinel_secret_create_template_holds_placeholder() -> None:
    cases = {str(c["name"]): c for c in _cases("a1_config")}
    assert SECRET_CASE in cases, f"the case {SECRET_CASE} is not recorded"
    template = pilot_family.V3_DIR / "templates" / f"{SECRET_CASE}.json"
    assert template.is_file(), f"the template of {SECRET_CASE} is absent"
    assert SECRET_TEMPLATE_VALUE in template.read_text(), "the template holds no secret placeholder"
    # The recorded request keeps the template placeholder: replay resolves it to send the create.
    text = (pilot_family.V3_DIR / f"{SECRET_CASE}.json").read_text()
    assert SECRET_TEMPLATE_VALUE in text, "the recorded case holds no secret placeholder"
    files = pilot_family.family_files([cases[SECRET_CASE]], ("a1_config",))
    leaking = _run_value_files(files)
    assert not leaking, f"secret-create files that hold a run-generated secret value: {leaking}"
    hits = pilot_scan.scan_dirs(files)
    assert not hits, f"the secret-create files hold refused shapes: {hits}"


def _called_name(node: ast.expr) -> str | None:
    if isinstance(node, ast.Name):
        return node.id
    if isinstance(node, ast.Attribute):
        return node.attr
    return None


def _class_code(node: ast.ClassDef) -> str | None:
    """The string a class body assigns to ``code``, if it assigns one."""
    for statement in node.body:
        targets: list[ast.expr] = []
        value: ast.expr | None = None
        if isinstance(statement, ast.Assign):
            targets, value = statement.targets, statement.value
        elif isinstance(statement, ast.AnnAssign) and statement.value is not None:
            targets, value = [statement.target], statement.value
        if any(isinstance(t, ast.Name) and t.id == "code" for t in targets):
            if isinstance(value, ast.Constant) and isinstance(value.value, str):
                return value.value
    return None


def _grant_rejection_codes(trees: Mapping[str, ast.Module]) -> dict[str, str | None]:
    """Each class of the grant rejection hierarchy in the source, with the code it carries."""
    classes = {
        node.name: node
        for tree in trees.values()
        for node in ast.walk(tree)
        if isinstance(node, ast.ClassDef)
    }
    codes: dict[str, str | None] = {GrantRejection.__name__: GrantRejection.code}
    grown = True
    while grown:
        grown = False
        for name, node in classes.items():
            parents = [p for p in (_called_name(b) for b in node.bases) if p in codes]
            if name in codes or not parents:
                continue
            codes[name] = _class_code(node) or codes[parents[0]]
            grown = True
    return codes


def _grant_error_codes() -> tuple[dict[str, list[str]], set[str], list[str]]:
    """Each code grant_error_response can answer, read from the source, with where it is raised.

    A code is answerable when the source constructs a HandshakeRejection with that literal code,
    or constructs a class of the GrantRejection hierarchy that carries it. Also returned are the
    codes the GrantRejection hierarchy carries, and, as problems, each HandshakeRejection whose
    code is not a literal, since its code cannot be read.
    """
    trees: dict[str, ast.Module] = {}
    for path in sorted(SOURCE_ROOT.rglob("*.py")):
        text = path.read_text()
        if "Rejection" in text:
            trees[str(path.relative_to(SOURCE_ROOT.parent.parent))] = ast.parse(text)
    grant_classes = _grant_rejection_codes(trees)
    codes: dict[str, list[str]] = {}
    problems: list[str] = []
    for where, tree in trees.items():
        for node in ast.walk(tree):
            if not isinstance(node, ast.Call):
                continue
            name = _called_name(node.func)
            code: str | None = None
            if name == HandshakeRejection.__name__:
                keyword = next((k.value for k in node.keywords if k.arg == "code"), None)
                if isinstance(keyword, ast.Constant) and isinstance(keyword.value, str):
                    code = keyword.value
                else:
                    problems.append(f"{where}:{node.lineno}: a code that is not a literal")
            elif name in grant_classes:
                code = grant_classes[name]
            if code is not None:
                codes.setdefault(code, []).append(f"{where}:{node.lineno}")
    carried = {code for code in grant_classes.values() if code is not None}
    return codes, carried, problems


def _unrecordable_grant_codes() -> Mapping[str, str]:
    return UNRECORDABLE_GRANT_CODES


def _answers_code(response: Any, code: str) -> bool:
    """Whether ``response`` is grant_error_response's answer for ``code``: its status and body."""
    body = response.get("body") if isinstance(response, Mapping) else None
    if not isinstance(body, Mapping) or body.get("code") != code or body.get("error") != code:
        return False
    expected = grant_error_response(HandshakeRejection(code, code=code)).status_code
    return bool(response.get("status") == expected)


def test_every_grant_error_code_is_recorded_or_cannot_record() -> None:
    codes, grant_codes, problems = _grant_error_codes()
    assert not problems, f"grant rejections whose code the source does not name: {problems}"
    assert set(codes) & grant_codes, "the source raises no GrantRejection code"
    assert set(codes) - grant_codes, "the source raises no HandshakeRejection code"
    cases = _cases("a1_runtime")
    recorded = {
        code: sorted(str(c["name"]) for c in cases if _answers_code(c.get("response"), code))
        for code in codes
    }
    unrecordable = _unrecordable_grant_codes()
    missing = {
        code: where
        for code, where in sorted(codes.items())
        if not recorded[code] and code not in unrecordable
    }
    assert not missing, (
        f"grant_error_response codes neither recorded in a1_runtime nor listed as "
        f"cannot_record: {missing}"
    )
    stale = sorted(code for code in unrecordable if code not in codes or recorded[code])
    assert not stale, (
        f"cannot_record grant codes the source never raises or a case records: {stale}"
    )
    blank = sorted(code for code, reason in unrecordable.items() if not reason.strip())
    assert not blank, f"cannot_record grant codes without a reason: {blank}"


def _runtime_rows() -> list[Mapping[str, Any]]:
    """The cannot_record rows of the runtime family file, or none when the file is absent."""
    document = pilot_policy.load_family_policies().get(RUNTIME_FAMILY, {})
    return list(document.get("cannot_record", []))


def test_a1_runtime_family_policy_lists_the_unreachable_maintenance_handshake() -> None:
    path = pilot_policy.FAMILY_POLICY_DIR / f"{RUNTIME_FAMILY}.json"
    assert path.is_file(), f"the {RUNTIME_FAMILY} family policy file {path} does not exist"
    rows = [row for row in _runtime_rows() if MAINTENANCE_HANDSHAKE_CASE in str(row.get("item"))]
    assert len(rows) == 1, (
        f"the {RUNTIME_FAMILY} family policy holds {len(rows)} cannot_record rows for "
        f"{MAINTENANCE_HANDSHAKE_CASE}"
    )
    assert MAINTENANCE_REFUSER in str(rows[0].get("reason")), (
        f"the {MAINTENANCE_HANDSHAKE_CASE} row's reason does not name {MAINTENANCE_REFUSER}: "
        f"{rows[0].get('reason')!r}"
    )
    assert str(rows[0].get("owner", "")).strip(), (
        f"the {MAINTENANCE_HANDSHAKE_CASE} row names no owner"
    )
    assert GRANT_CODE_KEY not in rows[0], f"the {MAINTENANCE_HANDSHAKE_CASE} row names a grant code"
    recorded = {str(case["name"]) for case in _cases(RUNTIME_FAMILY)}
    assert MAINTENANCE_HANDSHAKE_CASE not in recorded, (
        f"{MAINTENANCE_HANDSHAKE_CASE} is listed as cannot_record and is also recorded"
    )


def test_a1_runtime_family_policy_lists_the_unrecordable_grant_codes() -> None:
    listed = {
        str(row[GRANT_CODE_KEY]): str(row.get("reason", ""))
        for row in _runtime_rows()
        if GRANT_CODE_KEY in row
    }
    assert sorted(listed) == sorted(UNREACHABLE_GRANT_CODES), (
        f"the {RUNTIME_FAMILY} family policy lists the grant codes {sorted(listed)} as "
        f"cannot_record, not {sorted(UNREACHABLE_GRANT_CODES)}"
    )
    unsourced = sorted(code for code, reason in listed.items() if SOURCE_PREFIX not in reason)
    assert not unsourced, (
        f"family policy grant code rows whose reason names no source file: {unsourced}"
    )


def test_grant_code_coverage_reads_cannot_record_rows_from_the_family_policy(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    directory = tmp_path / "family_policy"
    directory.mkdir()
    code, reason = "synthetic_unreachable_code", "synthetic reason"
    rows = [
        {
            "item": "A synthetic grant code",
            "reason": reason,
            "owner": "synthetic",
            GRANT_CODE_KEY: code,
        },
        {"item": "A synthetic row naming no code", "reason": "other", "owner": "synthetic"},
    ]
    document = {"family": RUNTIME_FAMILY, "cannot_record": rows, "admits": []}
    (directory / f"{RUNTIME_FAMILY}.json").write_text(json.dumps(document))
    monkeypatch.setattr(pilot_policy, "FAMILY_POLICY_DIR", directory)
    read = dict(_unrecordable_grant_codes())
    assert read == {code: reason}, (
        f"the grant code coverage reads the cannot_record codes {sorted(read)}, not the "
        f"{RUNTIME_FAMILY} family policy's code rows"
    )
