"""Shared live capture vectors for directories in sealed CLI runs."""

import json
from pathlib import Path
from typing import Any

import pytest

from tests.contracts import recorder_v3, recorder_v3_cli
from tests.contracts.test_recorder_v3_cli_fixtures import (
    _case,
    _daemon,
    _run_database,
    _script,
    _venv_entry_point,
)

CONTRACTS = Path(__file__).parent
VECTORS = json.loads((CONTRACTS / "cli_directory_capture_vectors.json").read_text(encoding="utf-8"))


@pytest.fixture
def directory_probe(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    _venv_entry_point(tmp_path, monkeypatch, "#!/bin/sh\n" + "\n".join(VECTORS["script"]) + "\n")
    gdaemon = _script(tmp_path, "gdaemon", "#!/bin/sh\nexit 1\n")
    monkeypatch.setattr(recorder_v3_cli, "checkout_gdaemon", lambda: gdaemon)


def _observe(tmp_path: Path, effects: list[dict[str, Any]]) -> list[Any]:
    case = _case("cli_directory_probe", cwd="git", side_effects=effects)
    observed, _ = recorder_v3._run_case(
        _run_database(), _daemon(tmp_path), case, operator={}, scratch=tmp_path
    )
    assert observed.response["exit"] == 0, observed.response
    return observed.side_effects


@pytest.mark.unit
@pytest.mark.usefixtures("directory_probe")
def test_the_recorder_captures_directory_presence_and_skips_symlinks(tmp_path: Path) -> None:
    effects = [{"channel": "cli_files_write", "match": row["match"]} for row in VECTORS["effects"]]
    assert _observe(tmp_path, effects) == [row["recorded"] for row in VECTORS["effects"]]


@pytest.mark.unit
@pytest.mark.usefixtures("directory_probe")
def test_the_recorder_preserves_existing_cli_file_effects(tmp_path: Path) -> None:
    effects = [
        effect
        for name in VECTORS["existing_cases"]
        for effect in json.loads((CONTRACTS / "v3" / name).read_text(encoding="utf-8"))[
            "side_effects"
        ]
        if effect["channel"] == "cli_files_write"
    ]
    assert effects, "the existing CLI cases have file effects to compare"
    assert _observe(tmp_path, effects) == [effect["recorded"] for effect in effects]
