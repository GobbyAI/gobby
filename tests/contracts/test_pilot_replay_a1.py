"""Replay target for the A1 runtime, config and publisher families, group by group."""

from __future__ import annotations

import copy
from collections.abc import Iterator, Mapping
from pathlib import Path
from typing import Any

import pytest

from gobby.storage.schema_contract import expected_schema_identity
from tests.contracts import pilot_family, pilot_policy, pilot_replay
from tests.contracts.recorder_v3_redact import SecretRegistry

FAMILIES = ("a1_runtime", "a1_config", "a1_publisher")
CASES = {str(case["name"]): case for case in pilot_family.family_cases(*FAMILIES)}
POLICY = pilot_policy.load_policy()
# The one parameter while no case is recorded, so the replay test fails rather than skipping.
NO_CASE = "no_recorded_case"
# The schema identity members that every new migration moves; the others compare as recorded.
MIGRATED_MEMBERS = ("latest_version", "latest_checksum", "assets_root_hash")


def _recorded_identity(case: Mapping[str, Any]) -> dict[str, Any] | None:
    """The schema identity of the grant that ``case`` records, if it records one."""
    body = (case.get("response") or {}).get("body")
    grant = body.get("grant") if isinstance(body, dict) else None
    return grant.get("schema_identity") if isinstance(grant, dict) else None


IDENTITY_CASES = [name for name, case in CASES.items() if _recorded_identity(case) is not None]


def _with_checkout_identity(case: dict[str, Any]) -> dict[str, Any]:
    """``case``, expecting the migrated identity members of the checkout under test."""
    if _recorded_identity(case) is None:
        return case
    case = copy.deepcopy(case)
    checkout = expected_schema_identity()
    case["response"]["body"]["grant"]["schema_identity"].update(
        {member: checkout[member] for member in MIGRATED_MEMBERS}
    )
    return case


def _replay(case: dict[str, Any], daemon: pilot_replay.CaseDaemon) -> None:
    pilot_replay.replay_case(
        _with_checkout_identity(case),
        daemon=daemon,
        after_pass_observation=POLICY["after_pass_observation"],
        response_secret_fields=POLICY["RESPONSE_SECRET_FIELDS"],
    )


class _IdentityDaemon:
    """Answers a case as recorded, with ``identity`` as its grant's schema identity."""

    def __init__(self, identity: Mapping[str, Any], run_home: Path) -> None:
        self.identity = dict(identity)
        self.run_home = run_home
        self.registry = SecretRegistry()

    def send(self, case: Mapping[str, Any]) -> Any:
        response = copy.deepcopy(case["response"])
        response["body"]["grant"]["schema_identity"] = self.identity
        return response

    def run_case(self, case: Mapping[str, Any], **_policy: Any) -> pilot_replay.Collected:
        return pilot_replay.Collected(
            response=self.send(case),
            db_delta=[entry.get("recorded") for entry in case.get("db_delta", []) or []],
            side_effects=[entry.get("recorded") for entry in case.get("side_effects", []) or []],
        )


@pytest.fixture(scope="module")
def groups(tmp_path_factory: pytest.TempPathFactory) -> Iterator[pilot_replay.ReplayGroups]:
    replay = pilot_replay.ReplayGroups(FAMILIES, scratch=tmp_path_factory.mktemp("replay"))
    try:
        yield replay
    finally:
        replay.close()


def test_replay_has_cases() -> None:
    present = {str(case["family"]) for case in CASES.values()}
    missing = [family for family in FAMILIES if family not in present]
    assert not missing, f"these families have no recorded case to replay: {missing}"


@pytest.mark.parametrize("name", list(CASES) or [NO_CASE])
def test_replay_case(name: str, groups: pilot_replay.ReplayGroups) -> None:
    assert name in CASES, "the A1 families have no recorded case to replay"
    case = CASES[name]
    heads = [tag for tag in case.get("tags", []) if str(tag).startswith("head:")]
    assert len(heads) == 1, f"{name} carries no single recording head to replay against"
    _replay(case, groups.daemon_for(case))


def test_some_case_records_a_schema_identity() -> None:
    assert IDENTITY_CASES, "no A1 case records a grant's schema identity"


def _refusal(name: str, identity: Mapping[str, Any], run_home: Path) -> str:
    """Why the replay of ``name`` refuses a daemon with ``identity``; empty when it passes."""
    try:
        _replay(CASES[name], _IdentityDaemon(identity, run_home))
    except pilot_replay.ReplayMismatchError as error:
        return str(error)
    return ""


@pytest.mark.parametrize("name", IDENTITY_CASES)
def test_replay_accepts_this_checkouts_identity(name: str, tmp_path: Path) -> None:
    assert _refusal(name, expected_schema_identity(), tmp_path) == ""


@pytest.mark.parametrize("member", sorted(expected_schema_identity()))
@pytest.mark.parametrize("name", IDENTITY_CASES)
def test_replay_refuses_another_identity(name: str, member: str, tmp_path: Path) -> None:
    identity = expected_schema_identity()
    value = identity[member]
    identity[member] = value + 1 if isinstance(value, int) else "0" * len(value)
    pointer = f"/body/grant/schema_identity/{member}"
    assert _refusal(name, identity, tmp_path).endswith(f"the answer differs at {[pointer]}")
