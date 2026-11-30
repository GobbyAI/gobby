"""A seed step's ``sql`` name resolves only to a ``.sql`` file inside the seed directory.

Grouping reads a case's seed files before any isolated daemon starts, and the recorder reads them
again to apply them, so a name that leaves the seed directory would read local state.
"""

from __future__ import annotations

from pathlib import Path
from typing import Any, cast

import pytest

from tests.contracts import pilot_family, pilot_replay, recorder_v3, recorder_v3_support
from tests.contracts.recorder_v3_support import RecorderError

OUTSIDE_TEXT = "INSERT INTO sessions (terminal_context) VALUES ('{}');\n"


@pytest.fixture
def seed_dir(tmp_path: Path) -> Path:
    """A seed directory holding one good file, beside an outside file it links to."""
    seeds = tmp_path / "seeds"
    seeds.mkdir()
    (seeds / "good.sql").write_text("SELECT 1;\n")
    (tmp_path / "outside.sql").write_text(OUTSIDE_TEXT)
    (seeds / "linked.sql").symlink_to(tmp_path / "outside.sql")
    return seeds


ESCAPES = ["../outside.sql", "linked.sql", "good.txt", "nested/../../outside.sql"]


def test_a_relative_sql_name_inside_the_seed_directory_resolves(seed_dir: Path) -> None:
    resolved = recorder_v3_support.seed_sql_path("good.sql", seed_dir=seed_dir)
    assert resolved == (seed_dir / "good.sql").resolve(), f"good.sql resolved to {resolved}"


@pytest.mark.parametrize("name", [*ESCAPES, "ABSOLUTE"])
def test_a_seed_name_outside_the_seed_directory_is_refused(seed_dir: Path, name: str) -> None:
    target = str(seed_dir.parent / "outside.sql") if name == "ABSOLUTE" else name
    with pytest.raises(RecorderError) as raised:
        recorder_v3_support.seed_sql_path(target, seed_dir=seed_dir)
    assert target in str(raised.value), f"the refusal does not name the seed: {raised.value}"


@pytest.mark.parametrize("name", ESCAPES)
def test_grouping_refuses_an_escaping_seed_before_reading_it(seed_dir: Path, name: str) -> None:
    case = {"family": "pilot_probe", "name": "pilot_probe_escape", "seed": [{"sql": name}]}
    with pytest.raises(RecorderError):
        pilot_replay.seeds_terminal_context(case, seed_dir=seed_dir)


@pytest.mark.parametrize("name", ESCAPES)
def test_seed_application_refuses_an_escaping_seed_before_reading_it(
    seed_dir: Path, name: str
) -> None:
    with pytest.raises(RecorderError):
        recorder_v3.apply_seed(cast("Any", object()), [{"sql": name}], seed_dir=seed_dir)


def test_the_family_build_inputs_refuse_an_escaping_seed() -> None:
    case = {"name": "pilot_probe_escape", "seed": [{"sql": "../manifest.json.sql"}]}
    with pytest.raises(RecorderError):
        pilot_family.family_files([case], [])
