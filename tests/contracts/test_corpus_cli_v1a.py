"""The cli_v1a corpus: daemon lifecycle, datastores, rollback and pin authority CLI rows.

Every ledger row the V1A selector names has a recorded cli_v1a case. A group row has a ``--help``
case and a case that names an unknown subcommand. A leaf row runs (not only its ``--help``) with
a refusal case, and with a success case unless the family policy file lists its success path as
one the sandbox cannot record. ``rollback pin GENERATION --until T`` dispatches to the pin
command of the group, so that form is recorded too. Every case passes the CLI send policy and
names no bundled definition, the family's pin module lists its case files, and every golden still
matches the template, seeds and startup block it was recorded from.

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

FAMILY = "cli_v1a"
PREFIX = "cli_v1a_"
PIN = ("cli_v1a", "CLI_V1A")
SELECTOR = re.compile(
    r"^CLI gobby (start|stop|restart|status|cutover|health|service|postgres|qdrant|schema"
    r"|datastores|hub-backup|pack|unpack|rollback)( |$)"
)
GROUP_ROWS = (
    "CLI gobby datastores",
    "CLI gobby hub-backup",
    "CLI gobby postgres",
    "CLI gobby qdrant",
    "CLI gobby rollback",
    "CLI gobby rollback hold",
    "CLI gobby rollback pin",
    "CLI gobby schema",
    "CLI gobby service",
)
LEAF_ROWS = (
    "CLI gobby cutover",
    "CLI gobby datastores expose",
    "CLI gobby datastores rotate-password",
    "CLI gobby health",
    "CLI gobby hub-backup restore",
    "CLI gobby pack",
    "CLI gobby postgres backup",
    "CLI gobby postgres force-revoke-run",
    "CLI gobby postgres install",
    "CLI gobby postgres repair-code-index",
    "CLI gobby postgres restore",
    "CLI gobby postgres scoped-roles",
    "CLI gobby postgres status",
    "CLI gobby qdrant install",
    "CLI gobby qdrant status",
    "CLI gobby restart",
    "CLI gobby rollback burn",
    "CLI gobby rollback hold clear",
    "CLI gobby rollback hold extend",
    "CLI gobby rollback hold set",
    "CLI gobby rollback hold status",
    "CLI gobby rollback list",
    "CLI gobby rollback pin extend",
    "CLI gobby rollback restore",
    "CLI gobby rollback unpin",
    "CLI gobby schema apply",
    "CLI gobby service disable",
    "CLI gobby service enable",
    "CLI gobby service install",
    "CLI gobby service status",
    "CLI gobby service uninstall",
    "CLI gobby start",
    "CLI gobby status",
    "CLI gobby stop",
    "CLI gobby unpack",
)
# Group rows whose own callback runs a command when no subcommand is named.
RUNNABLE_GROUPS = ("CLI gobby hub-backup", "CLI gobby rollback pin")
ROWS = tuple(sorted((*GROUP_ROWS, *LEAF_ROWS)))
SUCCESS_SUFFIX = " success path"
# The rows whose success path the family policy file lists, with its reason, as unrecordable.
UNRECORDABLE = frozenset(
    {
        "CLI gobby cutover",
        "CLI gobby datastores expose",
        "CLI gobby datastores rotate-password",
        "CLI gobby health",
        "CLI gobby hub-backup",
        "CLI gobby hub-backup restore",
        "CLI gobby postgres backup",
        "CLI gobby postgres install",
        "CLI gobby postgres restore",
        "CLI gobby qdrant install",
        "CLI gobby restart",
        "CLI gobby rollback burn",
        "CLI gobby rollback hold extend",
        "CLI gobby rollback pin",
        "CLI gobby rollback pin extend",
        "CLI gobby rollback restore",
        "CLI gobby rollback unpin",
        "CLI gobby start",
    }
)
RUN_DATABASE_URL = "postgresql://cli:cli@127.0.0.1:5432/cli_v1a_probe"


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


def _unrecordable_successes() -> set[str]:
    """The rows whose success path the family policy file lists as one it cannot record."""
    document = pilot_policy.load_family_policies().get(FAMILY, {})
    items = [str(row.get("item")) for row in document.get("cannot_record", [])]
    return {item.removesuffix(SUCCESS_SUFFIX) for item in items if item.endswith(SUCCESS_SUFFIX)}


def test_every_v1a_ledger_row_has_a_recorded_case() -> None:
    selected = sorted(key for key in pilot_family.ledger_keys() if SELECTOR.match(key))
    assert selected == list(ROWS), f"the V1A selector names {selected}, not the pinned rows"
    covered = {str(case.get("ledger_key")) for case in pilot_family.family_cases(FAMILY)}
    missing = [key for key in ROWS if key not in covered]
    assert not missing, f"V1A ledger rows without a recorded {FAMILY} case: {missing}"


def test_every_v1a_group_row_has_help_and_an_unknown_subcommand_case() -> None:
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


def test_every_v1a_leaf_row_runs_with_a_success_and_a_refusal_case() -> None:
    cases = _cases()
    unrecordable = _unrecordable_successes()
    assert unrecordable <= set(ROWS), f"the family policy names unknown rows {unrecordable}"
    missing: list[str] = []
    for key in (*LEAF_ROWS, *RUNNABLE_GROUPS):
        runs = [c for c in cases if c.get("ledger_key") == key and _runs(c)]
        outcomes = {_exit(c) == 0 for c in runs if isinstance(_exit(c), int)}
        needed = {False} if key in unrecordable else {True, False}
        if not needed <= outcomes:
            missing.append(key)
    assert not missing, f"leaf rows without a run that succeeds and one that is refused: {missing}"


def test_rollback_pin_generation_dispatch_is_recorded() -> None:
    cases = _cases()
    dispatched = [
        case
        for case in cases
        if case.get("ledger_key") == "CLI gobby rollback pin"
        and len(_argv(case)) > 2
        and _argv(case)[2] not in ("extend", "--help")
        and "--until" in _argv(case)
    ]
    assert dispatched, "no case records rollback pin GENERATION --until T"


def test_every_cli_v1a_template_is_recorded_and_pinned() -> None:
    files = pilot_family.case_file_names(_cases())
    templates = sorted(
        path.name
        for path in (pilot_family.V3_DIR / "templates").glob(f"{PREFIX}*.json")
        if json.loads(path.read_text()).get("family") == FAMILY
    )
    assert sorted(files) == templates, "the recorded cli_v1a cases differ from the templates"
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


def test_cli_v1a_cases_pass_the_send_policy_and_name_no_bundled_definition(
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
    assert not findings, f"cli_v1a files name bundled definitions: {findings}"


def test_cli_v1a_goldens_match_their_recorded_inputs() -> None:
    assert pilot_family.family_cases(FAMILY), f"{FAMILY} has no recorded cases"
    assert not (stale := stale_goldens(FAMILY)), f"{FAMILY} goldens need a re-record: {stale}"
