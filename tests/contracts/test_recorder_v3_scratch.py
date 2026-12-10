"""The recorder's scratch directory is removed when its run ends, unless the run keeps it.

Each run makes one ``recorder-v3-*`` scratch directory for its edge, daemons and homes. A
finished or failed run removes it, even when stopping the edge fails; ``--keep-scratch`` keeps
it and names it on stderr.
"""

from __future__ import annotations

import tempfile
from pathlib import Path
from typing import Any

import pytest

from tests.contracts import pilot_replay, recorder_v3

pytestmark = pytest.mark.unit

FAMILY = "pilot_scratch"


class RecordingFailed(Exception):
    """The fake family recording's failure."""


class EdgeStopFailed(Exception):
    """The fake edge's failure to stop."""


class _Edge:
    fail_stop = False

    def __init__(self, root: Path) -> None:
        self.root = root

    def start(self) -> None:
        return None

    def stop(self) -> None:
        if self.fail_stop:
            raise EdgeStopFailed


def _scratch_run(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, *, fail_record: bool, fail_stop: bool
) -> list[Path]:
    """Patch ``main``'s collaborators; the returned list receives the run's scratch path."""
    made: list[Path] = []

    def mkdtemp(prefix: str) -> str:
        path = tmp_path / f"{prefix}run"
        path.mkdir()
        made.append(path)
        return str(path)

    def record_family_to(family: str, **kwargs: Any) -> pilot_replay.FamilyRecording:
        (kwargs["scratch"] / "daemon-home").mkdir()
        if fail_record:
            raise RecordingFailed
        return pilot_replay.FamilyRecording()

    edge = type("Edge", (_Edge,), {"fail_stop": fail_stop})
    monkeypatch.setattr(tempfile, "mkdtemp", mkdtemp)
    monkeypatch.setattr(recorder_v3, "FakeEdge", edge)
    monkeypatch.setattr(pilot_replay, "record_family_to", record_family_to)
    return made


@pytest.mark.parametrize(
    ("fail_record", "fail_stop", "raised"),
    [
        (False, False, None),
        (True, False, RecordingFailed),
        (False, True, EdgeStopFailed),
        (True, True, EdgeStopFailed),
    ],
    ids=["finished", "recording-failed", "edge-stop-failed", "both-failed"],
)
def test_a_run_removes_its_scratch_directory_however_it_ends(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    fail_record: bool,
    fail_stop: bool,
    raised: type[Exception] | None,
) -> None:
    made = _scratch_run(monkeypatch, tmp_path, fail_record=fail_record, fail_stop=fail_stop)
    argv = ["--family", FAMILY, "--out", str(tmp_path / "out")]
    if raised is None:
        assert recorder_v3.main(argv) == 0
    else:
        with pytest.raises(raised):
            recorder_v3.main(argv)
    (scratch,) = made
    assert scratch.name.startswith("recorder-v3-")
    assert not scratch.exists(), "the run left its scratch directory behind"


def test_keep_scratch_keeps_the_directory_and_names_it(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    made = _scratch_run(monkeypatch, tmp_path, fail_record=False, fail_stop=False)
    argv = ["--family", FAMILY, "--out", str(tmp_path / "out"), "--keep-scratch"]
    assert recorder_v3.main(argv) == 0
    (scratch,) = made
    assert (scratch / "daemon-home").is_dir(), "--keep-scratch removed the scratch directory"
    assert f"kept scratch {scratch}" in capsys.readouterr().err
