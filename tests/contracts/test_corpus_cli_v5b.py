"""The cli_v5b corpus: comms, mcp-proxy, projects and files CLI rows.

Every ledger row the V5B selector names has a recorded cli_v5b case. A group row has a ``--help``
case and a case that names an unknown subcommand. A leaf row runs (not only its ``--help``) with
a refusal case, and with a success case unless the family policy file lists its success path as
one the sandbox cannot record (a row still pending a ruling is not exempt). The policy lists a
row only when its every recorded run is refused, and never a success the pin requires. A run that
exits 0 while it prints a refused daemon answer counts as refused only when it carries a
known-bad tag.

The family startup is synthetic-only and declares only synthetic MCP servers, the synthetic
fixture server among them, so every mcp-proxy case that names a server or a template names one
of the family's own, and the tool listing is filtered to one of them. The comms cases name the
startup's channels, and the startup turns communications on. Each successful write records the
state it changes, and each row or channel a successful write names in its argv is named by that
case alone, because the family shares one daemon. A success that changes a server or channel the
shared daemon holds runs on a daemon of its own, so no case's answer depends on the order the
family runs in. Every machine a golden records is the one the isolated daemon runs as, which the
sandboxed CLI runs as too. Every case passes the CLI send policy and names no bundled definition,
and the family's pin module lists its case files. Every golden was recorded from the template,
seeds and startup committed at its recording head as they are now.

Each test first requires the family's recorded cases, so none passes on an absent corpus.
"""

from __future__ import annotations

import json
import re
from collections.abc import Mapping
from pathlib import Path
from typing import Any

import pytest

from tests.contracts import pilot_family, pilot_policy
from tests.contracts.cli_golden_drift import stale_goldens
from tests.contracts.cli_send_policy import check_cli_send

pytestmark = pytest.mark.unit

