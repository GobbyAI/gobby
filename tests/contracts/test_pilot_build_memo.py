"""The harness builds and probes this checkout's native binaries once per pytest process.

Each isolated daemon lifecycle still gets its own copies and identity stamp, but cargo and the
gdaemon identity probe are faked here and counted across two lifecycles: a warm second
lifecycle must not run either again, a rebuilt artifact is probed again, and a failed build is
never remembered.
"""

from __future__ import annotations

import os
import subprocess
from collections.abc import Iterator
from pathlib import Path
from typing import Any

import pytest

from gobby.storage import schema_identity_pin
from gobby.utils.native_bin import IDENTITY_STAMP_NAME
from tests.contracts import recorder_v3_isolation as isolation
from tests.fixtures import gdaemon_binary

pytestmark = pytest.mark.unit

IDENTITY: dict[str, int | str] = {"synthetic": "identity"}


class _Counter:
    """Counts the cargo runs and identity probes the helpers start."""

    def __init__(self, *, failures: int = 0, stdout: str = "") -> None:
        self.cargo = 0
        self.probes: list[Path] = []
        self.failures = failures
        self.stdout = stdout

    def run(self, command: list[str], **_kwargs: Any) -> subprocess.CompletedProcess[str]:
        self.cargo += 1
        code = 1 if self.cargo <= self.failures else 0
        return subprocess.CompletedProcess(command, code, stdout=self.stdout, stderr="failed")

    def probe(self, gdaemon: Path, **_kwargs: Any) -> dict[str, int | str]:
        self.probes.append(gdaemon)
        return IDENTITY


@pytest.fixture
def fresh_memos() -> Iterator[None]:
    """Start from empty build and probe memos, and put the process's own memos back after."""
    built, stamps = dict(gdaemon_binary._BUILT), dict(isolation._IDENTITY_STAMPS)
    gdaemon_binary._BUILT.clear()
    isolation._IDENTITY_STAMPS.clear()
    isolation._build_native_members.cache_clear()
    try:
        yield
    finally:
        gdaemon_binary._BUILT.clear()
        gdaemon_binary._BUILT.update(built)
        isolation._IDENTITY_STAMPS.clear()
        isolation._IDENTITY_STAMPS.update(stamps)
        # The real native build is memoized again by the next lifecycle that needs it.
        isolation._build_native_members.cache_clear()


def _fake_target(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Path:
    debug = tmp_path / "target" / "debug"
    debug.mkdir(parents=True)
    for member in isolation.NATIVE_MEMBERS:
        (debug / member).write_bytes(member.encode())
    monkeypatch.setenv("CARGO_TARGET_DIR", str(tmp_path / "target"))
    return debug


def _install(monkeypatch: pytest.MonkeyPatch, counter: _Counter) -> None:
    monkeypatch.setattr(subprocess, "run", counter.run)
    monkeypatch.setattr(schema_identity_pin, "probe_identity", counter.probe)


@pytest.mark.usefixtures("fresh_memos")
def test_two_lifecycles_build_and_probe_the_native_members_once(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    _fake_target(tmp_path, monkeypatch)
    counter = _Counter()
    _install(monkeypatch, counter)
    first = isolation.prebuild_native_bin(tmp_path / "first")
    second = isolation.prebuild_native_bin(tmp_path / "second")
    assert (counter.cargo, len(counter.probes)) == (1, 1), (
        f"two lifecycles ran cargo {counter.cargo} times and probed {len(counter.probes)} times"
    )
    stamp = schema_identity_pin.stamp_bytes(IDENTITY)
    for bin_dir in (first, second):
        copies = sorted(path.name for path in bin_dir.iterdir())
        assert copies == sorted([*isolation.NATIVE_MEMBERS, IDENTITY_STAMP_NAME]), copies
        assert (bin_dir / IDENTITY_STAMP_NAME).read_bytes() == stamp, f"{bin_dir} has no stamp"


@pytest.mark.usefixtures("fresh_memos")
def test_a_rebuilt_gdaemon_is_probed_again(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    debug = _fake_target(tmp_path, monkeypatch)
    counter = _Counter()
    _install(monkeypatch, counter)
    isolation.prebuild_native_bin(tmp_path / "first")
    artifact = debug / "gdaemon"
    artifact.write_bytes(b"rebuilt gdaemon")
    later = artifact.stat().st_mtime_ns + 1_000_000_000
    os.utime(artifact, ns=(later, later))
    second = isolation.prebuild_native_bin(tmp_path / "second")
    assert len(counter.probes) == 2, f"a rebuilt gdaemon was probed {len(counter.probes)} time(s)"
    assert counter.probes[-1] == second / "gdaemon", f"the probe read {counter.probes[-1]}"
    assert (second / "gdaemon").read_bytes() == b"rebuilt gdaemon", "the copy is not the rebuild"


@pytest.mark.usefixtures("fresh_memos")
def test_a_failed_native_build_is_not_remembered(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    _fake_target(tmp_path, monkeypatch)
    counter = _Counter(failures=1)
    _install(monkeypatch, counter)
    with pytest.raises(isolation.NativeBuildError, match="the native build failed"):
        isolation.prebuild_native_bin(tmp_path / "first")
    isolation.prebuild_native_bin(tmp_path / "second")
    assert counter.cargo == 2, f"the retry after a failed build ran cargo {counter.cargo} time(s)"


@pytest.mark.usefixtures("fresh_memos")
@pytest.mark.parametrize("failures", [0, 1], ids=["warm_second_call", "failed_first_call"])
def test_the_schema_gdaemon_builds_once_unless_the_build_failed(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, failures: int
) -> None:
    artifact = tmp_path / "gdaemon"
    line = f'{{"reason": "compiler-artifact", "executable": "{artifact}"}}\n'
    counter = _Counter(failures=failures, stdout=line)
    monkeypatch.setattr(subprocess, "run", counter.run)
    built: list[Path] = []
    for _lifecycle in range(2):
        try:
            built.append(gdaemon_binary.build_checkout_gdaemon(tmp_path, {}, "gdaemon"))
        except gdaemon_binary.CheckoutBinaryError:
            built.append(tmp_path / "failed")
    expected = [artifact, artifact] if failures == 0 else [tmp_path / "failed", artifact]
    assert built == expected, f"the two lifecycles got {built}"
    assert counter.cargo == 1 + failures, f"two lifecycles ran cargo {counter.cargo} time(s)"
