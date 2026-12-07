import json
from pathlib import Path

import pytest

from gobby.config.feature_base import DEFAULT_PROFILE_CANDIDATES

pytestmark = pytest.mark.unit


def test_contract_matches_python_defaults() -> None:
    recording = (
        Path(__file__).resolve().parents[2] / "crates/gai/contracts/profile_candidates.v1.json"
    )
    expected = {
        profile.value: [
            {"candidate": candidate.candidate, "reasoning_effort": candidate.reasoning_effort}
            for candidate in candidates
        ]
        for profile, candidates in DEFAULT_PROFILE_CANDIDATES.items()
    }

    assert json.loads(recording.read_text(encoding="utf-8")) == expected