FAMILY = "cli_v5b"
PREFIX = "cli_v5b_"
PIN = ("cli_v5b", "CLI_V5B")
SELECTOR = re.compile(r"^CLI gobby (comms|files|mcp-proxy|projects)( |$)")
GROUP_ROWS = (
    "CLI gobby comms",
    "CLI gobby comms channels",
    "CLI gobby files",
    "CLI gobby mcp-proxy",
    "CLI gobby projects",
)
LEAF_ROWS = (
    "CLI gobby comms attach",
    "CLI gobby comms channels add",
    "CLI gobby comms channels list",
    "CLI gobby comms channels list-default",
    "CLI gobby comms channels remove",
    "CLI gobby comms send",
    "CLI gobby comms status",
    "CLI gobby files migrate",
    "CLI gobby mcp-proxy add-server",
    "CLI gobby mcp-proxy auth",
    "CLI gobby mcp-proxy call-tool",
    "CLI gobby mcp-proxy get-schema",
    "CLI gobby mcp-proxy import-server",
    "CLI gobby mcp-proxy list-servers",
    "CLI gobby mcp-proxy list-templates",
    "CLI gobby mcp-proxy list-tools",
    "CLI gobby mcp-proxy oauth-shape",
    "CLI gobby mcp-proxy recommend-tools",
    "CLI gobby mcp-proxy refresh",
    "CLI gobby mcp-proxy remove-server",
    "CLI gobby mcp-proxy search-tools",
    "CLI gobby mcp-proxy show-template",
    "CLI gobby mcp-proxy status",
    "CLI gobby projects delete",
    "CLI gobby projects list",
    "CLI gobby projects purge",
    "CLI gobby projects rebind",
    "CLI gobby projects refresh-verification",
    "CLI gobby projects rename",
    "CLI gobby projects repair",
    "CLI gobby projects show",
)
ROWS = tuple(sorted((*GROUP_ROWS, *LEAF_ROWS)))
SUCCESS_SUFFIX = " success path"
# The rows whose success path the family policy file lists, with its reason, as unrecordable.
UNRECORDABLE = frozenset({"CLI gobby mcp-proxy auth", "CLI gobby mcp-proxy recommend-tools"})
PENDING_OWNER = "pending"
FAMILY_NAME_PREFIX = "cli-v5b-"
RUN_DATABASE_URL = "postgresql://cli:cli@127.0.0.1:5432/cli_v5b_probe"
COMMS_ENABLED_KEY = "communications.enabled"
KNOWN_BAD_TAG = "known_bad_candidate:"
MACHINE_IDENTITY = pilot_family.REPO_ROOT / "tests" / "contracts" / "cli_machine_identity.json"
MACHINE_COLUMN = "machine_id"
# Rows whose success changes an MCP server or a comms channel the shared daemon holds, which the
# list and status cases read: each such success runs on a daemon of its own.
OWN_DAEMON_WRITES = (
    "CLI gobby comms channels add",
    "CLI gobby comms channels remove",
    "CLI gobby mcp-proxy add-server",
    "CLI gobby mcp-proxy import-server",
    "CLI gobby mcp-proxy remove-server",
)
# Rows whose success writes state: the db_delta table or side-effect channel each must record.
WRITE_EFFECTS = {
    "CLI gobby comms attach": ("db_delta", "comms_messages"),
    "CLI gobby comms channels add": ("db_delta", "comms_channels"),
    "CLI gobby comms channels remove": ("db_delta", "comms_channels"),
    "CLI gobby comms send": ("db_delta", "comms_messages"),
    "CLI gobby files migrate": ("side_effects", "cli_files_write"),
    "CLI gobby mcp-proxy add-server": ("db_delta", "mcp_servers"),
    "CLI gobby mcp-proxy import-server": ("db_delta", "mcp_servers"),
    "CLI gobby mcp-proxy refresh": ("db_delta", "tool_schema_hashes"),
    "CLI gobby mcp-proxy remove-server": ("db_delta", "mcp_servers"),
    "CLI gobby projects delete": ("db_delta", "projects"),
    "CLI gobby projects purge": ("db_delta", "projects"),
    "CLI gobby projects rebind": ("db_delta", "project_checkouts"),
    "CLI gobby projects rename": ("db_delta", "projects"),
}
# Rows whose success sends through the provider edge: the hosts it must record.
EDGE_WRITES = {
    "CLI gobby comms attach": ("slack.com", "upload.corpus.test"),
    "CLI gobby comms send": ("slack.com",),
}
# Rows whose success changes one named row or channel: the argv index that names it.
WRITE_TARGETS = {
    "CLI gobby comms channels add": 4,
    "CLI gobby comms channels remove": 3,
    "CLI gobby mcp-proxy add-server": 2,
    "CLI gobby mcp-proxy remove-server": 2,
    "CLI gobby projects delete": 2,
    "CLI gobby projects purge": 2,
    "CLI gobby projects rename": 2,
}
# Success paths the pin requires outright, whatever the family policy says.
REQUIRED_SUCCESSES = tuple(sorted(WRITE_EFFECTS))
# Rows whose argv names an MCP server or template at this index.
SERVER_ARGUMENTS = {
    "CLI gobby mcp-proxy add-server": 2,
    "CLI gobby mcp-proxy auth": 2,
    "CLI gobby mcp-proxy call-tool": 2,
    "CLI gobby mcp-proxy get-schema": 2,
    "CLI gobby mcp-proxy oauth-shape": 2,
    "CLI gobby mcp-proxy remove-server": 2,
    "CLI gobby mcp-proxy show-template": 2,
}
# Options whose value names an MCP server or a source project.
SERVER_OPTIONS = ("--server", "-s", "-S", "--from-project", "-p")
# Rows whose argv names a comms channel at this index.
CHANNEL_ARGUMENTS = {
    "CLI gobby comms attach": 2,
    "CLI gobby comms channels add": 4,
    "CLI gobby comms channels remove": 3,
    "CLI gobby comms send": 2,
}


def _cases() -> list[dict[str, Any]]:
    cases = pilot_family.family_cases(FAMILY)
    assert cases, f"the {FAMILY} family has no recorded case"
    return cases


def _words(key: str) -> list[str]:
    return key.removeprefix("CLI gobby ").split(" ")


def _argv(case: Mapping[str, Any]) -> list[str]:
    invocation = case.get("invocation")
    argv = invocation.get("argv") if isinstance(invocation, Mapping) else None
    return [str(arg) for arg in argv] if isinstance(argv, list) else []


