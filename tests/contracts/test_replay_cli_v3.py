"""Replay target for the cli_v3 family: every recorded case, on its group's daemon.

Each case runs again in its family's sealed CLI home, bound to the group daemon and its per-run
database on the isolated test hub, and must answer as it was recorded. The family shares one
group daemon in manifest order, so a golden whose output depends on rows an earlier case left
behind mismatches here, wherever the recording batches split.
"""

from __future__ import annotations

from collections.abc import Iterator

import pytest

from tests.contracts import pilot_family, pilot_policy, pilot_replay

pytestmark = pytest.mark.e2e

FAMILIES = ("cli_v3",)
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


@pytest.mark.parametrize("name", list(CASES) or [NO_CASE])
def test_replay_cli_v3_case(name: str, groups: pilot_replay.ReplayGroups) -> None:
    assert name in CASES, "the cli_v3 family has no recorded case to replay"
    case = CASES[name]
    heads = [tag for tag in case.get("tags", []) if str(tag).startswith("head:")]
    assert len(heads) == 1, f"{name} carries no single recording head to replay against"
    pilot_replay.replay_case(
        case,
        daemon=groups.daemon_for(case),
        after_pass_observation=POLICY["after_pass_observation"],
        response_secret_fields=POLICY["RESPONSE_SECRET_FIELDS"],
    )
