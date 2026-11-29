"""A ``cli_files_write`` capture root must stay the canonical directory the capture armed on.

A capture snapshots the CLI home or the case's cwd. A root that is not its own resolved
directory, at arming or by the time the capture drains, fails the case loudly with a
RecorderError naming the capture root, instead of being followed to wherever it resolves. The
Rust replay pins its half in ``http_replay/cli_observe/live_tests.rs``.
"""

from __future__ import annotations

from pathlib import Path

import pytest

from tests.contracts.recorder_v3_cli import CliSandbox
from tests.contracts.recorder_v3_cli_fixtures import cli_files_capture
from tests.contracts.recorder_v3_delta import CliFileSnapshot
from tests.contracts.recorder_v3_support import RecorderError


def _sandbox(root: Path, home: Path, cwd: Path) -> CliSandbox:
    """A sandbox whose daemon and database no capture reads."""
    return CliSandbox(
        root=root,
        home=home,
        cwd=cwd,
        daemon_url="http://127.0.0.1:39123",
        database_url="",
        credential="",
    )


def _tree(tmp_path: Path) -> tuple[Path, Path, Path]:
    """A canonical sandbox root with a home and a cwd, and an elsewhere holding one file."""
    root = tmp_path.resolve()
    home = root / "home"
    cwd = root / "cwd"
    elsewhere = root / "elsewhere"
    for directory in (home, cwd, elsewhere):
        directory.mkdir()
    (elsewhere / "outside.txt").write_text("not under the capture root\n")
    return root, home, cwd


@pytest.mark.unit
def test_a_capture_armed_on_a_symlinked_root_is_refused(tmp_path: Path) -> None:
    root, _, cwd = _tree(tmp_path)
    linked_home = root / "linked-home"
    linked_home.symlink_to(root / "elsewhere", target_is_directory=True)
    capture = cli_files_capture({"root": "home", "glob": "**/*"})

    with pytest.raises(RecorderError, match="capture root"):
        capture.arm(_sandbox(root, linked_home, cwd))


@pytest.mark.unit
def test_a_capture_root_replaced_by_a_symlink_before_it_drains_is_refused(
    tmp_path: Path,
) -> None:
    root, home, cwd = _tree(tmp_path)
    capture = cli_files_capture({"root": "cwd", "glob": "**/*"})
    capture.arm(_sandbox(root, home, cwd))
    assert capture.before == CliFileSnapshot(), "the empty cwd holds nothing before the run"

    cwd.rmdir()
    cwd.symlink_to(root / "elsewhere", target_is_directory=True)

    with pytest.raises(RecorderError, match="capture root"):
        capture.drain()
