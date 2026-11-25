"""A harness build that outlasts the per-test timeout must not fail the test that triggered it.

Each scenario runs in a pytester subprocess with a small per-test limit and the repository's
thread timeout method, which ends the whole process on a timeout. The cargo subprocess is
faked by a sleep longer than that limit, so no real build runs.
"""

from __future__ import annotations

import os
from pathlib import Path

import pytest

pytest_plugins = ["pytester"]
pytestmark = pytest.mark.unit

REPO_ROOT = Path(__file__).resolve().parents[2]
TEST_TIMEOUT_SECONDS = 2
BUILD_SECONDS = 5

_INNER_CONFTEST = f"""
import json
import subprocess
import time

import pytest

from tests.fixtures import gdaemon_binary

pytest_plugins = ["tests.fixtures.build_timeout"]


def slow_cargo(stdout):
    def run(command, **kwargs):
        time.sleep({BUILD_SECONDS})
        return subprocess.CompletedProcess(command, 0, stdout=stdout, stderr="")

    return run


@pytest.fixture(scope="session")
def built_gdaemon(tmp_path_factory):
    root = tmp_path_factory.mktemp("checkout")
    artifact = root / "gdaemon"
    line = json.dumps({{"reason": "compiler-artifact", "executable": str(artifact)}})
    patcher = pytest.MonkeyPatch()
    patcher.setattr(gdaemon_binary.subprocess, "run", slow_cargo(line + "\\n"))
    try:
        yield gdaemon_binary.build_checkout_gdaemon(root, {{}}, "gdaemon")
    finally:
        patcher.undo()
"""

_GDAEMON_TEST = """
def test_reaches_the_gdaemon_build(built_gdaemon):
    assert built_gdaemon.name == "gdaemon"
"""

_NATIVE_TEST = """
from conftest import slow_cargo
from tests.contracts import recorder_v3_isolation as isolation


def test_reaches_the_native_build(monkeypatch, tmp_path):
    debug = tmp_path / "target" / "debug"
    debug.mkdir(parents=True)
    for member in isolation.NATIVE_MEMBERS:
        (debug / member).write_bytes(b"")
    monkeypatch.setenv("CARGO_TARGET_DIR", str(tmp_path / "target"))
    monkeypatch.setattr(isolation.subprocess, "run", slow_cargo(""))
    artifacts = isolation._build_native_members()
    assert [path.name for path in artifacts] == list(isolation.NATIVE_MEMBERS)
"""

_UNRELATED_TEST = f"""
import time


def test_sleeps_past_the_limit():
    time.sleep({BUILD_SECONDS})
"""


BUILT_MARKER = "built.marker"

_REARM_TEST = f"""
import json
import subprocess
import time
from pathlib import Path

from tests.fixtures import gdaemon_binary


def test_overruns_after_a_build(monkeypatch, tmp_path):
    artifact = tmp_path / "gdaemon"
    line = json.dumps({{"reason": "compiler-artifact", "executable": str(artifact)}})

    def fast_cargo(command, **kwargs):
        return subprocess.CompletedProcess(command, 0, stdout=line + "\\n", stderr="")

    monkeypatch.setattr(gdaemon_binary.subprocess, "run", fast_cargo)
    assert gdaemon_binary.build_checkout_gdaemon(tmp_path, {{}}, "gdaemon") == artifact
    Path("{BUILT_MARKER}").write_text("built")
    time.sleep({BUILD_SECONDS})
"""


@pytest.fixture
def inner(pytester: pytest.Pytester, monkeypatch: pytest.MonkeyPatch) -> pytest.Pytester:
    monkeypatch.setenv("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1")
    monkeypatch.setenv("PYTHONPATH", os.pathsep.join([str(REPO_ROOT), str(REPO_ROOT / "src")]))
    monkeypatch.delenv("PYTEST_PLUGINS", raising=False)
    monkeypatch.delenv("PYTEST_ADDOPTS", raising=False)
    pytester.makeini(f"[pytest]\ntimeout = {TEST_TIMEOUT_SECONDS}\ntimeout_method = thread\n")
    pytester.makeconftest(_INNER_CONFTEST)
    pytester.makepyfile(
        test_gdaemon=_GDAEMON_TEST,
        test_native=_NATIVE_TEST,
        test_unrelated=_UNRELATED_TEST,
        test_rearm=_REARM_TEST,
    )
    return pytester


def _run(pytester: pytest.Pytester, name: str) -> pytest.RunResult:
    return pytester.runpytest_subprocess(
        name, "-p", "pytest_timeout", "-p", "no:cacheprovider", timeout=120
    )


def _output(result: pytest.RunResult) -> str:
    return f"{result.stdout.str()}\n{result.stderr.str()}"


def _assert_unrelated_test_still_times_out(pytester: pytest.Pytester) -> None:
    result = _run(pytester, "test_unrelated.py")
    assert result.ret != 0, _output(result)[-2000:]
    assert "Timeout" in _output(result), _output(result)[-2000:]


def test_a_gdaemon_build_in_fixture_setup_outlasting_the_test_timeout_passes(
    inner: pytest.Pytester,
) -> None:
    result = _run(inner, "test_gdaemon.py")
    result.stdout.fnmatch_lines([f"timeout: {TEST_TIMEOUT_SECONDS}*"])
    assert result.ret == 0, _output(result)[-2000:]
    result.assert_outcomes(passed=1)
    _assert_unrelated_test_still_times_out(inner)


def test_a_native_build_in_the_test_body_outlasting_the_test_timeout_passes(
    inner: pytest.Pytester,
) -> None:
    result = _run(inner, "test_native.py")
    result.stdout.fnmatch_lines([f"timeout: {TEST_TIMEOUT_SECONDS}*"])
    assert result.ret == 0, _output(result)[-2000:]
    result.assert_outcomes(passed=1)
    _assert_unrelated_test_still_times_out(inner)


def test_a_test_that_overruns_its_limit_after_a_build_still_times_out(
    inner: pytest.Pytester,
) -> None:
    # The build lifts the limit only while it runs; the timer is armed again afterwards, so
    # the test's own overrun past its limit still ends it.
    result = _run(inner, "test_rearm.py")
    assert (inner.path / BUILT_MARKER).is_file(), (
        f"the build did not finish before the overrun: {_output(result)[-2000:]}"
    )
    assert result.ret != 0, f"the overrun after a build passed: {_output(result)[-2000:]}"
    assert "Timeout" in _output(result), _output(result)[-2000:]
