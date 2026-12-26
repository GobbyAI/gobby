"""Regression tests for exclusive daemon PID-file ownership."""

from __future__ import annotations

import hashlib
import json
import logging
import os
import select
import stat
import subprocess  # nosec B404 - the test's child is started through gobby.utils.spawn
import sys
import threading
from contextlib import ExitStack
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, MagicMock, patch

import psutil
import pytest
from click.testing import CliRunner

import gobby.runner_lifecycle as runner_lifecycle
from gobby.cli._daemon_services import ServiceStartResult
from gobby.cli.daemon_lifecycle import _do_stop
from gobby.cli.daemon_singleton import admit_direct_start
from gobby.cli.daemon_start import start
from gobby.cli.runtime import CliRuntime
from gobby.cli.utils_process import _is_process_alive
from gobby.config.logging import LoggingSettings
from gobby.runner import GobbyRunner, main, run_gobby
from gobby.runner_pid_file import (
    FailOpenPidOwnership,
    ProbeState,
    SingletonFsyncError,
    SingletonOpenError,
    SingletonProbe,
    SingletonRecordError,
    SingletonReservationError,
    _pid_is_alive,
    adopt_inherited_claim,
    cancel_service_reservation,
    claim_pid_file,
    convert_or_acquire_service_claim,
    probe_daemon_lock,
    reserve_service_start,
    service_nonce_path,
)
from gobby.runner_pid_record import decode_record, encode_record, next_generation
from gobby.utils import spawn
from gobby.worker.channel import WorkerBoot
from tests.runner_helpers import create_base_patches

pytestmark = [pytest.mark.unit, pytest.mark.usefixtures("fast_stop_hook_grace_window")]


