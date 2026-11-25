"""The A1 corpus: runtime handshakes and grants, config and secrets, and publisher starts.

Every test reads the committed corpus and the policy blocks of ``pilot_policy.json``. Each one
first requires the families or the cases it reads to exist, so none passes on an absent corpus.
"""

from __future__ import annotations

import copy
import json
from collections.abc import Iterator, Mapping
from typing import Any

from gobby.workflows.agent_models import AgentDefinitionBody
from tests.contracts import pilot_family, pilot_policy, pilot_scan, pilot_writer
from tests.contracts.recorder_v3_redact import SecretRegistry, placeholder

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
SECRET_KIND = "secret_value"
HANDSHAKE_PREFIX = "a1_runtime_handshake_"
PRINCIPAL_TABLE = "principal_bindings"
CONFINED_KIND = "deployment_token"
# Grant leaves that carry key material; each recorded value must hold a placeholder.
GRANT_SECRET_LEAVES = frozenset({"dsn", "password", "api_key", "signature"})
# A 16-hex value of the confined shape that no run produces, for the writer's refusal.
SYNTHETIC_CONFINED = "0123456789abcdef"
UNLISTED_FIELD = "synthetic_unlisted_copy"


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


def _adds_principal(case: Mapping[str, Any]) -> bool:
    return any(table == PRINCIPAL_TABLE for table, _ in pilot_family.recorded_rows(case, "added"))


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


def test_a1_bundled_name_scan() -> None:
    cases = _cases()
    assert pilot_family.bundled_definition_names(), "no bundled definition name was found"
    findings = pilot_family.bundled_name_findings(cases, FAMILIES)
    assert not findings, f"A1 files name bundled definitions: {findings}"


def test_role_issuers_match_recorded_cases() -> None:
    issuers = {
        str(name): str(role)
        for role, names in _policy()["role_issuers"].items()
        for name in names
        if str(name).startswith(PREFIX)
    }
    assert issuers, "the role_issuers block names no A1 case"
    cases = {str(c["name"]): c for c in pilot_family.family_cases(*FAMILIES)}
    absent = sorted(set(issuers) - set(cases))
    assert not absent, f"listed role issuers that are not case files: {absent}"
    issuing = sorted(name for name, case in cases.items() if _adds_principal(case))
    assert issuing == sorted(issuers), (
        f"A1 cases that add a principal binding: {issuing}; listed: {sorted(issuers)}"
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
        grant = _pointer(response, "/body/grant")
        for leaf, value in _leaves(grant):
            if leaf in GRANT_SECRET_LEAVES and not (
                isinstance(value, str) and "@redacted:" in value
            ):
                wrong.append(f"{name}: grant leaf {leaf} holds no placeholder")
    assert not wrong, f"handshake answers that are not redacted: {wrong}"
    hits = pilot_scan.scan_dirs(pilot_family.family_files(cases, ("a1_runtime",)))
    assert not hits, f"a1_runtime files hold refused shapes: {hits}"
    registry = SecretRegistry()
    registry.confine(SYNTHETIC_CONFINED, CONFINED_KIND)
    copied = copy.deepcopy(handshakes[0])
    copied["response"]["body"][UNLISTED_FIELD] = SYNTHETIC_CONFINED
    path = pilot_family.V3_DIR / f"{handshakes[0]['name']}.json"
    refusals = pilot_writer.refusals(path, copied, registry=registry)
    assert refusals, "the writer accepts a confined value copied into an unlisted field"


def test_sentinel_secret_create_template_holds_placeholder() -> None:
    cases = {str(c["name"]): c for c in _cases("a1_config")}
    assert SECRET_CASE in cases, f"the case {SECRET_CASE} is not recorded"
    template = pilot_family.V3_DIR / "templates" / f"{SECRET_CASE}.json"
    assert template.is_file(), f"the template of {SECRET_CASE} is absent"
    assert SECRET_TEMPLATE_VALUE in template.read_text(), "the template holds no secret placeholder"
    text = (pilot_family.V3_DIR / f"{SECRET_CASE}.json").read_text()
    assert placeholder(SECRET_KIND) in text, "the recorded case holds no redacted secret value"
    hits = pilot_scan.scan_dirs(pilot_family.family_files([cases[SECRET_CASE]], ("a1_config",)))
    assert not hits, f"the secret-create files hold refused shapes: {hits}"
