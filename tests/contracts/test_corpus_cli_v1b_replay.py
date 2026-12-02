"""Replay target for the cli_v1b family: every recorded case runs again on a fresh family daemon.

Each case runs through the recorder's case sequence in the family's CLI sandbox, bound to a
daemon started from the family startup, and its response, table deltas and side effects must
match the recording. The cases share one family home in manifest order, as they were recorded.
"""

from __future__ import annotations

from collections.abc import Iterator

import pytest

from tests.contracts import pilot_family, pilot_policy, pilot_replay

pytestmark = pytest.mark.e2e

FAMILIES = ("cli_v1b",)
CASES = {str(case["name"]): case for case in pilot_family.family_cases(*FAMILIES)}
POLICY = pilot_policy.load_policy()
# The one parameter while no case is recorded, so the replay test fails rather than skipping.
NO_CASE = "no_recorded_case"


def _case_params() -> list[str]:
    """One parameter per recorded case, in manifest order."""
    return list(CASES) or [NO_CASE]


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


@pytest.mark.parametrize("name", _case_params())
def test_replay_case(name: str, groups: pilot_replay.ReplayGroups) -> None:
    assert name in CASES, "the cli_v1b family has no recorded case to replay"
    case = CASES[name]
    heads = [tag for tag in case.get("tags", []) if str(tag).startswith("head:")]
    assert len(heads) == 1, f"{name} carries no single recording head to replay against"
    pilot_replay.replay_case(
        case,
        daemon=groups.daemon_for(case),
        after_pass_observation=POLICY["after_pass_observation"],
        response_secret_fields=POLICY["RESPONSE_SECRET_FIELDS"],
    )
