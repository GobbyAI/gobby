"""The cli_v1b corpus: install, init, sync, secrets, tokens, auth and ui CLI rows.

Every ledger row the V1B selector names has a recorded cli_v1b case. A group row has a ``--help``
case and a case that names an unknown subcommand. A leaf row runs (not only its ``--help``) with
a refusal case, and with a success case unless the family policy file lists its success path as
one the sandbox cannot record. ``auth key`` runs its own command when no subcommand is named, so
it runs like a leaf too. A verb that writes the hub records the row it changed, no recorded
output repeats a value the case typed on stdin, every case passes the CLI send policy and names no
bundled definition, and the family's pin module lists its case files.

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
from tests.contracts.cli_send_policy import check_cli_send

pytestmark = pytest.mark.unit

FAMILY = "cli_v1b"
PREFIX = "cli_v1b_"
PIN = ("cli_v1b", "CLI_V1B")
SELECTOR = re.compile(r"^CLI gobby (install|uninstall|init|sync|auth|secrets|tokens|ui)( |$)")
GROUP_ROWS = (
    "CLI gobby auth",
    "CLI gobby auth key",
    "CLI gobby secrets",
    "CLI gobby tokens",
    "CLI gobby ui",
)
LEAF_ROWS = (
    "CLI gobby auth credentials",
    "CLI gobby auth key list",
    "CLI gobby auth key revoke",
    "CLI gobby auth login",
    "CLI gobby init",
    "CLI gobby install",
    "CLI gobby secrets delete",
    "CLI gobby secrets get",
    "CLI gobby secrets list",
    "CLI gobby secrets rekey",
    "CLI gobby secrets set",
    "CLI gobby sync",
    "CLI gobby tokens audit",
    "CLI gobby tokens ledger",
    "CLI gobby tokens quota",
    "CLI gobby tokens stats",
    "CLI gobby ui build",
    "CLI gobby ui dev",
    "CLI gobby ui expose",
    "CLI gobby ui install-deps",
    "CLI gobby ui mcp-expose",
    "CLI gobby ui mcp-unexpose",
    "CLI gobby ui restart",
    "CLI gobby ui sign-in-link",
    "CLI gobby ui start",
    "CLI gobby ui status",
    "CLI gobby ui stop",
    "CLI gobby ui unexpose",
    "CLI gobby uninstall",
)
# Group rows whose own callback runs a command when no subcommand is named.
RUNNABLE_GROUPS = ("CLI gobby auth key",)
ROWS = tuple(sorted((*GROUP_ROWS, *LEAF_ROWS)))
SUCCESS_SUFFIX = " success path"
# The successes the sandbox cannot record, each named with its reason in the family policy file.
UNRECORDABLE = frozenset(
    {
        "CLI gobby auth key",
        "CLI gobby auth key list",
        "CLI gobby auth key revoke",
        "CLI gobby auth login",
        "CLI gobby install",
        "CLI gobby ui build",
        "CLI gobby ui dev",
        "CLI gobby ui expose",
        "CLI gobby ui install-deps",
        "CLI gobby ui mcp-expose",
        "CLI gobby ui sign-in-link",
    }
)
# Each hub writer, the table its successful run changes and the part of the delta that shows it.
# The recorder hides the wrapped key, its salt and the password hash, so those deltas show only
# that a hidden row appeared or a hidden column changed, never its value.
WRITERS = {
    "CLI gobby auth credentials": ("users", "changed"),
    "CLI gobby init": ("projects", "added"),
    "CLI gobby secrets set": ("secrets", "added"),
    "CLI gobby secrets delete": ("secrets", "removed"),
    "CLI gobby secrets rekey": ("secret_key_material", "added"),
    "CLI gobby ui mcp-unexpose": ("config_store", "changed"),
    "CLI gobby ui unexpose": ("config_store", "changed"),
}
RUN_DATABASE_URL = "postgresql://cli:cli@127.0.0.1:5432/cli_v1b_probe"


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


def _stdin(case: Mapping[str, Any]) -> str:
    invocation = case.get("invocation")
    stdin = invocation.get("stdin") if isinstance(invocation, Mapping) else None
    return stdin if isinstance(stdin, str) else ""


def _exit(case: Mapping[str, Any]) -> Any:
    response = case.get("response")
    return response.get("exit") if isinstance(response, Mapping) else None


def _output(case: Mapping[str, Any]) -> str:
    response = case.get("response")
    if not isinstance(response, Mapping):
        return ""
    return f"{response.get('stdout') or ''}\n{response.get('stderr') or ''}"


def _runs(case: Mapping[str, Any]) -> bool:
    """Whether the case runs its command rather than printing its help."""
    return "--help" not in _argv(case)


def _policy_entries() -> list[Mapping[str, Any]]:
    document = pilot_policy.load_family_policies().get(FAMILY, {})
    return [row for row in document.get("cannot_record", []) if isinstance(row, Mapping)]


def _unrecordable_successes() -> set[str]:
    """The rows whose success path the family policy file lists as one it cannot record."""
    items = [str(row.get("item")) for row in _policy_entries()]
    return {item.removesuffix(SUCCESS_SUFFIX) for item in items if item.endswith(SUCCESS_SUFFIX)}


def test_every_v1b_ledger_row_has_a_recorded_case() -> None:
    selected = sorted(key for key in pilot_family.ledger_keys() if SELECTOR.match(key))
    assert selected == list(ROWS), f"the V1B selector names {selected}, not the pinned rows"
    covered = {str(case.get("ledger_key")) for case in pilot_family.family_cases(FAMILY)}
    missing = [key for key in ROWS if key not in covered]
    assert not missing, f"V1B ledger rows without a recorded {FAMILY} case: {missing}"


def test_every_v1b_group_row_has_help_and_an_unknown_subcommand_case() -> None:
    cases = _cases()
    missing: list[str] = []
    for key in GROUP_ROWS:
        words = _words(key)
        keyed = [case for case in cases if case.get("ledger_key") == key]
        helps = [c for c in keyed if _argv(c) == [*words, "--help"] and _exit(c) == 0]
        unknown = [
            c
            for c in keyed
            if _argv(c)[: len(words)] == words and _exit(c) == 2 and "No such command" in _output(c)
        ]
        if not helps:
            missing.append(f"{key} --help")
        if not unknown:
            missing.append(f"{key} unknown subcommand")
    assert not missing, f"group rows without their help or refusal case: {missing}"


def test_every_v1b_leaf_row_runs_with_a_success_and_a_refusal_case() -> None:
    cases = _cases()
    unrecordable = _unrecordable_successes()
    assert unrecordable == UNRECORDABLE, (
        f"the family policy lists {sorted(unrecordable)}, not the pinned unrecordable rows"
    )
    missing: list[str] = []
    for key in (*LEAF_ROWS, *RUNNABLE_GROUPS):
        runs = [c for c in cases if c.get("ledger_key") == key and _runs(c)]
        outcomes = {_exit(c) == 0 for c in runs if isinstance(_exit(c), int)}
        needed = {False} if key in unrecordable else {True, False}
        if not needed <= outcomes:
            missing.append(key)
    assert not missing, f"leaf rows without a run that succeeds and one that is refused: {missing}"


def test_every_unrecordable_v1b_success_names_its_reason_and_owner() -> None:
    _cases()
    entries = _policy_entries()
    assert entries, f"the {FAMILY} family policy lists no success it cannot record"
    incomplete = [
        str(row.get("item"))
        for row in entries
        if not str(row.get("reason") or "").strip() or not str(row.get("owner") or "").strip()
    ]
    assert not incomplete, f"unrecordable successes without a reason or owner: {incomplete}"


def test_every_v1b_hub_writer_records_the_row_it_changed() -> None:
    cases = _cases()
    missing = [
        key
        for key, (table, part) in WRITERS.items()
        if not any(
            case.get("ledger_key") == key
            and _exit(case) == 0
            and any(name == table for name, _row in pilot_family.recorded_rows(case, part))
            for case in cases
        )
    ]
    assert not missing, f"hub writers without a recorded change to their table: {missing}"


def test_no_cli_v1b_output_repeats_a_value_typed_on_stdin() -> None:
    cases = _cases()
    typed = [case for case in cases if _stdin(case).strip()]
    assert typed, f"no {FAMILY} case types a value on stdin"
    echoed = [
        str(case["name"])
        for case in typed
        if any(line.strip() and line.strip() in _output(case) for line in _stdin(case).splitlines())
    ]
    assert not echoed, f"cli_v1b cases whose output repeats a value typed on stdin: {echoed}"


def test_every_cli_v1b_template_is_recorded_and_pinned() -> None:
    files = pilot_family.case_file_names(_cases())
    templates = sorted(
        path.name
        for path in (pilot_family.V3_DIR / "templates").glob(f"{PREFIX}*.json")
        if json.loads(path.read_text()).get("family") == FAMILY
    )
    assert sorted(files) == templates, "the recorded cli_v1b cases differ from the templates"
    pinned = pilot_family.pin(*PIN)
    assert pinned is not None and sorted(pinned) == sorted(files), (
        f"the {FAMILY} pin differs from its case files"
    )
    every = pilot_family.pin(None, "ALL")
    assert every is not None and set(files) <= set(every), f"{FAMILY} is not in the full pin"
    manifest = pilot_family.manifest()
    assert manifest["families"].get(FAMILY) == {"parity": "proxy", "origin": "python"}
    assert FAMILY in manifest.get("shared_families", []), f"{FAMILY} is not a shared family"
    assert pilot_family.startup(FAMILY).get("synthetic_only") is True, (
        f"the {FAMILY} startup is not synthetic-only"
    )


def test_cli_v1b_cases_pass_the_send_policy_and_name_no_bundled_definition(
    tmp_path: Path,
) -> None:
    cases = _cases()
    home, cwd = tmp_path / "home", tmp_path / "cwd"
    for directory in (home, cwd):
        directory.mkdir()
    for case in cases:
        assert case["kind"] == "cli" and str(case["name"]).startswith(PREFIX), case["name"]
        assert len(str(case["name"])) != 43, f"{case['name']} has the refused 43-character shape"
        check_cli_send(case, home=home, cwd=cwd, database_url=RUN_DATABASE_URL)
    findings = pilot_family.bundled_name_findings(cases, [FAMILY])
    assert not findings, f"cli_v1b files name bundled definitions: {findings}"
