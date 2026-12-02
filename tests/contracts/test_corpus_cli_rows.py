"""Every operator CLI ledger row has a golden in the cli family of the verb chunk that owns it.

The port map gives each verb chunk ledger selectors. A chunk whose ``cli_<chunk>`` family is in
the v3 manifest owns the CLI rows its selectors match; together those chunks own every
``CLI gobby`` ledger row but the MCP server command, which its own chunk records. Each owned row
has a recorded case in its owner's family and in no other cli family. A leaf row also has a
success golden: a run of the verb that exits 0, or one tagged as a known-bad candidate that
records the Python flaw on that path. Otherwise the family policy file lists the row's success
path as one the sandbox cannot record, with its reason and an owner.

Each family's deferred successes are declared by its family pin test module,
``tests/contracts/test_corpus_cli_<chunk>.py``, as ``DEFERRED_ROWS`` (``<row> success path``
items) or ``UNRECORDABLE`` (row keys). The ``v3_pins`` modules carry only the case file list the
recorder's ``--pins`` rewrites, so they cannot hold it. Every cli family declares one, an empty
set included, and it equals the family policy file's ``cannot_record`` list.

This pin spans the port map and every cli family, so it sits beside the family pin modules
rather than in ``test_corpus_cli.py``, which holds the loader rules of a single cli case.

Each test first requires the recorded cases, so none passes on an absent corpus.
"""

from __future__ import annotations

import importlib
import json
import re
from collections import defaultdict
from collections.abc import Mapping
from typing import Any

import pytest

from tests.contracts import pilot_family, pilot_policy

pytestmark = pytest.mark.unit

MAP_PATH = pilot_family.REPO_ROOT / "docs" / "port" / "map-v2.json"
KEY_PREFIX = "CLI gobby "
FAMILY_PREFIX = "cli_"
OPERATOR_ROW_COUNT = 342
# Recorded by the chunk that ports the MCP server, not by a CLI verb chunk.
OTHER_OWNER_ROWS = frozenset({"CLI gobby mcp-server"})
SUCCESS_SUFFIX = " success path"
HELP_FLAG = "--help"
KNOWN_BAD_PREFIX = "known_bad_candidate:"
PENDING_OWNER = "pending"
TEST_MODULE = "tests.contracts.test_corpus_{family}"


def _cli_families() -> dict[str, list[re.Pattern[str]]]:
    """The ledger selectors of each map chunk whose cli family the manifest declares."""
    declared = set(pilot_family.manifest().get("families", {}))
    chunks = json.loads(MAP_PATH.read_text(encoding="utf-8"))["chunks"]
    families: dict[str, list[re.Pattern[str]]] = {}
    for chunk in chunks:
        family = f"{FAMILY_PREFIX}{str(chunk.get('id', '')).lower()}"
        if family in declared and chunk.get("ledger_selectors"):
            families[family] = [re.compile(text) for text in chunk["ledger_selectors"]]
    return families


def _owners() -> dict[str, str]:
    """Each operator CLI ledger row and the cli family whose chunk selectors match it."""
    families = _cli_families()
    matches: dict[str, list[str]] = defaultdict(list)
    for key in pilot_family.ledger_keys():
        for family, selectors in families.items():
            if any(selector.search(key) for selector in selectors):
                matches[key].append(family)
    shared = sorted(f"{key}: {found}" for key, found in matches.items() if len(found) > 1)
    assert not shared, f"operator CLI rows that more than one cli family owns: {shared}"
    return {key: found[0] for key, found in matches.items()}


def _cases_by_family() -> dict[str, list[dict[str, Any]]]:
    families = sorted(_cli_families())
    assert families, "the manifest declares no cli family that a map chunk owns"
    by_family: dict[str, list[dict[str, Any]]] = defaultdict(list)
    for case in pilot_family.family_cases(*families):
        by_family[str(case["family"])].append(case)
    empty = [family for family in families if not by_family.get(family)]
    assert not empty, f"cli families with no recorded case: {empty}"
    return by_family


def _cannot_record(family: str) -> list[Mapping[str, Any]]:
    document = pilot_policy.load_family_policies().get(family, {})
    return [row for row in document.get("cannot_record", []) if isinstance(row, Mapping)]


def _argv(case: Mapping[str, Any]) -> list[str]:
    invocation = case.get("invocation")
    argv = invocation.get("argv") if isinstance(invocation, Mapping) else None
    return [str(arg) for arg in argv] if isinstance(argv, list) else []


def _exit(case: Mapping[str, Any]) -> Any:
    response = case.get("response")
    return response.get("exit") if isinstance(response, Mapping) else None


