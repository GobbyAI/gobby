"""The recorder's isolated daemon project starts on a fixed branch, whatever the host git default."""

from __future__ import annotations

import subprocess
from pathlib import Path
from typing import Any

import pytest

from tests.e2e import conftest as e2e


def _host_default_branch(tmp_path: Path, monkeypatch: pytest.MonkeyPatch, branch: str) -> None:
    config = tmp_path / "gitconfig"
    config.write_text(f"[init]\n\tdefaultBranch = {branch}\n")
    monkeypatch.setenv("GIT_CONFIG_GLOBAL", str(config))
    monkeypatch.setenv("GIT_CONFIG_NOSYSTEM", "1")


def _head_branch(project: Path) -> str:
    done = subprocess.run(
        ["git", "symbolic-ref", "--short", "HEAD"],
        cwd=project,
        capture_output=True,
        text=True,
        check=True,
    )
    return done.stdout.strip()


def test_the_e2e_project_honours_an_explicit_initial_branch(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    _host_default_branch(tmp_path, monkeypatch, "hostdefault")
    project = tmp_path / "project"
    project.mkdir()
    builder: Any = e2e.build_e2e_project
    builder(project, initial_branch="main")
    assert _head_branch(project) == "main", "the initial branch followed the host git default"


def test_the_e2e_project_keeps_the_host_default_without_an_initial_branch(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    _host_default_branch(tmp_path, monkeypatch, "hostdefault")
    project = tmp_path / "project"
    project.mkdir()
    e2e.build_e2e_project(project)
    assert _head_branch(project) == "hostdefault"