@pytest.fixture(autouse=True)
def _isolate_daemon_bootstrap(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr("gobby.utils.local_token._daemon_bootstrap", None)
    # main() consumes the launch environment; run_gobby() uses captured module state.
    monkeypatch.delenv("GOBBY_SUPERVISOR_FD", raising=False)
    monkeypatch.setattr("gobby.runner_backend._supervisor_fd", None)


@pytest.fixture
def contention_bootstrap(tmp_path: Path) -> Path:
    bootstrap_path = tmp_path / "bootstrap.yaml"
    files_home = tmp_path / "files"
    files_home.mkdir()
    bootstrap_path.write_text(
        "database_url: postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test\n"
        f"files_home: {files_home}\n",
        encoding="utf-8",
    )
    bootstrap_path.chmod(0o600)
    return bootstrap_path


def _daemon_probe(pid: int = 4242) -> SingletonProbe:
    return SingletonProbe(state=ProbeState.DAEMON, pid=pid, role="daemon")


def _rust_pid_claim_peer() -> Path:
    root = Path(__file__).resolve().parents[1]
    target = Path(os.environ.get("CARGO_TARGET_DIR", str(root / "target")))
    if not target.is_absolute():
        target = root / target
    return target / "debug/examples/pid_claim_fixture"


_S11_FD = "GOBBY_SINGLETON_LOCK_FD"
_S11_ROLE = "GOBBY_SINGLETON_LOCK_ROLE"
_S11_GENERATION = "GOBBY_SINGLETON_LOCK_GENERATION"
_S11_REFUSAL = b"inherited singleton claim could not be verified"
# Every use is an upper bound on a fixture that answers in well under a second when idle; a
# shared host at load 16 has kept one past 10 seconds before its barrier line.
_S11_DEADLINE = 60
_S11_UNIX = pytest.mark.skipif(os.name != "posix", reason="requires Unix descriptor passing")


def _s11_peer(
    pid_file: Path,
    *args: str,
    env: dict[str, str] | None = None,
    pass_fds: tuple[int, ...] = (),
    relay: bool = False,
) -> subprocess.Popen[bytes]:
    peer = _rust_pid_claim_peer()
    assert peer.is_file(), "build the Rust pid_claim_fixture example before these tests"
    command = [str(peer), str(pid_file), *args]
    if relay:
        # An intermediate process can pass the description but is not the recorded holder.
        command = [
            sys.executable,
            "-I",
            "-c",
            "import os, subprocess, sys; "
            "sys.exit(subprocess.call(sys.argv[1:], "
            "pass_fds=(int(os.environ['GOBBY_SINGLETON_LOCK_FD']),)))",
            *command,
        ]
    return subprocess.Popen(  # nosec B603 - the isolated test peer requires pass_fds
        command,
        env={"GOBBY_HOME": str(pid_file.parent), "PATH": "/usr/bin:/bin:/usr/sbin:/sbin"}
        | (env or {}),
        pass_fds=pass_fds,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        bufsize=0,
    )


def _s11_line(child: subprocess.Popen[bytes]) -> bytes:
    assert child.stdout is not None
    ready, _, _ = select.select([child.stdout], [], [], _S11_DEADLINE)
    assert ready, "fixture did not reach its barrier"
    return child.stdout.readline()


def _s11_ready(child: subprocess.Popen[bytes]) -> bytes:
    line = _s11_line(child)
    if not line:
        _, errors = child.communicate(timeout=_S11_DEADLINE)
        assert line.startswith(b"ready "), errors.decode()
    assert line.startswith(b"ready "), line
    return line


def _s11_lock_path(pid_file: Path) -> Path:
    return pid_file.with_name(f"{pid_file.name}.lock")


def _s11_proof(fd: int, generation: int) -> dict[str, str]:
    return {_S11_FD: str(fd), _S11_ROLE: "maintenance", _S11_GENERATION: str(generation)}


def _s11_assert_busy(path: Path) -> None:
    import fcntl

    with path.open("rb+") as separate, pytest.raises(BlockingIOError):
        fcntl.flock(separate, fcntl.LOCK_EX | fcntl.LOCK_NB)


def _s11_snapshot(paths: tuple[Path, ...]) -> tuple[tuple[str, bytes | str], ...]:
    snapshots: list[tuple[str, bytes | str]] = []
    for path in paths:
        if path.is_symlink():
            snapshots.append(("symlink", os.readlink(path)))
        elif path.is_dir():
            snapshots.append(("directory", b""))
        elif path.exists():
            snapshots.append(("file", path.read_bytes()))
        else:
            snapshots.append(("absent", b""))
    return tuple(snapshots)


def _s11_refused(child: subprocess.Popen[bytes], stdout: bytes, stderr: bytes) -> None:
    assert child.returncode != 0, (stdout, stderr)
    assert stdout == b""
    assert stderr.rstrip(b"\n") in (_S11_REFUSAL, b"Error: " + _S11_REFUSAL), stderr


@_S11_UNIX
@pytest.mark.parametrize("inherit", [False, True], ids=["fresh", "inherited-wide-generation"])
def test_s11_adopts_python_claim_and_seals_descendants(tmp_path: Path, inherit: bool) -> None:
    pid_file = tmp_path / "gobby.pid"
    lock_path = _s11_lock_path(pid_file)
    reader, writer = os.pipe()
    descendant = None
    child = None
    try:
        with ExitStack() as stack:
            env = {}
            pass_fds: tuple[int, ...] = (reader,)
            generation = 0
            producer = None
            if inherit:
                producer = claim_pid_file(pid_file, role="maintenance")
                assert producer is not None
                stack.callback(producer.release)
                record = decode_record(lock_path.read_bytes())
                assert record is not None
                generation = 2**64
                lock_path.write_bytes(encode_record({**record, "generation": generation}))
                env = producer.inherit_environment() | {
                    _S11_ROLE: "maintenance",
                    _S11_GENERATION: str(generation),
                }
                pass_fds += (producer.fileno(),)
            child = _s11_peer(pid_file, "descendant", str(reader), env=env, pass_fds=pass_fds)
            _s11_ready(child)
            descendant_line = _s11_line(child).split()
            assert descendant_line[0:1] == [b"descendant"]
            descendant = psutil.Process(int(descendant_line[1]))
            assert _s11_line(child) == b"barrier\n"
            if producer is not None:
                producer.detach()
            _s11_assert_busy(lock_path)
            adopted = decode_record(lock_path.read_bytes())
            assert adopted is not None
            assert adopted["role"] == adopted["state"] == "daemon"
            assert adopted["pid"] == child.pid
            assert adopted["generation"] == generation + 1
            assert int(pid_file.read_bytes()) == child.pid
            output, errors = child.communicate(timeout=_S11_DEADLINE)
            assert child.returncode == 0, (output, errors)
            assert descendant.status() not in (psutil.STATUS_ZOMBIE, psutil.STATUS_DEAD)
            replacement = claim_pid_file(pid_file)
            assert replacement is not None
            replacement.release()
    finally:
        os.close(reader)
        os.close(writer)
        if child is not None:
            child.communicate(timeout=_S11_DEADLINE)
        if descendant is not None:
            descendant.wait(timeout=_S11_DEADLINE)


@pytest.mark.skipif(os.name != "posix", reason="Rust flock capability is Unix-only")
@pytest.mark.parametrize("role", ["daemon", "maintenance"])
def test_probe_reports_gdaemon_claim(tmp_path: Path, role: str) -> None:
    """Build peer first: cargo build -p gobby-daemon --example pid_claim_fixture."""
    peer = _rust_pid_claim_peer()
    assert peer.is_file(), "build the Rust pid_claim_fixture example before this focused test"
    pid_file = tmp_path / "gobby.pid"
    env = dict(os.environ)
    env.pop("GOBBY_SERVICE_LAUNCH", None)
    env.pop("GOBBY_SERVICE_NONCE", None)
    child = spawn.popen(
        [str(peer), str(pid_file), role],
        env=env,
        text=True,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    try:
        assert child.stdout is not None
        ready, _, _ = select.select([child.stdout], [], [], 10)
        assert ready, "Rust peer did not publish its claim"
        banner = child.stdout.readline().split()
        assert banner[0] == "ready"
        probe = probe_daemon_lock(pid_file)
        assert probe.state is (ProbeState.DAEMON if role == "daemon" else ProbeState.MAINTENANCE)
        assert probe.pid == int(banner[1])
        assert probe.role == role
        assert probe.generation == 1
        winner = pid_file.with_name("gobby.pid.lock").read_bytes()
        if role == "daemon":
            record = decode_record(winner)
            assert record is not None
            assert isinstance(record.get("birth_time_bits"), int)
        assert claim_pid_file(pid_file) is None
        assert pid_file.with_name("gobby.pid.lock").read_bytes() == winner
        output, errors = child.communicate("release\n", timeout=10)
        assert child.returncode == 0, (output, errors)
        assert probe_daemon_lock(pid_file).state is ProbeState.ABSENT
        claim = claim_pid_file(pid_file)
        assert claim is not None
        claim.release()
    finally:
        if child.poll() is None:
            child.kill()
        child.communicate(timeout=10)


@_S11_UNIX
def test_s11_service_reservation_stays_separate_from_direct_inheritance(tmp_path: Path) -> None:
    pid_file = tmp_path / "gobby.pid"
    reservation = reserve_service_start(pid_file, backend="launchd")
    nonce_path = Path(reservation.nonce_path)
    paths = (pid_file, _s11_lock_path(pid_file), nonce_path)
    service = {"GOBBY_SERVICE_LAUNCH": "1", "GOBBY_SERVICE_NONCE": reservation.nonce_path}
    try:
        before = _s11_snapshot(paths)
        conflict = _s11_peer(pid_file, env=service | _s11_proof(2**30, 1))
        output, errors = conflict.communicate(timeout=_S11_DEADLINE)
        assert _s11_snapshot(paths) == before
        _s11_refused(conflict, output, errors)
        request = _s11_peer(pid_file, env=service)
        try:
            _s11_ready(request)
            assert not nonce_path.exists()
            probe = probe_daemon_lock(pid_file)
            assert probe.state is ProbeState.DAEMON
            assert probe.pid == request.pid
            assert probe.generation == 2
        finally:
            output, errors = request.communicate(timeout=_S11_DEADLINE)
            assert request.returncode == 0, (output, errors)
    finally:
        cancel_service_reservation(pid_file)


@pytest.mark.parametrize(
    ("status", "expected"),
    [(psutil.STATUS_RUNNING, True), (psutil.STATUS_ZOMBIE, False)],
)
def test_pid_liveness_distinguishes_exited_owners(status: str, expected: bool) -> None:
    with patch("gobby.runner_pid_file.psutil.Process") as process:
        process.return_value.status.return_value = status
        assert _pid_is_alive(12345) is expected


@_S11_UNIX
@pytest.mark.parametrize(
    "case",
    [
        "bare-fd",
        "malformed",
        "incomplete",
        "unopened",
        "standard-fd",
        "unrelated-inode",
        "separate-description",
        "unlocked",
        "replaced-path",
        "absent-sidecar",
        "symlink",
        "foreign-home",
        "wrong-parent",
        "wrong-boot",
        "wrong-role",
        "wrong-generation",
        "checksum",
        "transitioning",
        "service-marker",
        "sibling",
        "descendant",
        "replay",
        "unrelated-presenter",
        "publication-failed",
        "rust-producer-detach",
    ],
)
def test_s11_refuses_unverified_inheritance_without_writes(tmp_path: Path, case: str) -> None:
    pid_file = tmp_path / "gobby.pid"
    lock_path = _s11_lock_path(pid_file)
    foreign_home = tmp_path / "foreign"
    foreign_home.mkdir()
    foreign_pid = foreign_home / "gobby.pid"
    foreign_pid.write_bytes(b"foreign-pid")
    foreign_lock = _s11_lock_path(foreign_pid)
    paths: tuple[Path, ...] = (pid_file, lock_path, foreign_pid, foreign_lock)
    with ExitStack() as stack:
        foreign = claim_pid_file(foreign_pid, role="maintenance")
        assert foreign is not None
        stack.callback(foreign.release)
        foreign_before = _s11_snapshot(paths[2:])
        if case == "rust-producer-detach":
            _s11_assert_rust_producer_detaches(pid_file)
            assert _s11_snapshot(paths[2:]) == foreign_before
            _s11_assert_busy(foreign_lock)
            return
        if case == "unrelated-presenter":
            _s11_assert_unrelated_presenter(pid_file, paths)
            return

        producer = claim_pid_file(pid_file, role="maintenance")
        assert producer is not None
        stack.callback(producer.release)
        generation = producer.generation
        fd = producer.fileno()
        pass_fds: tuple[int, ...] = (fd,)
        proof = _s11_proof(fd, generation)
        retained = lock_path
        must_stay_held = True
        if case == "bare-fd":
            proof = producer.inherit_environment()
        elif case == "incomplete":
            del proof[_S11_GENERATION]
        elif case == "malformed":
            producer.release()
            proof[_S11_FD] = "s11-invalid-fd"
            pass_fds = ()
            must_stay_held = False
        elif case in {"standard-fd", "unopened"}:
            proof[_S11_FD] = "0" if case == "standard-fd" else str(2**30)
            pass_fds = ()
        elif case in {"separate-description", "unlocked", "unrelated-inode"}:
            fd_path = lock_path
            if case == "unlocked":
                producer.release()
                must_stay_held = False
            if case == "unrelated-inode":
                fd_path = tmp_path / "unrelated"
                fd_path.write_bytes(b"other")
                paths += (fd_path,)
            separate = stack.enter_context(fd_path.open("rb+"))
            proof[_S11_FD] = str(separate.fileno())
            pass_fds = (separate.fileno(),)
        elif case in {"replaced-path", "absent-sidecar", "symlink"}:
            retained = lock_path.with_suffix(".old")
            lock_path.rename(retained)
            paths += (retained,)
            if case == "replaced-path":
                lock_path.write_bytes(retained.read_bytes())
                lock_path.chmod(0o600)
            if case == "symlink":
                lock_path.symlink_to(foreign_lock)
        elif case == "foreign-home":
            proof = _s11_proof(foreign.fileno(), foreign.generation)
            pass_fds = (foreign.fileno(),)
        elif case == "wrong-generation":
            proof[_S11_GENERATION] = str(generation + 1)
        elif case == "service-marker":
            proof["GOBBY_SERVICE_LAUNCH"] = "1"
        elif case in {"wrong-parent", "wrong-role", "wrong-boot", "transitioning", "checksum"}:
            _s11_replace_record(lock_path, case)
        elif case in {"sibling", "replay"}:
            first = _s11_peer(pid_file, env=proof, pass_fds=pass_fds)
            stack.callback(first.communicate, timeout=_S11_DEADLINE)
            _s11_ready(first)
            if case == "replay":
                output, errors = first.communicate(timeout=_S11_DEADLINE)
                assert first.returncode == 0, (output, errors)
                must_stay_held = False
        elif case == "publication-failed":
            pid_file.mkdir()

        before = _s11_snapshot(paths)
        child = _s11_peer(pid_file, env=proof, pass_fds=pass_fds, relay=case == "descendant")
        stdout, stderr = child.communicate(timeout=_S11_DEADLINE)
        if case == "publication-failed":
            assert _s11_snapshot(paths) == (before[0], ("file", b""), *before[2:])
            probe = probe_daemon_lock(pid_file)
            assert probe.state is ProbeState.TRANSITIONING
            assert probe.pid is None
        else:
            assert _s11_snapshot(paths) == before
        if must_stay_held:
            _s11_assert_busy(retained)
        _s11_assert_busy(foreign_lock)
        _s11_refused(child, stdout, stderr)
        if case == "publication-failed":
            producer.release()
            acquired = claim_pid_file(pid_file, role="maintenance")
            assert acquired is not None
            acquired.release()


def _s11_replace_record(lock_path: Path, case: str) -> None:
    record = decode_record(lock_path.read_bytes())
    assert record is not None
    updates: dict[str, dict[str, object]] = {
        "wrong-parent": {"pid": 1},
        "wrong-role": {"role": "daemon", "state": "daemon"},
        "wrong-boot": {"boot_id": "boot:s11-other"},
        "transitioning": {"role": "transitioning", "state": "transitioning"},
        "checksum": {},
    }
    raw = encode_record(record | updates[case])
    if case == "checksum":
        raw = raw.replace(b'"maintenance"', b'"invalid"', 1)
    lock_path.write_bytes(raw)


def _s11_assert_rust_producer_detaches(pid_file: Path) -> None:
    producer = _s11_peer(pid_file, "produce")
    try:
        banner = _s11_ready(producer).split()
        assert _s11_line(producer) == b"producer barrier\n"
        _s11_assert_busy(_s11_lock_path(pid_file))
        record = decode_record(_s11_lock_path(pid_file).read_bytes())
        assert record is not None
        assert record["pid"] == int(banner[1])
        assert record["role"] == "daemon"
        assert record["generation"] == 2
        output, errors = producer.communicate(timeout=_S11_DEADLINE)
        assert producer.returncode == 0, (output, errors)
        acquired = claim_pid_file(pid_file)
        assert acquired is not None
        acquired.release()
    finally:
        producer.communicate(timeout=_S11_DEADLINE)


def _s11_assert_unrelated_presenter(pid_file: Path, paths: tuple[Path, ...]) -> None:
    holder = _s11_peer(pid_file, "maintenance")
    try:
        banner = _s11_ready(holder).split()
        before = _s11_snapshot(paths)
        child = _s11_peer(pid_file, env=_s11_proof(int(banner[2]), 1))
        stdout, stderr = child.communicate(timeout=_S11_DEADLINE)
        assert _s11_snapshot(paths) == before
        for lock in (paths[1], paths[3]):
            _s11_assert_busy(lock)
        _s11_refused(child, stdout, stderr)
    finally:
        output, errors = holder.communicate(timeout=_S11_DEADLINE)
        assert holder.returncode == 0, (output, errors)


def _s11_assert_maintenance_refused(pid_file: Path, label: str, *, lock_held: bool) -> None:
    lock_path = _s11_lock_path(pid_file)
    paths = (pid_file, lock_path, service_nonce_path(pid_file))
    before = _s11_snapshot(paths)
    attempt = _s11_peer(pid_file, "maintenance")
    output, errors = attempt.communicate(timeout=_S11_DEADLINE)
    assert _s11_snapshot(paths) == before
    if lock_held:
        _s11_assert_busy(lock_path)
    assert attempt.returncode != 0, (output, errors)
    assert output == b"", "a refused operation reached its effect"
    assert errors == f"Error: {label}\n".encode()


@_S11_UNIX
@pytest.mark.parametrize("incumbent", ["daemon", "maintenance", "reservation"])
def test_s11_maintenance_refuses_held_before_effects(tmp_path: Path, incumbent: str) -> None:
    pid_file = tmp_path / "gobby.pid"
    if incumbent == "reservation":
        reserve_service_start(pid_file, backend="launchd")
        try:
            _s11_assert_maintenance_refused(pid_file, "unverified", lock_held=False)
        finally:
            cancel_service_reservation(pid_file)
        return

    holder = _s11_peer(pid_file, incumbent)
    try:
        _s11_ready(holder)
        label = "verified_daemon" if incumbent == "daemon" else "unverified"
        _s11_assert_maintenance_refused(pid_file, label, lock_held=True)
    finally:
        output, errors = holder.communicate(timeout=_S11_DEADLINE)
        assert holder.returncode == 0, (output, errors)


@_S11_UNIX
@pytest.mark.parametrize(
    "record_kind", ["verified", "mismatched-pid", "unreadable", "transitioning"]
)
def test_s11_maintenance_distinguishes_verified_daemon_from_unknown(
    tmp_path: Path, record_kind: str
) -> None:
    pid_file = tmp_path / "gobby.pid"
    lock_path = _s11_lock_path(pid_file)
    holder = _s11_peer(pid_file)
    try:
        _s11_ready(holder)
        if record_kind == "unreadable":
            lock_path.write_bytes(b"\xff")
        elif record_kind != "verified":
            record = decode_record(lock_path.read_bytes())
            assert record is not None
            if record_kind == "transitioning":
                record["role"] = record["state"] = "transitioning"
            else:
                record["pid"] = os.getpid()
            lock_path.write_bytes(encode_record(record))
        label = "verified_daemon" if record_kind == "verified" else "unverified"
        _s11_assert_maintenance_refused(pid_file, label, lock_held=True)
    finally:
        output, errors = holder.communicate(timeout=_S11_DEADLINE)
        assert holder.returncode == 0, (output, errors)


@_S11_UNIX
@pytest.mark.parametrize("effect", ["success", "error", "expired-reservation"])
def test_s11_maintenance_holds_until_effect_returns(tmp_path: Path, effect: str) -> None:
    pid_file = tmp_path / "gobby.pid"
    lock_path = _s11_lock_path(pid_file)
    expected_generation = 1
    if effect == "expired-reservation":
        reserve_service_start(pid_file, backend="launchd")
        reserved = decode_record(lock_path.read_bytes())
        assert reserved is not None
        payload = reserved["reservation"]
        assert isinstance(payload, dict)
        expected_generation = reserved["generation"] + 1
        reserved["reservation"] = {**payload, "issued_at": 0.0}
        lock_path.write_bytes(encode_record(reserved))
        assert service_nonce_path(pid_file).is_file()

    mode = "maintenance-fail" if effect == "error" else "maintenance"
    holder = _s11_peer(pid_file, mode)
    try:
        _s11_ready(holder)
        assert not pid_file.exists()
        assert not service_nonce_path(pid_file).exists()
        raw = lock_path.read_bytes()
        acquired = decode_record(raw)
        assert acquired is not None
        assert acquired["role"] == acquired["state"] == "maintenance"
        assert acquired["pid"] == holder.pid
        assert acquired["generation"] == expected_generation
        assert acquired["reservation"] is None

        contender = _s11_peer(pid_file, "maintenance")
        output, errors = contender.communicate(timeout=_S11_DEADLINE)
        assert contender.returncode != 0, (output, errors)
        assert output == b""
        assert lock_path.read_bytes() == raw
        assert not pid_file.exists()
        _s11_assert_busy(lock_path)
    finally:
        output, errors = holder.communicate(timeout=_S11_DEADLINE)
    if effect == "error":
        assert holder.returncode != 0
        assert (output, errors) == (b"", b"Error: fixture effect failed\n")
    else:
        assert holder.returncode == 0, (output, errors)

    replacement = claim_pid_file(pid_file, role="maintenance")
    assert replacement is not None
    replacement.release()
    assert not pid_file.exists()


@_S11_UNIX
@pytest.mark.parametrize("mode", ["daemon", "reserve-service"])
@pytest.mark.parametrize("prior", ["zombie", "live", "unverified"])
def test_s11_daemon_and_reservation_admit_zombie_prior_pid(
    tmp_path: Path, mode: str, prior: str
) -> None:
    prior_home = tmp_path / "prior"
    prior_home.mkdir()
    prior_pid_file = prior_home / "gobby.pid"
    pid_file = tmp_path / "gobby.pid"
    lock_path = _s11_lock_path(pid_file)
    original = _s11_peer(prior_pid_file)
    try:
        _s11_ready(original)
        process = psutil.Process(original.pid)
        if prior == "zombie":
            assert original.stdin is not None
            original.stdin.write(b"release\n")
            original.stdin.flush()
            assert _s11_line(original) == b"", "original fixture did not exit cleanly"
            exited = os.waitid(os.P_PID, original.pid, os.WEXITED | os.WNOWAIT)
            assert exited is not None
            assert exited.si_status == 0
            assert process.status() == psutil.STATUS_ZOMBIE
        else:
            assert process.is_running()
            assert process.status() != psutil.STATUS_ZOMBIE

        pid_file.write_bytes(prior_pid_file.read_bytes())
        lock_path.touch(mode=0o600)
        if prior != "unverified":
            lock_path.write_bytes(_s11_lock_path(prior_pid_file).read_bytes())
        paths = (pid_file, lock_path, service_nonce_path(pid_file))
        before = _s11_snapshot(paths)
        # A zombie must remain unreaped until after the successor tests that PID.
        attempt = _s11_peer(pid_file, mode)
        output, errors = attempt.communicate(timeout=_S11_DEADLINE)
        if prior != "zombie":
            assert attempt.returncode != 0, (output, errors)
            assert output == b""
            assert _s11_snapshot(paths) == before
        else:
            assert attempt.returncode == 0, (output, errors)
            record = decode_record(lock_path.read_bytes())
            assert record is not None
            if mode == "reserve-service":
                assert output == b"reserved\n"
                assert record["state"] == "reservation"
                assert probe_daemon_lock(pid_file).state is ProbeState.LIVE_RESERVATION
                cancel_service_reservation(pid_file)
            else:
                assert output.startswith(b"ready ")
                assert record["state"] == "daemon"
                assert record["pid"] == attempt.pid
                assert int(pid_file.read_bytes()) == attempt.pid
    finally:
        output, errors = original.communicate(timeout=_S11_DEADLINE)
        assert original.returncode == 0, (output, errors)


def _s11_open_lock_fds(pid: int, lock_path: Path) -> set[int]:
    target = str(lock_path.resolve())
    return {entry.fd for entry in psutil.Process(pid).open_files() if entry.path == target}


@_S11_UNIX
@pytest.mark.parametrize(
    ("role", "relationship", "label"),
    [
        ("daemon", "same-path", b"held_by_this_process"),
        ("maintenance", "same-path", b"held_by_this_process"),
        ("daemon", "released", b"acquired"),
        ("maintenance", "other-path", b"acquired"),
    ],
)
def test_s11_maintenance_reuses_only_live_same_path_claim(
    tmp_path: Path, role: str, relationship: str, label: bytes
) -> None:
    pid_file = tmp_path / "gobby.pid"
    lock_path = _s11_lock_path(pid_file)
    held_path = pid_file
    if relationship == "other-path":
        other = tmp_path / "other"
        other.mkdir()
        held_path = other / "gobby.pid"
    held_lock = _s11_lock_path(held_path)

    child = _s11_peer(pid_file, "same-process", str(held_path), role, relationship)
    try:
        guard = _s11_line(child).split()
        assert len(guard) == 4 and guard[:2] == [b"guard", b"ready"]
        assert int(guard[2]) == child.pid
        initial_fds = _s11_open_lock_fds(child.pid, held_lock)
        assert initial_fds == (set() if relationship == "released" else {int(guard[3])})
        initial_pid = _s11_snapshot((pid_file,))
        initial_hold = _s11_snapshot((held_path, held_lock))
        assert child.stdin is not None
        child.stdin.write(b"admit\n")
        child.stdin.flush()
        ready = _s11_ready(child).split()
        assert ready[3:] == [label]
        assert _s11_snapshot((pid_file,)) == initial_pid
        assert _s11_open_lock_fds(child.pid, lock_path) == {int(ready[2])}
        if relationship != "released":
            assert _s11_snapshot((held_path, held_lock)) == initial_hold
            assert _s11_open_lock_fds(child.pid, held_lock) == initial_fds
            _s11_assert_busy(held_lock)
        if label == b"acquired":
            record = decode_record(lock_path.read_bytes())
            assert record is not None
            assert record["role"] == "maintenance"
            assert record["generation"] == (2 if relationship == "released" else 1)
            _s11_assert_busy(lock_path)
    finally:
        output, errors = child.communicate(timeout=_S11_DEADLINE)
    assert child.returncode == 0, (output, errors)


@pytest.mark.parametrize(
    ("error", "expected"),
    [(psutil.NoSuchProcess(12345), False), (psutil.AccessDenied(12345), True)],
)
def test_pid_liveness_preserves_permission_safety(error: psutil.Error, expected: bool) -> None:
    with patch("gobby.runner_pid_file.psutil.Process", side_effect=error):
        assert _pid_is_alive(12345) is expected


@pytest.mark.parametrize("pid", [0, -1])
def test_pid_liveness_rejects_invalid_owner(pid: int) -> None:
    assert not _pid_is_alive(pid)


@pytest.mark.skipif(os.name != "posix", reason="Rust flock capability is Unix-only")
def test_restart_claim_accepts_unreaped_native_owner(tmp_path: Path) -> None:
    """Restart must reclaim after owner exit, before its external parent reaps it."""
    peer = _rust_pid_claim_peer()
    assert peer.is_file(), "build the Rust pid_claim_fixture example before this focused test"
    pid_file = tmp_path / "gobby.pid"
    env = dict(os.environ)
    env.pop("GOBBY_SERVICE_LAUNCH", None)
    env.pop("GOBBY_SERVICE_NONCE", None)
    child = spawn.popen(
        [str(peer), str(pid_file), "daemon"],
        env=env,
        text=True,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    try:
        assert child.stdout is not None
        ready, _, _ = select.select([child.stdout], [], [], 10)
        assert ready, "Rust peer did not publish its claim"
        assert child.stdout.readline().split()[0] == "ready"
        assert probe_daemon_lock(pid_file).state is ProbeState.DAEMON
        assert child.stdin is not None
        child.stdin.write("release\n")
        child.stdin.flush()
        ready, _, _ = select.select([child.stdout], [], [], 10)
        assert ready, "Rust owner did not exit"
        assert child.stdout.read() == ""
        exited = os.waitid(os.P_PID, child.pid, os.WEXITED | os.WNOWAIT)
        assert exited is not None
        assert exited.si_status == 0
        assert psutil.Process(child.pid).status() == psutil.STATUS_ZOMBIE

        # Do not poll/wait/communicate until the successor has claimed ownership.
        assert pid_file.read_text().strip() == str(child.pid)
        os.kill(child.pid, 0)
        assert not _is_process_alive(child.pid)
        assert probe_daemon_lock(pid_file).state is ProbeState.ABSENT
        claim, error = admit_direct_start(pid_file)
        assert claim is not None, error
        try:
            assert error is None
            assert pid_file.read_text().strip() == str(os.getpid())
            assert probe_daemon_lock(pid_file).state is ProbeState.DAEMON
        finally:
            claim.release()
    finally:
        if child.poll() is None:
            child.kill()
        output, errors = child.communicate(timeout=10)
        assert child.returncode == 0, (output, errors)


@pytest.mark.parametrize("name", ["daemon_claim", "service_reservation"])
def test_pid_record_goldens_are_python_canonical(name: str) -> None:
    path = Path(__file__).parent / "fixtures/pid_file_records" / f"{name}.json"
    raw = path.read_bytes().rstrip(b"\n")
    record = decode_record(raw)
    assert record is not None
    assert encode_record(record) == raw
    assert record["generation"] == (7 if name == "daemon_claim" else 8)


@pytest.mark.skipif(os.name != "posix", reason="Rust flock capability is Unix-only")
@pytest.mark.parametrize("marker", ["1", "0", "true"])
def test_gdaemon_converts_python_reservation(tmp_path: Path, marker: str) -> None:
    peer = _rust_pid_claim_peer()
    assert peer.is_file(), "build the Rust pid_claim_fixture example before this focused test"
    pid_file = tmp_path / "雪-😀.pid"
    reserved = reserve_service_start(pid_file, backend="launchd")
    env = {**os.environ, "GOBBY_SERVICE_LAUNCH": marker, "GOBBY_SERVICE_NONCE": reserved.nonce_path}
    child = spawn.popen(
        [str(peer), str(pid_file)],
        env=env,
        text=True,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    try:
        if marker != "1":
            output, errors = child.communicate(timeout=10)
            assert child.returncode != 0, output
            assert "claim refused" in errors
            assert probe_daemon_lock(pid_file).state is ProbeState.LIVE_RESERVATION
            assert Path(reserved.nonce_path).read_text() == reserved.nonce
            return
        assert child.stdout is not None
        ready, _, _ = select.select([child.stdout], [], [], 10)
        assert ready, "Rust peer did not convert its reservation"
        assert child.stdout.readline().startswith("ready ")
        probe = probe_daemon_lock(pid_file)
        assert probe.state is ProbeState.DAEMON
        assert probe.pid == child.pid
        assert probe.generation == 2
        assert not Path(reserved.nonce_path).exists()
        record = decode_record(pid_file.with_name(f"{pid_file.name}.lock").read_bytes())
        assert record is not None
        if record["ack"] != {"status": "converted", "pid": child.pid, "nonce": reserved.nonce}:
            pytest.fail("Rust conversion acknowledgment must match the issued reservation")
        output, errors = child.communicate("release\n", timeout=10)
        assert child.returncode == 0, (output, errors)
    finally:
        if child.poll() is None:
            child.kill()
        child.communicate(timeout=10)
        cancel_service_reservation(pid_file)


@pytest.mark.skipif(os.name != "posix", reason="Rust flock capability is Unix-only")
@pytest.mark.parametrize(
    "generation,expected",
    [
        pytest.param("١", 1, id="unicode-digit"),
        pytest.param("+1", 1, id="plus"),
        pytest.param("1_0", 1, id="underscore"),
        pytest.param(" 1", 1, id="whitespace"),
        pytest.param("", 1, id="empty"),
        pytest.param("01", 1, id="leading-zero"),
        pytest.param("-0", 1, id="negative-zero"),
        pytest.param(-1, 1, id="negative-integer"),
        pytest.param("-1", 1, id="negative-string"),
        pytest.param(True, 1, id="true"),
        pytest.param(False, 1, id="false"),
        pytest.param(3.0, 1, id="float"),
        pytest.param(None, 1, id="null"),
        pytest.param([1], 1, id="array"),
        pytest.param(0, 1, id="zero"),
        pytest.param("0", 1, id="zero-string"),
        pytest.param(1, 2, id="positive"),
        pytest.param("10", 11, id="positive-string"),
        pytest.param(2**63 - 1, 2**63, id="i64-max"),
        pytest.param(2**63, 2**63 + 1, id="above-i64"),
        pytest.param(str(2**63), 2**63 + 1, id="above-i64-string"),
        pytest.param(10**100, 10**100 + 1, id="unbounded-integer"),
        pytest.param(str(10**100), 10**100 + 1, id="unbounded-string"),
    ],
)
def test_generation_contract_matches_gdaemon(
    tmp_path: Path, generation: object, expected: int
) -> None:
    """Canonical nonnegative decimal generations agree through actual claims."""
    assert next_generation({"generation": generation}) == expected
    peer = _rust_pid_claim_peer()
    assert peer.is_file(), "build the Rust pid_claim_fixture example first"
    pid_file = tmp_path / "gobby.pid"
    lock = pid_file.with_name("gobby.pid.lock")
    lock.write_bytes(
        encode_record(
            {"version": 1, "state": "maintenance", "role": "maintenance", "generation": generation}
        )
    )
    child = spawn.popen(
        [str(peer), str(pid_file), "maintenance"],
        text=True,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    try:
        output, errors = child.communicate("release\n", timeout=10)
        assert child.returncode == 0, (output, errors)
        assert output.startswith("ready ")
        result = decode_record(lock.read_bytes())
        assert result is not None
        assert result["generation"] == expected
    finally:
        if child.poll() is None:
            child.kill()
        child.communicate(timeout=10)


def test_canonical_generation_string_has_unbounded_magnitude() -> None:
    result = next_generation({"generation": "1" + "0" * 5000})
    assert result == 10**5000 + 1, "canonical generation lost magnitude at the runtime digit cap"


@pytest.mark.skipif(os.name != "posix", reason="Rust flock capability is Unix-only")
@pytest.mark.parametrize("string_generation", [False, True], ids=["integer", "string"])
def test_digit_cap_generation_roundtrip_matches_gdaemon(
    tmp_path: Path, string_generation: bool
) -> None:
    """Both readers increment a 5000-digit prior through a full decimal carry."""
    digit_limit = sys.get_int_max_str_digits()
    digits = "9" * 5000
    token = json.dumps(digits) if string_generation else digits
    body = '{"generation":' + token + ',"role":"maintenance","state":"maintenance","version":1}'
    checksum = hashlib.sha256(body.encode()).hexdigest()
    raw = ('{"checksum":"' + checksum + '",' + body[1:]).encode()
    prior = decode_record(raw)
    assert prior is not None
    assert encode_record(prior) == raw
    expected = 10**5000
    assert next_generation(prior) == expected
    python_record = {**prior, "generation": expected}
    python_raw = encode_record(python_record)
    decoded = decode_record(python_raw)
    assert decoded is not None
    assert decoded["generation"] == expected
    assert b'"generation":1' + b"0" * 5000 + b"," in python_raw

    peer = _rust_pid_claim_peer()
    assert peer.is_file(), "build the Rust pid_claim_fixture example first"
    pid_file = tmp_path / "gobby.pid"
    lock = pid_file.with_name("gobby.pid.lock")
    lock.write_bytes(raw)
    child = spawn.popen(
        [str(peer), str(pid_file), "maintenance"],
        text=True,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    try:
        output, errors = child.communicate("release\n", timeout=10)
        assert child.returncode == 0, (output, errors)
        assert output.startswith("ready ")
        rust_raw = lock.read_bytes()
        rust_record = decode_record(rust_raw)
        assert rust_record is not None
        assert rust_record["generation"] == expected
        assert encode_record(rust_record) == rust_raw
        assert sys.get_int_max_str_digits() == digit_limit
    finally:
        if child.poll() is None:
            child.kill()
        child.communicate(timeout=10)


@pytest.mark.skipif(os.name != "posix", reason="Rust fixture peer is Unix-only")
@pytest.mark.parametrize("name", ["daemon_claim", "service_reservation"])
def test_gdaemon_reads_pid_record_without_mutation(tmp_path: Path, name: str) -> None:
    raw = (Path(__file__).parent / "fixtures" / "pid_file_records" / f"{name}.json").read_bytes()
    expected = decode_record(raw)
    assert expected is not None
    path = tmp_path / "gobby.pid.lock"
    path.write_bytes(raw)
    result = spawn.run(
        [str(_rust_pid_claim_peer()), str(path), "read-record"],
        input="",
        capture_output=True,
        text=True,
        timeout=10,
    )
    assert result.returncode == 0, result.stderr
    assert result.stdout.strip() == f"pid {expected['pid']} generation {expected['generation']}"
    assert path.read_bytes() == raw
    assert list(tmp_path.iterdir()) == [path]


def _cli_runtime() -> CliRunner:
    return CliRunner()


def test_claim_pid_file_refuses_to_overwrite_live_pid(tmp_path: Path) -> None:
    pid_file = tmp_path / "gobby.pid"
    pid_file.write_text("4242")

    with patch("gobby.runner_pid_file._pid_is_alive", return_value=True):
        claim = claim_pid_file(pid_file)

    assert claim is None
    assert pid_file.read_text() == "4242"


def test_second_pid_claim_preserves_winners_record(tmp_path: Path) -> None:
    pid_file = tmp_path / "gobby.pid"
    winner = claim_pid_file(pid_file)

    assert winner is not None
    try:
        loser = claim_pid_file(pid_file)
        assert loser is None
        assert pid_file.read_text() == str(os.getpid())
    finally:
        winner.release()


def test_claim_records_owner_pid_in_lock_file(tmp_path: Path) -> None:
    pid_file = tmp_path / "gobby.pid"
    claim = claim_pid_file(pid_file)

    assert claim is not None
    try:
        record = json.loads((tmp_path / "gobby.pid.lock").read_text())
        assert record["pid"] == os.getpid()
        assert record["role"] == "daemon"
    finally:
        claim.release()


def test_probe_daemon_lock_returns_absent_when_free(tmp_path: Path) -> None:
    pid_file = tmp_path / "gobby.pid"

    assert probe_daemon_lock(pid_file).state is ProbeState.ABSENT

    claim = claim_pid_file(pid_file)
    assert claim is not None
    claim.release()
    assert probe_daemon_lock(pid_file).state is ProbeState.ABSENT


def test_probe_daemon_lock_reads_held_lock_without_write_access(tmp_path: Path) -> None:
    pid_file = tmp_path / "gobby.pid"
    claim = claim_pid_file(pid_file)
    assert claim is not None
    real_open = os.open

    def deny_writable_open(path: str | os.PathLike[str], flags: int, *args: int) -> int:
        if flags & (os.O_WRONLY | os.O_RDWR):
            raise PermissionError(f"sandbox denies writing {path}")
        return real_open(path, flags, *args)

    with patch("gobby.runner_pid_file.os.open", side_effect=deny_writable_open):
        try:
            probe = probe_daemon_lock(pid_file)
            assert probe.state is ProbeState.DAEMON
            assert probe.pid == os.getpid()
        finally:
            claim.release()
        assert probe_daemon_lock(pid_file).state is ProbeState.ABSENT


def test_probe_daemon_lock_reports_owner_while_held(tmp_path: Path) -> None:
    pid_file = tmp_path / "gobby.pid"
    claim = claim_pid_file(pid_file)

    assert claim is not None
    try:
        probe = probe_daemon_lock(pid_file)
        assert probe.state is ProbeState.DAEMON
        assert probe.pid == os.getpid()
    finally:
        claim.release()


async def test_run_gobby_contention_returns_before_runner_construction(
    tmp_path: Path,
    caplog: pytest.LogCaptureFixture,
    contention_bootstrap: Path,
) -> None:
    """A losing daemon returns before any mutable subsystem is constructed."""
    with (
        patch("gobby.cli.utils.get_gobby_home", return_value=tmp_path),
        patch("gobby.runner_pid_file.claim_pid_file", return_value=None),
        patch("gobby.runner_pid_file.probe_daemon_lock", return_value=_daemon_probe()),
        patch("gobby.runner.GobbyRunner") as runner_cls,
        patch(
            "gobby.providers.version_gate.probe_and_publish_agy_support",
            new_callable=AsyncMock,
        ) as probe,
        caplog.at_level(logging.INFO, logger="gobby.runner"),
    ):
        await run_gobby(config_path=contention_bootstrap)

    runner_cls.assert_not_called()
    probe.assert_not_called()
    assert "4242" in caplog.text
    assert "exiting cleanly" in caplog.text


def test_main_preserves_native_pid_claim(tmp_path: Path) -> None:
    """Backend entry leaves its native owner's singleton and PID untouched."""
    pid_file = tmp_path / "gobby.pid"
    claim = claim_pid_file(pid_file)
    assert claim is not None
    original = pid_file.read_bytes()
    worker_boot = WorkerBoot(channel_fd=3, fencing_epoch=1, credential="test-worker")
    observed: list[tuple[Path | None, bool, WorkerBoot | None]] = []

    async def record_start(
        config_path: Path | None = None, verbose: bool = False, worker: WorkerBoot | None = None
    ) -> None:
        observed.append((config_path, verbose, worker))

    try:
        with (
            patch("gobby.worker.channel.take_worker_boot", return_value=worker_boot),
            patch("gobby.runner.run_gobby", new=record_start),
        ):
            main()
        assert observed == [(None, False, worker_boot)]
        assert pid_file.read_bytes() == original
        assert probe_daemon_lock(pid_file).state is ProbeState.DAEMON
        assert claim_pid_file(pid_file) is None
    finally:
        claim.release()
    assert probe_daemon_lock(pid_file).state is ProbeState.ABSENT


@pytest.mark.asyncio
async def test_serve_failure_cleans_up_and_exits_zero_when_winner_is_healthy(
    mock_config: MagicMock,
    tmp_path: Path,
    caplog: pytest.LogCaptureFixture,
) -> None:
    patches = create_base_patches(mock_config=mock_config)
    pid_file = tmp_path / "gobby.pid"
    cleanup_pid_file = MagicMock(side_effect=lambda: pid_file.unlink(missing_ok=True))
    shutdown = AsyncMock()

    async def run_cleanup(*_args: object, **kwargs: object) -> None:
        cleanup = kwargs["cleanup_pid_file"]
        assert callable(cleanup)
        cleanup()

    shutdown.side_effect = run_cleanup
    with ExitStack() as stack:
        [stack.enter_context(item) for item in patches]
        stack.enter_context(patch("gobby.cli.utils.get_gobby_home", return_value=tmp_path))
        stack.enter_context(patch("gobby.runner_maintenance.cleanup_pid_file", cleanup_pid_file))
        stack.enter_context(patch("gobby.runner_maintenance.setup_signal_handlers"))
        stack.enter_context(patch.object(runner_lifecycle, "_init_subsystems", AsyncMock()))
        stack.enter_context(patch.object(runner_lifecycle, "_start_periodic_tasks"))
        stack.enter_context(patch.object(runner_lifecycle, "shutdown_daemon_services", shutdown))
        stack.enter_context(patch("gobby.runner._healthy_daemon_running", return_value=True))
        stack.enter_context(patch("uvicorn.Config"))
        server_class = stack.enter_context(patch("uvicorn.Server"))
        stack.enter_context(
            patch(
                "gobby.servers.uvicorn_shutdown.install_uvicorn_shutdown_filter",
                return_value=MagicMock(),
            )
        )
        stack.enter_context(patch("gobby.servers.uvicorn_shutdown.remove_uvicorn_shutdown_filter"))

        server = SimpleNamespace(started=False, serve=AsyncMock(side_effect=SystemExit(1)))
        server_class.return_value = server
        runner = GobbyRunner()

        with caplog.at_level(logging.ERROR, logger="gobby.runner_lifecycle"):
            await runner.run(ownership_resolution=FailOpenPidOwnership("test"))

    shutdown.assert_awaited_once()
    cleanup_pid_file.assert_called_once()
    assert runner._shutdown_requested is True
    assert "HTTP server failed before binding (SystemExit(1))" in caplog.text
    assert "requesting daemon shutdown" in caplog.text
    assert not pid_file.exists()


def test_ownership_parameters_have_no_default() -> None:
    """Plan 1.4.19-1.4.21 witness: ownership must be resolved before construction,
    so neither entry point may offer a defaulted ownership parameter."""
    import inspect

    from gobby.runner import GobbyRunner
    from gobby.runner_lifecycle import run_daemon

    run_param = inspect.signature(GobbyRunner.run).parameters["ownership_resolution"]
    daemon_param = inspect.signature(run_daemon).parameters["ownership_resolution"]
    assert run_param.default is inspect.Parameter.empty
    assert daemon_param.default is inspect.Parameter.empty
    assert run_param.kind is inspect.Parameter.KEYWORD_ONLY
    assert daemon_param.kind is inspect.Parameter.KEYWORD_ONLY


class TestRoleBearingClaim:
    def test_default_role_is_daemon(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        claim = claim_pid_file(pid_file)
        assert claim is not None
        try:
            assert claim.role == "daemon"
            probe = probe_daemon_lock(pid_file)
            assert probe.state is ProbeState.DAEMON
            assert probe.role == "daemon"
        finally:
            claim.release()

    def test_maintenance_claim_is_not_daemon(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        claim = claim_pid_file(pid_file, role="maintenance")
        assert claim is not None
        try:
            assert claim.role == "maintenance"
            probe = probe_daemon_lock(pid_file)
            assert probe.state is ProbeState.MAINTENANCE
            assert probe.pid == os.getpid()
            assert probe.is_live_daemon() is False
        finally:
            claim.release()

    def test_daemon_and_maintenance_are_exclusive(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        winner = claim_pid_file(pid_file, role="maintenance")
        assert winner is not None
        try:
            assert claim_pid_file(pid_file, role="daemon") is None
            assert claim_pid_file(pid_file, role="maintenance") is None
        finally:
            winner.release()


class TestServiceReservation:
    def test_reserve_writes_owner_only_nonce_and_live_probe(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        reservation = reserve_service_start(pid_file, backend="launchd")
        nonce = Path(reservation.nonce_path)
        assert nonce.is_file()
        assert stat.S_IMODE(nonce.stat().st_mode) == 0o600
        probe = probe_daemon_lock(pid_file)
        assert probe.state is ProbeState.LIVE_RESERVATION
        assert probe.reservation is not None
        assert probe.reservation.backend == "launchd"
        assert claim_pid_file(pid_file, role="maintenance") is None
        assert claim_pid_file(pid_file, role="daemon") is None

    def test_convert_matching_nonce_becomes_daemon(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        reservation = reserve_service_start(pid_file, backend="systemd")
        with patch.dict(
            os.environ,
            {
                "GOBBY_SERVICE_LAUNCH": "1",
                "GOBBY_SERVICE_NONCE": reservation.nonce_path,
            },
            clear=False,
        ):
            claim = convert_or_acquire_service_claim(pid_file)
        assert claim.role == "daemon"
        try:
            probe = probe_daemon_lock(pid_file)
            assert probe.state is ProbeState.DAEMON
            assert not Path(reservation.nonce_path).exists()
        finally:
            claim.release()

    def test_mismatched_nonce_refuses_and_leaves_reservation(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        reservation = reserve_service_start(pid_file, backend="windows")
        other = tmp_path / "other.nonce"
        other.write_text("not-the-nonce", encoding="utf-8")
        with (
            patch.dict(
                os.environ,
                {"GOBBY_SERVICE_LAUNCH": "1", "GOBBY_SERVICE_NONCE": str(other)},
                clear=False,
            ),
            pytest.raises(SingletonReservationError),
        ):
            convert_or_acquire_service_claim(pid_file)
        probe = probe_daemon_lock(pid_file)
        assert probe.state is ProbeState.LIVE_RESERVATION
        assert Path(reservation.nonce_path).is_file()

    def test_missing_nonce_with_live_reservation_refuses(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        reservation = reserve_service_start(pid_file, backend="launchd")
        Path(reservation.nonce_path).unlink()
        with (
            patch.dict(
                os.environ,
                {
                    "GOBBY_SERVICE_LAUNCH": "1",
                    "GOBBY_SERVICE_NONCE": reservation.nonce_path,
                },
                clear=False,
            ),
            pytest.raises(SingletonReservationError),
        ):
            convert_or_acquire_service_claim(pid_file)
        assert probe_daemon_lock(pid_file).state is ProbeState.LIVE_RESERVATION

    def test_replay_consumed_nonce_fails(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        reservation = reserve_service_start(pid_file, backend="launchd")
        env = {
            "GOBBY_SERVICE_LAUNCH": "1",
            "GOBBY_SERVICE_NONCE": reservation.nonce_path,
        }
        with patch.dict(os.environ, env, clear=False):
            claim = convert_or_acquire_service_claim(pid_file)
        claim.release()
        Path(reservation.nonce_path).write_text(reservation.nonce, encoding="utf-8")
        with patch.dict(os.environ, env, clear=False), pytest.raises(SingletonReservationError):
            convert_or_acquire_service_claim(pid_file)
        assert probe_daemon_lock(pid_file).state is ProbeState.ABSENT

    def test_marked_runner_without_reservation_direct_acquires(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        missing = service_nonce_path(pid_file)
        with patch.dict(
            os.environ,
            {"GOBBY_SERVICE_LAUNCH": "1", "GOBBY_SERVICE_NONCE": str(missing)},
            clear=False,
        ):
            claim = convert_or_acquire_service_claim(pid_file)
        assert claim.role == "daemon"
        try:
            assert probe_daemon_lock(pid_file).state is ProbeState.DAEMON
            assert not missing.exists()
        finally:
            claim.release()

    def test_unmarked_runner_does_not_take_service_branch(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        reservation = reserve_service_start(pid_file, backend="launchd")
        with patch.dict(os.environ, {"GOBBY_SERVICE_NONCE": reservation.nonce_path}, clear=False):
            os.environ.pop("GOBBY_SERVICE_LAUNCH", None)
            assert claim_pid_file(pid_file) is None
        assert probe_daemon_lock(pid_file).state is ProbeState.LIVE_RESERVATION
        assert Path(reservation.nonce_path).is_file()

    def test_expired_reservation_is_cleared_before_admission(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        reservation = reserve_service_start(pid_file, backend="launchd")
        with patch("gobby.runner_pid_record.time.time", return_value=reservation.issued_at + 31):
            claim = claim_pid_file(pid_file, role="maintenance")
        assert claim is not None
        try:
            assert probe_daemon_lock(pid_file).state is ProbeState.MAINTENANCE
            assert not Path(reservation.nonce_path).exists()
        finally:
            claim.release()

    def test_previous_boot_reservation_is_cleared(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        reservation = reserve_service_start(pid_file, backend="systemd")
        with patch("gobby.runner_pid_record.current_boot_id", return_value="other-boot"):
            claim = claim_pid_file(pid_file, role="daemon")
        assert claim is not None
        try:
            assert not Path(reservation.nonce_path).exists()
        finally:
            claim.release()

    def test_cleanup_does_not_delete_unrelated_nonce(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        reservation = reserve_service_start(pid_file, backend="launchd")
        stranger = tmp_path / "stranger.nonce"
        stranger.write_text("keep-me", encoding="utf-8")
        with patch("gobby.runner_pid_record.time.time", return_value=reservation.issued_at + 31):
            claim = claim_pid_file(pid_file)
        assert claim is not None
        claim.release()
        assert stranger.read_text(encoding="utf-8") == "keep-me"
        assert not Path(reservation.nonce_path).exists()

    def test_tampered_nonce_refuses_consume_and_keeps_file(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        reservation = reserve_service_start(pid_file, backend="launchd")
        Path(reservation.nonce_path).write_text("tampered", encoding="utf-8")
        with (
            patch.dict(
                os.environ,
                {
                    "GOBBY_SERVICE_LAUNCH": "1",
                    "GOBBY_SERVICE_NONCE": reservation.nonce_path,
                },
                clear=False,
            ),
            pytest.raises(SingletonReservationError),
        ):
            convert_or_acquire_service_claim(pid_file)
        assert Path(reservation.nonce_path).read_text(encoding="utf-8") == "tampered"
        assert probe_daemon_lock(pid_file).state is ProbeState.LIVE_RESERVATION

    def test_fresh_nonce_succeeds_after_parent_crash_cleanup(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        first = reserve_service_start(pid_file, backend="launchd")
        with patch("gobby.runner_pid_record.time.time", return_value=first.issued_at + 31):
            second = reserve_service_start(pid_file, backend="launchd")
        assert second.nonce != first.nonce
        assert Path(second.nonce_path).is_file()
        assert probe_daemon_lock(pid_file).state is ProbeState.LIVE_RESERVATION

    def test_second_reserve_refuses_while_live(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        reserve_service_start(pid_file, backend="launchd")
        with pytest.raises(SingletonReservationError):
            reserve_service_start(pid_file, backend="launchd")

    def test_second_reserve_refuses_when_issuer_pid_is_dead(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        with patch("gobby.runner_pid_file.os.getpid", return_value=999_999):
            reserve_service_start(pid_file, backend="launchd")
        with (
            patch("gobby.runner_pid_file._pid_is_alive", return_value=False),
            pytest.raises(SingletonReservationError),
        ):
            reserve_service_start(pid_file, backend="launchd")

    def test_convert_succeeds_when_issuer_exits_before_claim(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        with patch("gobby.runner_pid_file.os.getpid", return_value=999_999):
            reservation = reserve_service_start(pid_file, backend="systemd")
        with (
            patch("gobby.runner_pid_file._pid_is_alive", return_value=False),
            patch.dict(
                os.environ,
                {
                    "GOBBY_SERVICE_LAUNCH": "1",
                    "GOBBY_SERVICE_NONCE": reservation.nonce_path,
                },
                clear=False,
            ),
        ):
            claim = convert_or_acquire_service_claim(pid_file)
        assert claim.role == "daemon"
        try:
            assert probe_daemon_lock(pid_file).state is ProbeState.DAEMON
        finally:
            claim.release()

    def test_probe_reports_stale_reservation_without_clearing(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        reservation = reserve_service_start(pid_file, backend="windows")
        with patch("gobby.runner_pid_record.time.time", return_value=reservation.issued_at + 31):
            probe = probe_daemon_lock(pid_file)
        assert probe.state is ProbeState.STALE_RESERVATION
        assert Path(reservation.nonce_path).is_file()


class TestTransitioningAndFailures:
    def test_torn_record_is_transitioning(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        lock_path = pid_file.with_name(f"{pid_file.name}.lock")
        lock_path.write_text("{not-json", encoding="utf-8")
        probe = probe_daemon_lock(pid_file)
        assert probe.state is ProbeState.TRANSITIONING

    def test_probe_reports_transitioning_while_lock_held_before_publish(
        self, tmp_path: Path
    ) -> None:
        from gobby.runner_pid_file import _lock_file, _unlock_file
        from gobby.runner_pid_record import write_transitioning_record

        pid_file = tmp_path / "gobby.pid"
        lock_path = pid_file.with_name(f"{pid_file.name}.lock")
        lock_fd = os.open(lock_path, os.O_RDWR | os.O_CREAT, 0o600)
        started = threading.Event()
        release = threading.Event()

        def holder() -> None:
            _lock_file(lock_fd)
            write_transitioning_record(lock_fd, generation=1)
            started.set()
            release.wait(timeout=5)
            _unlock_file(lock_fd)

        thread = threading.Thread(target=holder)
        thread.start()
        assert started.wait(timeout=5)
        try:
            assert probe_daemon_lock(pid_file).state is ProbeState.TRANSITIONING
        finally:
            release.set()
            thread.join(timeout=5)
            os.close(lock_fd)

    def test_open_failure_raises_typed_error(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        with (
            patch("gobby.runner_pid_file.os.open", side_effect=OSError("denied")),
            pytest.raises(SingletonOpenError),
        ):
            claim_pid_file(pid_file)

    def test_fsync_failure_raises_and_releases(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        with (
            patch("gobby.runner_pid_record.os.fsync", side_effect=OSError("disk")),
            pytest.raises((SingletonFsyncError, SingletonRecordError)),
        ):
            claim_pid_file(pid_file)
        assert probe_daemon_lock(pid_file).state is ProbeState.ABSENT

    async def test_run_gobby_does_not_convert_lock_failure_to_fail_open(
        self, tmp_path: Path, contention_bootstrap: Path
    ) -> None:
        with (
            patch("gobby.cli.utils.get_gobby_home", return_value=tmp_path),
            patch(
                "gobby.runner_pid_file.claim_pid_file",
                side_effect=SingletonOpenError("denied"),
            ),
            patch("gobby.runner.GobbyRunner") as runner_cls,
            pytest.raises(SingletonOpenError),
        ):
            await run_gobby(config_path=contention_bootstrap)
        runner_cls.assert_not_called()


class TestInheritedClaim:
    def test_adopt_inherited_fd_does_not_open_second_claim(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        parent = claim_pid_file(pid_file)
        assert parent is not None
        env = parent.inherit_environment()
        adopted = adopt_inherited_claim(pid_file, env=env)
        assert adopted is not None
        try:
            assert claim_pid_file(pid_file) is None
            assert probe_daemon_lock(pid_file).state is ProbeState.DAEMON
        finally:
            adopted.release()

    def test_spawned_child_does_not_hold_the_adopted_lock(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        parent = claim_pid_file(pid_file)
        assert parent is not None
        # gobby start hands the lock over through pass_fds, which leaves it inheritable.
        os.set_inheritable(parent.fileno(), True)
        adopted = adopt_inherited_claim(pid_file, env=parent.inherit_environment())
        assert adopted is not None
        child = spawn.popen(
            [sys.executable, "-c", "import sys; sys.stdin.read()"], stdin=subprocess.PIPE
        )
        try:
            # A crash closes the lock without unlocking it; the child is still running.
            adopted.detach()
            successor = claim_pid_file(pid_file)
            assert successor is not None
            successor.release()
        finally:
            child.communicate(b"")


class TestStartStopBarriers:
    @pytest.fixture(autouse=True)
    def activation_preflight(self, monkeypatch: pytest.MonkeyPatch) -> None:
        # These tests exercise singleton barriers after activation preflight.
        monkeypatch.setattr(
            "gobby.releases.activation.agent_activation_refusal", lambda _operation: None
        )
        monkeypatch.setattr(
            "gobby.storage.schema_divergence.binary_set_apply_refusal", lambda *_args: None
        )

    def test_start_refuses_maintenance_before_services(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        claim = claim_pid_file(pid_file, role="maintenance")
        assert claim is not None
        services = MagicMock()
        runtime = MagicMock()
        try:
            with (
                patch("gobby.cli.daemon_start.get_gobby_home", return_value=tmp_path),
                patch("gobby.cli.daemon_start._start_dependency_errors", return_value=[]),
                patch("gobby.cli.daemon_start._services_start", services),
                patch("gobby.cli.runtime.get_cli_runtime", runtime),
                patch(
                    "gobby.cli.daemon_start.get_service_status", return_value={"installed": False}
                ),
            ):
                result = _cli_runtime().invoke(start, [])
        finally:
            claim.release()
        assert result.exit_code == 1
        assert "maintenance" in result.output.lower()
        services.assert_not_called()
        runtime.assert_not_called()

    def test_start_refuses_live_reservation_before_services(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        reserve_service_start(pid_file, backend="launchd")
        services = MagicMock()
        with (
            patch("gobby.cli.daemon_start.get_gobby_home", return_value=tmp_path),
            patch("gobby.cli.daemon_start._start_dependency_errors", return_value=[]),
            patch("gobby.cli.daemon_start._services_start", services),
            patch("gobby.cli.runtime.get_cli_runtime") as runtime,
        ):
            result = _cli_runtime().invoke(start, [])
        assert result.exit_code == 1
        assert "reservation" in result.output.lower()
        services.assert_not_called()
        runtime.assert_not_called()

    def test_direct_start_transfers_native_reservation(self, tmp_path: Path) -> None:
        services = MagicMock(return_value=ServiceStartResult("skipped", "no compose"))
        process = MagicMock(pid=4242, poll=MagicMock(return_value=None))
        config = MagicMock()
        config.daemon_port = 60888
        config.websocket.port = 60889
        config.bind_host = "127.0.0.1"
        config.logging = LoggingSettings(dir=str(tmp_path / "logs"))
        config.ui.enabled = False
        # Both sandbox flags gate the real SRT preflight in `gobby start` (#21034).
        config.agent_sandbox.enabled = False
        config.web_chat_sandbox.enabled = False
        runtime = CliRuntime(config_file=None, config=config)
        with (
            patch("gobby.cli.daemon_start.get_gobby_home", return_value=tmp_path),
            patch("gobby.cli.daemon_start._start_dependency_errors", return_value=[]),
            patch("gobby.cli.daemon_start._services_start", services),
            patch("gobby.cli.runtime.get_cli_runtime", return_value=runtime),
            patch("gobby.cli.daemon_start.get_service_status", return_value={"installed": False}),
            patch("gobby.cli.daemon_start.init_local_storage", return_value=MagicMock()),
            patch("gobby.cli.daemon_start.is_port_available", return_value=True),
            # The binary-set probe and boot-id lookup shell out; neither may see the fake Popen.
            patch("gobby.storage.schema_divergence.binary_set_apply_refusal", return_value=None),
            patch("gobby.runner_pid_record.current_boot_id", return_value="boot-test"),
            patch("gobby.runner_pid_file.current_boot_id", return_value="boot-test"),
            patch("gobby.cli.daemon_start.subprocess.Popen", return_value=process) as popen,
            patch("gobby.cli.daemon_start._wait_for_daemon_health", return_value=0.1),
            patch("gobby.cli.daemon_start._poll_startup_progress", return_value=True),
            patch("gobby.cli.daemon_start._reconcile_exposures"),
            patch("gobby.cli.daemon_start.has_auth_env", return_value=True),
            patch("gobby.cli.daemon_lifecycle.time.sleep"),
        ):
            (tmp_path / "logs").mkdir()
            result = _cli_runtime().invoke(start, [])
        assert result.exit_code == 0
        assert (tmp_path / "logs" / "runtime.log").is_file()
        kwargs = popen.call_args.kwargs
        assert "GOBBY_SINGLETON_LOCK_FD" not in kwargs["env"]
        assert kwargs["env"]["GOBBY_SERVICE_LAUNCH"] == "1"
        assert kwargs["env"]["GOBBY_SERVICE_NONCE"]
        assert kwargs["env"]["GOBBY_BACKEND_COMMAND"]
        assert not kwargs.get("pass_fds")

    def test_do_stop_refuses_maintenance_before_runtime(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        claim = claim_pid_file(pid_file, role="maintenance")
        assert claim is not None
        ctx = MagicMock()
        try:
            with (
                patch("gobby.cli.daemon_lifecycle.get_gobby_home", return_value=tmp_path),
                patch("gobby.cli.runtime.get_cli_runtime") as runtime,
                patch("gobby.cli.daemon_lifecycle.get_service_status") as svc,
                patch("gobby.cli.daemon_lifecycle.stop_daemon_util") as stop_util,
            ):
                ok = _do_stop(ctx, docker_flag=False)
        finally:
            claim.release()
        assert ok is False
        runtime.assert_not_called()
        svc.assert_not_called()
        stop_util.assert_not_called()

    def test_do_stop_cancels_live_reservation(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        reservation = reserve_service_start(pid_file, backend="launchd")
        ctx = MagicMock()
        with (
            patch("gobby.cli.daemon_lifecycle.get_gobby_home", return_value=tmp_path),
            patch("gobby.cli.runtime.get_cli_runtime") as runtime,
            patch("gobby.cli.daemon_lifecycle.get_service_status") as svc,
            patch("gobby.cli.daemon_lifecycle.stop_daemon_util") as stop_util,
        ):
            ok = _do_stop(ctx, docker_flag=False)
        assert ok is True
        runtime.assert_not_called()
        svc.assert_not_called()
        stop_util.assert_not_called()
        assert probe_daemon_lock(pid_file).state is ProbeState.ABSENT
        assert not Path(reservation.nonce_path).exists()

    def test_cancel_reservation_is_idempotent_after_clear(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        reserve_service_start(pid_file, backend="systemd")
        first = cancel_service_reservation(pid_file)
        second = cancel_service_reservation(pid_file)
        assert first.state is ProbeState.ABSENT
        assert second.state is ProbeState.ABSENT


class TestRunGobbyMaintenanceContention:
    async def test_run_gobby_treats_maintenance_as_contention(
        self, tmp_path: Path, caplog: pytest.LogCaptureFixture, contention_bootstrap: Path
    ) -> None:
        probe = SingletonProbe(state=ProbeState.MAINTENANCE, pid=99, role="maintenance")
        with (
            patch("gobby.cli.utils.get_gobby_home", return_value=tmp_path),
            patch("gobby.runner_pid_file.claim_pid_file", return_value=None),
            patch("gobby.runner_pid_file.probe_daemon_lock", return_value=probe),
            patch("gobby.runner.GobbyRunner") as runner_cls,
            patch(
                "gobby.providers.version_gate.probe_and_publish_agy_support",
                new_callable=AsyncMock,
            ) as version_probe,
            caplog.at_level(logging.INFO, logger="gobby.runner"),
        ):
            await run_gobby(config_path=contention_bootstrap)
        runner_cls.assert_not_called()
        version_probe.assert_not_called()
        assert "maintenance" in caplog.text.lower()
        assert "live daemon" not in caplog.text.lower()
