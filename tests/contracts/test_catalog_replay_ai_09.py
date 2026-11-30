"""Replay the remaining AI embedding switch crash and recovery cases."""

from __future__ import annotations

import pytest

from tests.contracts.catalog.catalog_ai.replay import CurrentReplayGroup, replay_case, replay_names
from tests.contracts.catalog.catalog_ai.replay import replay_group as replay_group

REPLAY_NAMES = replay_names("own:catalog_ai_switch_start_crash_promote_staged_vectors")


@pytest.mark.parametrize("name", REPLAY_NAMES)
def test_replay_case(name: str, request: pytest.FixtureRequest, groups: CurrentReplayGroup) -> None:
    replay_case(name, request, groups)
