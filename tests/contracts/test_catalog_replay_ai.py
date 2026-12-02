"""Check the AI replay inventory and partition, then replay its first daemon groups."""

from __future__ import annotations

import json
from itertools import groupby
from pathlib import Path

import pytest

from tests.contracts import pilot_family, pilot_policy, pilot_replay
from tests.contracts.catalog.catalog_ai.replay import (
    CANNOT_RECORD,
    CASES,
    DEFERRED,
    EXPECTED,
    FAMILY,
    LLM_SURFACES,
    MANIFEST,
    RECORDED,
    REFERENCED_CALLER_CASES,
    REFERENCED_GRANT_CASES,
    CurrentReplayGroup,
    recorded_name,
    replay_case,
    replay_names,
)
from tests.contracts.catalog.catalog_ai.replay import (
    fixed_port_groups as fixed_port_groups,
)
from tests.contracts.catalog.catalog_ai.replay import (
    replay_group as replay_group,
)

HTTP_CASES = Path(__file__).resolve().parent / "http"
V3_CASES = Path(__file__).resolve().parent / "v3"
REPLAY_NAMES = replay_names(FAMILY, "catalog_ai/lms_reload")


def test_replay_has_cases() -> None:
    assert CASES, "the catalog_ai family has no recorded case to replay"


def test_family_is_declared() -> None:
    manifest = pilot_family.manifest()
    assert manifest["families"].get(FAMILY) == {"parity": "proxy", "origin": "python"}, (
        "the manifest declares no catalog_ai family"
    )
    assert FAMILY in manifest["startup"], "the manifest has no catalog_ai startup entry"


def test_pin_lists_the_recorded_files() -> None:
    assert CASES, "the catalog_ai family has no recorded case to pin"
    assert pilot_family.pin("catalog_ai", "CATALOG_AI") == tuple(
        pilot_family.case_file_names(list(CASES.values()))
    ), "v3_pins/catalog_ai.py does not pin the recorded catalog_ai case files"


def test_split_names_only_named_cases() -> None:
    unknown = sorted((set(DEFERRED) | set(CANNOT_RECORD)) - set(EXPECTED))
    assert not unknown, f"deferred or cannot-record names that no surface names: {unknown}"
    assert len(RECORDED) == len(EXPECTED) - len(DEFERRED) - len(CANNOT_RECORD), (
        "a recorded name collides after the 43-character rename"
    )


@pytest.mark.parametrize("name", sorted(RECORDED))
def test_named_case_is_recorded(name: str) -> None:
    assert name in CASES, f"{name} is not recorded"
    assert CASES[name].get("ledger_key") == RECORDED[name], (
        f"{name} records ledger key {CASES[name].get('ledger_key')!r}, not {RECORDED[name]!r}"
    )


@pytest.mark.parametrize("name", sorted(DEFERRED))
def test_deferred_case_is_not_recorded(name: str) -> None:
    assert recorded_name(name) not in CASES, f"{name} is recorded, so it leaves DEFERRED"
    assert DEFERRED[name], f"{name} is deferred without a reason"


@pytest.mark.parametrize("name", sorted(CANNOT_RECORD))
def test_cannot_record_case_has_an_owned_row(name: str) -> None:
    assert recorded_name(name) not in CASES, f"{name} is recorded, so it is not cannot_record"
    rows = pilot_policy.load_family_policies()[FAMILY]["cannot_record"]
    owned = [row for row in rows if name in str(row.get("item", ""))]
    assert len(owned) == 1, f"{name} has no single cannot_record row in the family policy"
    assert owned[0].get("owner"), f"{name}'s cannot_record row names no owner"
    assert CANNOT_RECORD[name] in str(owned[0].get("reason", "")), (
        f"{name}'s cannot_record row does not name its in-process twin {CANNOT_RECORD[name]}"
    )


@pytest.mark.parametrize("key", sorted(REFERENCED_GRANT_CASES))
def test_referenced_grant_case_holds(key: tuple[str, str]) -> None:
    stem, method, path, code = REFERENCED_GRANT_CASES[key]
    case_file = HTTP_CASES / f"{stem}.json"
    assert case_file.is_file(), f"{key} references {stem}.json, which is not recorded"
    case = json.loads(case_file.read_text())
    request, response = case["request"], case["response"]
    assert (request["method"], request["path"]) == (method, path), (
        f"{stem}.json does not send {method} {path}"
    )
    assert response["status"] == 401, f"{stem}.json answers {response['status']}, not 401"
    assert response["body"].get("code") == code, f"{stem}.json does not refuse with {code}"


@pytest.mark.parametrize("key", sorted(REFERENCED_CALLER_CASES))
def test_referenced_caller_case_holds(key: tuple[str, str]) -> None:
    surface, form = key
    stem, status, code = REFERENCED_CALLER_CASES[key]
    assert f"{stem}.json" in MANIFEST["cases"], f"{key} references {stem}, which is not listed"
    case = json.loads((V3_CASES / f"{stem}.json").read_text())
    assert case["ledger_key"] == LLM_SURFACES[surface], f"{stem} covers another route"
    assert str(case["credential"]).partition(":")[0] == form, f"{stem} does not send {form}"
    assert not case["request"]["headers"], f"{stem} adds headers to its {form} credential"
    response = case["response"]
    assert response["status"] == status, f"{stem} answers {response['status']}, not {status}"
    assert response["body"].get("code") == code, f"{stem} does not refuse with {code}"


def test_replay_targets_partition_whole_groups_in_manifest_order() -> None:
    from tests.contracts import (
        test_catalog_replay_ai_02,
        test_catalog_replay_ai_03,
        test_catalog_replay_ai_04,
        test_catalog_replay_ai_05,
        test_catalog_replay_ai_05_tail,
        test_catalog_replay_ai_06,
        test_catalog_replay_ai_07,
        test_catalog_replay_ai_08,
        test_catalog_replay_ai_09,
    )

    targets = (
        REPLAY_NAMES,
        test_catalog_replay_ai_02.REPLAY_NAMES,
        test_catalog_replay_ai_03.REPLAY_NAMES,
        test_catalog_replay_ai_04.REPLAY_NAMES,
        test_catalog_replay_ai_05.REPLAY_NAMES,
        test_catalog_replay_ai_05_tail.REPLAY_NAMES,
        test_catalog_replay_ai_06.REPLAY_NAMES,
        test_catalog_replay_ai_07.REPLAY_NAMES,
        test_catalog_replay_ai_08.REPLAY_NAMES,
        test_catalog_replay_ai_09.REPLAY_NAMES,
    )
    names = [name for target in targets for name in target]
    assert len(names) == len(set(names)), "replay targets repeat a recorded case"
    assert set(names) == set(CASES), "replay targets must cover every recorded case"

    def key(name: str) -> str:
        return pilot_replay.group_key(CASES[name], MANIFEST)

    manifest_groups: dict[str, list[str]] = {}
    for name in CASES:
        manifest_groups.setdefault(key(name), []).append(name)
    actual_groups = [
        (group, list(members)) for target in targets for group, members in groupby(target, key)
    ]
    assert actual_groups == list(manifest_groups.items())


@pytest.mark.parametrize("name", REPLAY_NAMES)
def test_replay_case(name: str, request: pytest.FixtureRequest, groups: CurrentReplayGroup) -> None:
    replay_case(name, request, groups)