def _is_success_golden(case: Mapping[str, Any]) -> bool:
    """A run of the verb that exits 0, or one recorded on a known-bad success path."""
    if HELP_FLAG in _argv(case):
        return False
    tags = case.get("tags")
    known_bad = isinstance(tags, list) and any(
        str(tag).startswith(KNOWN_BAD_PREFIX) for tag in tags
    )
    return _exit(case) == 0 or known_bad


def _declared_deferrals(family: str) -> frozenset[str] | None:
    """The deferred successes a family pin test module declares, or None when it declares none."""
    module = importlib.import_module(TEST_MODULE.format(family=family))
    deferred = getattr(module, "DEFERRED_ROWS", None)
    if deferred is not None:
        return frozenset(str(item) for item in deferred)
    rows = getattr(module, "UNRECORDABLE", None)
    if rows is not None:
        return frozenset(f"{row}{SUCCESS_SUFFIX}" for row in rows)
    return None


def test_the_cli_verb_chunks_own_every_operator_cli_row() -> None:
    _cases_by_family()
    cli_keys = {key for key in pilot_family.ledger_keys() if key.startswith(KEY_PREFIX)}
    owners = _owners()
    assert len(owners) == OPERATOR_ROW_COUNT, (
        f"the cli verb chunks own {len(owners)} operator CLI rows, not {OPERATOR_ROW_COUNT}"
    )
    unowned = sorted(cli_keys - owners.keys() - OTHER_OWNER_ROWS)
    assert not unowned, f"CLI ledger rows no cli verb chunk owns: {unowned}"
    claimed = sorted(OTHER_OWNER_ROWS & owners.keys())
    assert not claimed, f"rows another chunk records are claimed by a cli family: {claimed}"


def test_every_operator_cli_row_has_a_golden_in_its_owners_family_only() -> None:
    by_family = _cases_by_family()
    owners = _owners()
    recorded: dict[str, set[str]] = defaultdict(set)
    for family, cases in by_family.items():
        for case in cases:
            recorded[str(case.get("ledger_key"))].add(family)
    missing = sorted(key for key, family in owners.items() if family not in recorded.get(key, ()))
    assert not missing, f"operator CLI rows without a golden in their owner's family: {missing}"
    misplaced = sorted(
        f"{key}: {sorted(families)}"
        for key, families in recorded.items()
        if families != {owners.get(key)}
    )
    assert not misplaced, f"cli goldens recorded outside their row's owner family: {misplaced}"


def test_every_operator_cli_leaf_has_a_success_golden_or_an_owned_cannot_record_entry() -> None:
    by_family = _cases_by_family()
    owners = _owners()
    rows = set(owners)
    leaves = sorted(key for key in rows if not any(other.startswith(f"{key} ") for other in rows))
    succeeded = {
        str(case.get("ledger_key"))
        for cases in by_family.values()
        for case in cases
        if _is_success_golden(case)
    }
    deferred = {
        str(entry.get("item"))
        for family in by_family
        for entry in _cannot_record(family)
        if str(entry.get("owner") or "").strip()
    }
    missing = [
        key for key in leaves if key not in succeeded and f"{key}{SUCCESS_SUFFIX}" not in deferred
    ]
    assert not missing, (
        f"operator CLI leaves with neither a success golden nor an owned cannot_record: {missing}"
    )


def test_every_cannot_record_entry_names_an_owned_row_with_its_reason_and_owner() -> None:
    by_family = _cases_by_family()
    owners = _owners()
    faults: list[str] = []
    for family in sorted(by_family):
        for entry in _cannot_record(family):
            item = str(entry.get("item"))
            row = item.removesuffix(SUCCESS_SUFFIX)
            owner = str(entry.get("owner") or "").strip()
            if not item.endswith(SUCCESS_SUFFIX) or owners.get(row) != family:
                faults.append(f"{family}: {item} is not a success path of a row it owns")
            if not str(entry.get("reason") or "").strip():
                faults.append(f"{family}: {item} names no reason")
            if not owner or owner.startswith(PENDING_OWNER):
                faults.append(f"{family}: {item} names no settled owner")
    assert not faults, f"cannot_record entries out of shape: {faults}"


def test_each_cli_family_declares_its_cannot_record_list_as_its_deferred_rows() -> None:
    by_family = _cases_by_family()
    differing: list[str] = []
    for family in sorted(by_family):
        declared = _declared_deferrals(family)
        if declared is None:
            differing.append(f"{family}: its pin test module declares no deferred rows")
            continue
        listed = frozenset(str(entry.get("item")) for entry in _cannot_record(family))
        if listed != declared:
            differing.append(
                f"{family}: policy only {sorted(listed - declared)},"
                f" declared only {sorted(declared - listed)}"
            )
    assert not differing, f"cannot_record lists differ from the declared deferrals: {differing}"