def _exit(case: Mapping[str, Any]) -> Any:
    response = case.get("response")
    return response.get("exit") if isinstance(response, Mapping) else None


def _runs(case: Mapping[str, Any]) -> bool:
    """Whether the case runs its command rather than printing its help."""
    return "--help" not in _argv(case)


def _option_value(argv: list[str], names: tuple[str, ...]) -> str | None:
    for index, arg in enumerate(argv[:-1]):
        if arg in names:
            return argv[index + 1]
    return None


def _refused(case: Mapping[str, Any]) -> bool:
    """Whether the run is refused: it exits non-zero, or it is tagged as hiding a refusal."""
    tags = case.get("tags")
    hidden = isinstance(tags, list) and any(str(tag).startswith(KNOWN_BAD_TAG) for tag in tags)
    return _exit(case) != 0 or hidden


def _successes(cases: list[dict[str, Any]], key: str) -> list[dict[str, Any]]:
    return [c for c in cases if c.get("ledger_key") == key and _runs(c) and _exit(c) == 0]


def _listed_successes() -> set[str]:
    """The rows whose success path the family policy file lists as one it cannot record.

    A row whose owner is still pending a ruling is not exempt: its success case stays required.
    """
    document = pilot_policy.load_family_policies().get(FAMILY, {})
    items = [
        str(row.get("item"))
        for row in document.get("cannot_record", [])
        if not str(row.get("owner", "")).startswith(PENDING_OWNER)
    ]
    return {item.removesuffix(SUCCESS_SUFFIX) for item in items if item.endswith(SUCCESS_SUFFIX)}


def _recorded_effect(case: Mapping[str, Any], field: str, name: str) -> bool:
    entries = case.get(field)
    label = "table" if field == "db_delta" else "channel"
    return isinstance(entries, list) and any(
        isinstance(entry, Mapping) and entry.get(label) == name for entry in entries
    )


def _edge_hosts(case: Mapping[str, Any]) -> set[str]:
    effects = case.get("side_effects")
    hosts: set[str] = set()
    for effect in effects if isinstance(effects, list) else []:
        if isinstance(effect, Mapping) and effect.get("channel") == "provider_edge":
            match = effect.get("match")
            listed = match.get("hosts") if isinstance(match, Mapping) else None
            if isinstance(listed, list):
                hosts.update(str(host) for host in listed)
    return hosts


def _named(argv: list[str], index: int) -> str | None:
    return argv[index] if len(argv) > index else None


def test_every_v5b_ledger_row_has_a_recorded_case() -> None:
    selected = sorted(key for key in pilot_family.ledger_keys() if SELECTOR.match(key))
    assert selected == list(ROWS), f"the V5B selector names {selected}, not the pinned rows"
    covered = {str(case.get("ledger_key")) for case in pilot_family.family_cases(FAMILY)}
    missing = [key for key in ROWS if key not in covered]
    assert not missing, f"V5B ledger rows without a recorded {FAMILY} case: {missing}"


def test_every_v5b_group_row_has_help_and_an_unknown_subcommand_case() -> None:
    cases = _cases()
    missing: list[str] = []
    for key in GROUP_ROWS:
        words = _words(key)
        keyed = [case for case in cases if case.get("ledger_key") == key]
        helps = [c for c in keyed if _argv(c) == [*words, "--help"] and _exit(c) == 0]
        unknown = [
            c for c in keyed if _argv(c)[: len(words)] == words and _runs(c) and _exit(c) != 0
        ]
        if not helps:
            missing.append(f"{key} --help")
        if not unknown:
            missing.append(f"{key} unknown subcommand")
    assert not missing, f"group rows without their help or refusal case: {missing}"


def test_every_v5b_leaf_row_runs_with_a_success_and_a_refusal_case() -> None:
    cases = _cases()
    listed = _listed_successes()
    assert listed <= set(LEAF_ROWS), f"the family policy names unknown rows {listed - set(ROWS)}"
    missing: list[str] = []
    for key in LEAF_ROWS:
        runs = [c for c in cases if c.get("ledger_key") == key and _runs(c)]
        outcomes = {_exit(c) == 0 for c in runs if isinstance(_exit(c), int)}
        needed = {False} if key in listed else {True, False}
        if not needed <= outcomes:
            missing.append(key)
    assert not missing, f"leaf rows without a run that succeeds and one that is refused: {missing}"


