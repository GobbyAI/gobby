"""Replay the final contiguous set of AI daemon groups."""

from __future__ import annotations

import pytest

from tests.contracts.catalog.catalog_ai.replay import CurrentReplayGroup, replay_case, replay_names
from tests.contracts.catalog.catalog_ai.replay import fixed_port_groups as fixed_port_groups
from tests.contracts.catalog.catalog_ai.replay import replay_group as replay_group

REPLAY_NAMES = replay_names("catalog_ai/llm_qdrant", "catalog_ai/llm_switch_abort_flipping")


@pytest.mark.parametrize("name", REPLAY_NAMES)
def test_replay_case(name: str, request: pytest.FixtureRequest, groups: CurrentReplayGroup) -> None:
    replay_case(name, request, groups)
