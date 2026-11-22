"""Replay target for the gobby-tasks and task-ops family: every recorded case, on its group."""

from __future__ import annotations

from collections.abc import Iterator

import pytest

from tests.contracts import pilot_family, pilot_policy, pilot_replay

FAMILIES = ("tasks_mcp",)
CASES = {str(case["name"]): case for case in pilot_family.family_cases(*FAMILIES)}
POLICY = pilot_policy.load_policy()


@pytest.fixture(scope="module")
def groups(tmp_path_factory: pytest.TempPathFactory) -> Iterator[pilot_family.ReplayGroups]:
    replay = pilot_family.ReplayGroups(FAMILIES, scratch=tmp_path_factory.mktemp("replay"))
    try:
        yield replay
    finally:
        replay.close()


def test_replay_has_cases() -> None:
    assert CASES, "the tasks_mcp family has no recorded case to replay"


@pytest.mark.parametrize("name", list(CASES))
def test_replay_case(name: str, groups: pilot_family.ReplayGroups) -> None:
    case = CASES[name]
    heads = [tag for tag in case.get("tags", []) if str(tag).startswith("head:")]
    assert len(heads) == 1, f"{name} carries no single recording head to replay against"
    pilot_replay.replay_case(
        case,
        daemon=groups.daemon_for(case),
        after_pass_observation=POLICY["after_pass_observation"],
        response_secret_fields=POLICY["RESPONSE_SECRET_FIELDS"],
    )