def test_only_rows_whose_every_run_is_refused_are_listed_as_unrecordable() -> None:
    cases = _cases()
    listed = _listed_successes()
    required = sorted(listed & set(REQUIRED_SUCCESSES))
    assert not required, f"the {FAMILY} policy lists required success paths: {required}"
    unproven: list[str] = []
    for key in sorted(listed):
        runs = [c for c in cases if c.get("ledger_key") == key and _runs(c)]
        if not runs or not all(_refused(c) for c in runs):
            unproven.append(key)
    assert not unproven, f"listed rows without only refused runs: {unproven}"
    missing = [key for key in REQUIRED_SUCCESSES if not _successes(cases, key)]
    assert not missing, f"rows without a recorded success case: {missing}"


def test_successful_writes_record_the_state_they_change() -> None:
    cases = _cases()
    unrecorded: list[str] = []
    for key, (field, name) in WRITE_EFFECTS.items():
        for case in _successes(cases, key):
            if not _recorded_effect(case, field, name):
                unrecorded.append(f"{case['name']} needs a {field} entry for {name}")
    for key, hosts in EDGE_WRITES.items():
        for case in _successes(cases, key):
            if not set(hosts) <= _edge_hosts(case):
                unrecorded.append(f"{case['name']} needs a provider_edge capture of {hosts}")
    assert not unrecorded, f"writes whose golden misses the state they change: {unrecorded}"


def test_each_successful_write_names_a_target_no_other_case_names() -> None:
    cases = _cases()
    named: dict[str, list[str]] = {}
    for case in cases:
        if not _runs(case):
            continue
        for arg in sorted(set(_argv(case))):
            if arg.startswith(FAMILY_NAME_PREFIX):
                named.setdefault(arg, []).append(str(case["name"]))
    shared: list[str] = []
    for key, index in WRITE_TARGETS.items():
        for case in _successes(cases, key):
            target = _named(_argv(case), index) or ""
            if named.get(target) != [str(case["name"])]:
                shared.append(f"{case['name']} writes {target!r}, named by {named.get(target)}")
    assert not shared, f"writes to a target another case also names: {shared}"


def test_mcp_proxy_cases_reach_only_the_familys_synthetic_servers() -> None:
    cases = _cases()
    entry = pilot_family.startup(FAMILY)
    assert entry.get("synthetic_only") is True, f"the {FAMILY} startup is not synthetic-only"
    servers = [row for row in entry.get("mcp_servers", []) or [] if isinstance(row, Mapping)]
    foreign = [str(row.get("name")) for row in servers]
    foreign = [name for name in foreign if not name.startswith(FAMILY_NAME_PREFIX)]
    assert servers and not foreign, f"the {FAMILY} startup declares other servers: {foreign}"
    fixture = [
        row
        for row in servers
        if any(str(arg).startswith("@fixtures@/") for arg in row.get("args", []) or [])
    ]
    assert fixture, f"the {FAMILY} startup declares no synthetic fixture server"
    unscoped: list[str] = []
    for case in cases:
        key = str(case.get("ledger_key"))
        argv = _argv(case)
        if not key.startswith("CLI gobby mcp-proxy ") or not _runs(case):
            continue
        names = [_named(argv, SERVER_ARGUMENTS[key])] if key in SERVER_ARGUMENTS else []
        names.append(_option_value(argv, SERVER_OPTIONS))
        if any(name is not None and not name.startswith(FAMILY_NAME_PREFIX) for name in names):
            unscoped.append(str(case["name"]))
        if key == "CLI gobby mcp-proxy list-tools" and _exit(case) == 0 and names[-1] is None:
            unscoped.append(f"{case['name']} lists every server's tools")
    assert not unscoped, f"mcp-proxy cases that may reach a server not of the family: {unscoped}"


