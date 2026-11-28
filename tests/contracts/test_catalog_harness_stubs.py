"""Run-local stub executables on the recorder daemon's isolated PATH."""

from __future__ import annotations

import os
import shutil
import subprocess
from collections.abc import Callable
from pathlib import Path

import pytest

from tests.contracts import recorder_v3_isolation
from tests.contracts.catalog import daemon_cases
from tests.contracts.catalog.fakes.stubs import (
    StubExecutable,
    StubReply,
    StubShadowError,
    read_stub_calls,
)
from tests.contracts.recorder_v3_isolation import PATH_BIN_NAME, PATH_TOOLS, SYSTEM_PATH_DIRS

pytestmark = pytest.mark.unit

STUB = StubExecutable(
    name="synthstub",
    replies=(
        StubReply(argv=("--version",), stdout="synthstub 1.0.0\n"),
        StubReply(argv=("load", "synthetic model"), stdout="loaded\n", stderr="warm\n"),
        StubReply(argv=None, stderr="synthstub: unknown command\n", exit_code=2),
    ),
)


def _run_home(tmp_path: Path) -> Path:
    home = tmp_path / "run" / ".gobby-home"
    home.mkdir(parents=True)
    return home


def _refusal(call: Callable[[], object]) -> str | None:
    """The shadow refusal text of ``call``, or None when it returns."""
    try:
        call()
    except StubShadowError as error:
        return str(error)
    return None


def test_a_stub_is_the_run_local_match_on_the_isolated_path(tmp_path: Path) -> None:
    home = _run_home(tmp_path)
    run_root = home.parent
    path_bin = run_root / PATH_BIN_NAME
    written = recorder_v3_isolation.install_stub_executables(run_root, [STUB])
    env = recorder_v3_isolation.isolated_daemon_env(
        home, path_bin_entries=[path.name for path in written]
    )
    system_path = ":".join(SYSTEM_PATH_DIRS)
    assert env["PATH"] == f"{path_bin}:{system_path}", "the stubs changed the daemon's PATH"
    assert written == (path_bin / "synthstub",), f"the stub was not written to path-bin: {written}"
    assert os.access(written[0], os.X_OK), "the stub is not executable"
    found = shutil.which("synthstub", path=env["PATH"])
    assert found == str(path_bin / "synthstub"), f"the stub is not the PATH match: {found}"
    assert shutil.which("synthstub", path=system_path) is None, "a system binary has the name"


def test_a_stub_answers_its_scripted_argv_and_logs_every_call(tmp_path: Path) -> None:
    home = _run_home(tmp_path)
    run_root = home.parent
    written = recorder_v3_isolation.install_stub_executables(run_root, [STUB])
    assert len(written) == 1, f"one stub was installed, {len(written)} written"
    env = recorder_v3_isolation.isolated_daemon_env(
        home, path_bin_entries=[path.name for path in written]
    )
    answers = [
        subprocess.run(
            ["synthstub", *argv],
            env=env,
            capture_output=True,
            text=True,
            timeout=30,
            check=False,
        )
        for argv in (["--version"], ["load", "synthetic model"], ["serve", "--port", "1"])
    ]
    got = [(answer.returncode, answer.stdout, answer.stderr) for answer in answers]
    assert got == [
        (0, "synthstub 1.0.0\n", ""),
        (0, "loaded\n", "warm\n"),
        (2, "", "synthstub: unknown command\n"),
    ], f"the stub's answers differ from its script: {got}"
    calls = read_stub_calls(recorder_v3_isolation.stub_call_log(run_root))
    assert calls == [
        {"name": "synthstub", "argv": ["--version"]},
        {"name": "synthstub", "argv": ["load", "synthetic model"]},
        {"name": "synthstub", "argv": ["serve", "--port", "1"]},
    ], f"the stub call log differs: {calls}"


@pytest.mark.parametrize("name", [*PATH_TOOLS, "python3", "ls"])
def test_a_stub_may_not_shadow_a_run_tool_or_a_system_binary(tmp_path: Path, name: str) -> None:
    run_root = _run_home(tmp_path).parent
    if name == "ls":
        assert shutil.which("ls", path=":".join(SYSTEM_PATH_DIRS)), "no system ls to shadow"
    shadow = StubExecutable(name=name, replies=(StubReply(argv=None),))
    refusal = _refusal(
        lambda: recorder_v3_isolation.install_stub_executables(run_root, [STUB, shadow])
    )
    assert refusal is not None, f"a stub named {name} was installed over a real tool"
    assert name in refusal, f"the refusal does not name {name}: {refusal}"
    path_bin = run_root / PATH_BIN_NAME
    assert not (path_bin / "synthstub").exists(), "a stub was written before the refusal"


def test_a_harness_startup_names_its_stubs_and_the_daemon_path_accepts_them(
    tmp_path: Path,
) -> None:
    home = _run_home(tmp_path)
    run_root = home.parent
    startup = {"stubs": [{"name": "synthstub", "replies": [{"argv": None, "stdout": "ok\n"}]}]}
    with daemon_cases.harness_startup(startup, run_root) as (_applied, started):
        assert started.stub_names == ("synthstub",), f"stub names: {started.stub_names}"
        env = recorder_v3_isolation.isolated_daemon_env(home, path_bin_entries=started.stub_names)
    found = shutil.which("synthstub", path=env["PATH"])
    assert found == str(run_root / PATH_BIN_NAME / "synthstub"), f"stub not on PATH: {found}"
    with pytest.raises(recorder_v3_isolation.PathBinReusedError, match="synthstub"):
        recorder_v3_isolation.isolated_daemon_env(home)
