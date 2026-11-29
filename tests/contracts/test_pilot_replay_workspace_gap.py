"""Replay target for the workspace_gap family: every recorded case, on its group's daemon."""

from __future__ import annotations

from collections.abc import Iterator

import pytest

from tests.contracts import pilot_family, pilot_policy, pilot_replay
from tests.contracts.platform_secret_fields import platform_response_secret_fields

FAMILIES = ("workspace_gap",)
CASES = {str(case["name"]): case for case in pilot_family.family_cases(*FAMILIES)}
POLICY = pilot_policy.load_policy()
# The one parameter while no case is recorded, so the replay test fails rather than skipping.
NO_CASE = "no_recorded_case"


@pytest.fixture(scope="module")
def groups(tmp_path_factory: pytest.TempPathFactory) -> Iterator[pilot_replay.ReplayGroups]:
    replay = pilot_replay.ReplayGroups(FAMILIES, scratch=tmp_path_factory.mktemp("replay"))
    try:
        yield replay
    finally:
        replay.close()


def test_replay_has_cases() -> None:
    assert CASES, "the workspace_gap family has no recorded case to replay"


@pytest.mark.parametrize("name", list(CASES) or [NO_CASE])
def test_replay_case(name: str, groups: pilot_replay.ReplayGroups) -> None:
    assert name in CASES, "the workspace_gap family has no recorded case to replay"
    case = CASES[name]
    heads = [tag for tag in case.get("tags", []) if str(tag).startswith("head:")]
    assert len(heads) == 1, f"{name} carries no single recording head to replay against"
    pilot_replay.replay_case(
        case,
        daemon=groups.daemon_for(case),
        after_pass_observation=POLICY["after_pass_observation"],
        response_secret_fields=platform_response_secret_fields(POLICY),
    )