def test_comms_cases_name_the_familys_channels() -> None:
    cases = _cases()
    entry = pilot_family.startup(FAMILY)
    config = entry.get("config", {}) or {}
    assert config.get(COMMS_ENABLED_KEY) is True, f"the {FAMILY} startup leaves comms off"
    declared = {str(row.get("name")) for row in entry.get("channels", []) or []}
    assert declared, f"the {FAMILY} startup declares no channel"
    stray: list[str] = []
    for case in cases:
        key = str(case.get("ledger_key"))
        if key not in CHANNEL_ARGUMENTS or not _runs(case):
            continue
        channel = _named(_argv(case), CHANNEL_ARGUMENTS[key])
        if channel is None or not channel.startswith(FAMILY_NAME_PREFIX):
            stray.append(str(case["name"]))
        elif key != "CLI gobby comms channels add" and _exit(case) == 0 and channel not in declared:
            stray.append(f"{case['name']} succeeds on an undeclared channel {channel}")
    assert not stray, f"comms cases that name a channel not of the family: {stray}"


def test_every_cli_v5b_template_is_recorded_and_pinned() -> None:
    files = pilot_family.case_file_names(_cases())
    templates = sorted(
        path.name
        for path in (pilot_family.V3_DIR / "templates").glob(f"{PREFIX}*.json")
        if json.loads(path.read_text()).get("family") == FAMILY
    )
    assert sorted(files) == templates, "the recorded cli_v5b cases differ from the templates"
    pinned = pilot_family.pin(*PIN)
    assert pinned is not None and sorted(pinned) == sorted(files), (
        f"the {FAMILY} pin differs from its case files"
    )
    every = pilot_family.pin(None, "ALL")
    assert every is not None and set(files) <= set(every), f"{FAMILY} is not in the full pin"
    manifest = pilot_family.manifest()
    assert manifest["families"].get(FAMILY) == {"parity": "proxy", "origin": "python"}
    assert FAMILY in manifest.get("shared_families", []), f"{FAMILY} is not a shared family"


def test_cli_v5b_cases_pass_the_send_policy_and_name_no_bundled_definition(
    tmp_path: Path,
) -> None:
    cases = _cases()
    home, cwd = tmp_path / "home", tmp_path / "cwd"
    for directory in (home, cwd):
        directory.mkdir()
    for case in cases:
        assert case["kind"] == "cli" and str(case["name"]).startswith(PREFIX), case["name"]
        check_cli_send(case, home=home, cwd=cwd, database_url=RUN_DATABASE_URL)
    findings = pilot_family.bundled_name_findings(cases, [FAMILY])
    assert not findings, f"cli_v5b files name bundled definitions: {findings}"


def _machine_values(node: Any) -> list[str]:
    """Every value a ``machine_id`` key holds anywhere under ``node``."""
    if isinstance(node, Mapping):
        found = [str(node[MACHINE_COLUMN])] if MACHINE_COLUMN in node else []
        return found + [value for child in node.values() for value in _machine_values(child)]
    if isinstance(node, list):
        return [value for child in node for value in _machine_values(child)]
    return []


def test_writes_to_state_the_shared_daemon_holds_run_on_a_daemon_of_their_own() -> None:
    cases = _cases()
    shared = [
        str(case["name"])
        for key in OWN_DAEMON_WRITES
        for case in _successes(cases, key)
        if case.get("daemon") != "own"
    ]
    assert not shared, f"server and channel writes on the shared daemon: {shared}"


def test_every_recorded_machine_is_the_isolated_daemons_machine() -> None:
    machine = json.loads(MACHINE_IDENTITY.read_text(encoding="utf-8"))[MACHINE_COLUMN]
    rebinds = _successes(_cases(), "CLI gobby projects rebind")
    assert rebinds, "no projects rebind success is recorded"
    recorded = {str(case["name"]): _machine_values(case.get("db_delta")) for case in _cases()}
    assert all(recorded[str(case["name"])] for case in rebinds), "a rebind records no machine"
    foreign = {name: values for name, values in recorded.items() if set(values) - {machine}}
    assert not foreign, f"goldens that record a machine other than {machine}: {foreign}"


def test_every_cli_v5b_golden_is_recorded_from_its_current_inputs() -> None:
    _cases()
    stale = stale_goldens(FAMILY)
    assert not stale, f"{len(stale)} {FAMILY} goldens to re-record: {stale}"
