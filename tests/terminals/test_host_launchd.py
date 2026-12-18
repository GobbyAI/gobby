"""The gterm host as a per-user launchd job (macOS), through a fake launchctl only."""

from __future__ import annotations

import logging
import os
import plistlib
import stat
import subprocess
import sys
from collections.abc import Sequence
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, cast
from unittest.mock import AsyncMock, MagicMock, patch

import pytest

from gobby.config.terminal_host import TerminalHostConfig
from gobby.config.terminals import TerminalConfig
from gobby.terminals import host_launchd
from gobby.terminals.host_launchd import (
    LABEL_PREFIX,
    LAUNCHCTL_PATH,
    LaunchdBootstrapError,
    LaunchdHostJob,
    LaunchdHostLiveError,
    LaunchdRefusedError,
    bootout_exited_job,
    job_label,
    job_state,
    label_for_resolved,
    launch_host_job,
    platform_runner,
    plist_bytes,
    prepare_launchd_dir,
    system_runner,
    write_plist,
)
from gobby.terminals.host_manager import TerminalHostManager

pytestmark = pytest.mark.unit

UID = os.getuid()
SENTINEL_NAME = "GOBBY_TEST_LAUNCHD_SECRET_NAME"
SENTINEL_VALUE = "sentinel-value-9f3e"
# Shared with the Rust suite: the same literal path gives the same label.
VECTOR_PATH = "/Users/example/.gobby"
VECTOR_LABEL = "com.gobby.gterm.dec92b24c657"

# Modeled on real `launchctl list <label>` output for a running job.
RUNNING_LISTING = """{
\t"StandardOutPath" = "/example/logs/gterm.log";
\t"LimitLoadToSessionType" = "Aqua";
\t"StandardErrorPath" = "/example/logs/gterm.log";
\t"Label" = "%(label)s";
\t"OnDemand" = true;
\t"LastExitStatus" = 0;
\t"PID" = %(pid)d;
\t"Program" = "/example/bin/gterm";
};
"""
STOPPED_LISTING = """{
\t"LimitLoadToSessionType" = "Aqua";
\t"Label" = "%(label)s";
\t"OnDemand" = true;
\t"LastExitStatus" = %(status)d;
\t"Program" = "/example/bin/gterm";
};
"""


@dataclass
class PlistSnapshot:
    mode: int
    data: dict[str, Any]


@dataclass
class FakeLaunchctl:
    """Answers launchctl argv from in-memory state; never runs a process."""

    loaded: bool = False
    pid: int | None = None
    last_exit_status: int = 0
    bootstrap_status: int = 0
    bootstrap_stderr: str = ""
    bootstrap_pid: int = 4242
    timeout_on: str | None = None
    calls: list[list[str]] = field(default_factory=list)
    snapshots: list[PlistSnapshot] = field(default_factory=list)

    def __call__(self, argv: Sequence[str]) -> subprocess.CompletedProcess[str]:
        args = list(argv)
        self.calls.append(args)
        verb = args[1]
        if verb == self.timeout_on:
            raise subprocess.TimeoutExpired(args, host_launchd.LAUNCHCTL_TIMEOUT_SECONDS)
        if verb == "list":
            return self._list(args)
        if verb == "bootstrap":
            return self._bootstrap(args)
        if verb == "bootout":
            self.loaded = False
            self.pid = None
            return subprocess.CompletedProcess(args, 0, "", "")
        raise AssertionError(f"unexpected launchctl verb {verb!r}")

    def _list(self, args: list[str]) -> subprocess.CompletedProcess[str]:
        label = args[2]
        if not self.loaded:
            return subprocess.CompletedProcess(
                args, 113, "", f'Could not find service "{label}" in domain for port\n'
            )
        if self.pid is not None:
            out = RUNNING_LISTING % {"label": label, "pid": self.pid}
        else:
            out = STOPPED_LISTING % {"label": label, "status": self.last_exit_status}
        return subprocess.CompletedProcess(args, 0, out, "")

    def _bootstrap(self, args: list[str]) -> subprocess.CompletedProcess[str]:
        path = Path(args[3])
        self.snapshots.append(
            PlistSnapshot(
                mode=stat.S_IMODE(path.lstat().st_mode),
                data=plistlib.loads(path.read_bytes()),
            )
        )
        if self.bootstrap_status != 0:
            return subprocess.CompletedProcess(
                args, self.bootstrap_status, "", self.bootstrap_stderr
            )
        self.loaded = True
        self.pid = self.bootstrap_pid
        return subprocess.CompletedProcess(args, 0, "", "")

    def verbs(self) -> list[str]:
        return [call[1] for call in self.calls]


def _launch(socket_dir: Path, fake: FakeLaunchctl, env: dict[str, str] | None = None) -> Any:
    log_path = socket_dir / "logs" / "gterm.log"
    return launch_host_job(
        socket_dir=socket_dir,
        argv=["/example/bin/gterm", "host", "--socket-dir", str(socket_dir)],
        env=env if env is not None else {"PATH": "/usr/bin:/bin", "GTERM_LOG_FILE": str(log_path)},
        log_path=log_path,
        cwd=socket_dir,
        runner=fake,
        uid=UID,
    )


def _plists(socket_dir: Path) -> list[Path]:
    directory = socket_dir / "launchd"
    if not directory.exists():
        return []
    return sorted(directory.iterdir())


# --- label ---------------------------------------------------------------


def test_label_vector_matches_rust_suite() -> None:
    assert label_for_resolved(VECTOR_PATH) == VECTOR_LABEL
    assert VECTOR_LABEL.startswith(LABEL_PREFIX + ".")


def test_job_label_resolves_symlinks_and_differs_per_directory(tmp_path: Path) -> None:
    real = tmp_path / "real"
    real.mkdir()
    link = tmp_path / "link"
    link.symlink_to(real)
    other = tmp_path / "other"
    other.mkdir()

    assert job_label(real) == label_for_resolved(str(real.resolve()))
    assert job_label(link) == job_label(real)
    assert job_label(other) != job_label(real)


# --- plist serialization -------------------------------------------------


def test_plist_carries_fixed_keys_and_exact_environment(tmp_path: Path) -> None:
    log_path = tmp_path / "logs" / "gterm.log"
    env = {"PATH": "/usr/bin", "GTERM_LOG_FILE": str(log_path)}
    data = plistlib.loads(
        plist_bytes(
            label=VECTOR_LABEL,
            argv=["/example/bin/gterm", "host"],
            env=env,
            log_path=log_path,
            cwd=tmp_path,
        )
    )

    assert data == {
        "Label": VECTOR_LABEL,
        "ProgramArguments": ["/example/bin/gterm", "host"],
        "EnvironmentVariables": env,
        "WorkingDirectory": str(tmp_path),
        "StandardOutPath": str(log_path),
        "StandardErrorPath": str(log_path),
        "RunAtLoad": True,
        "KeepAlive": False,
        "ProcessType": "Interactive",
        "AbandonProcessGroup": True,
    }


def test_plist_escapes_markup_characters(tmp_path: Path) -> None:
    value = "a&b<c>d\"e'f"
    raw = plist_bytes(
        label=VECTOR_LABEL,
        argv=["/example/bin/gterm", value],
        env={"K": value},
        log_path=tmp_path / "gterm.log",
        cwd=tmp_path,
    )
    data = plistlib.loads(raw)

    assert data["EnvironmentVariables"] == {"K": value}
    assert data["ProgramArguments"][1] == value
    assert b"a&b<c>" not in raw


@pytest.mark.parametrize(
    ("env", "argv_extra"),
    [
        ({"K": "bad\x01value"}, []),
        ({"BAD\x02KEY": "v"}, []),
        ({"K": "lone\udcffsurrogate"}, []),
        ({"K": "v"}, ["arg\x1bwith-escape"]),
    ],
    ids=["control-in-value", "control-in-key", "lone-surrogate", "control-in-argv"],
)
def test_plist_refuses_xml_forbidden_characters(
    tmp_path: Path, env: dict[str, str], argv_extra: list[str]
) -> None:
    with pytest.raises(LaunchdRefusedError) as refused:
        plist_bytes(
            label=VECTOR_LABEL,
            argv=["/example/bin/gterm", *argv_extra],
            env=env,
            log_path=tmp_path / "gterm.log",
            cwd=tmp_path,
        )
    assert refused.value.kind == "forbidden_character"
    assert "bad" not in str(refused.value)
    assert "BAD" not in str(refused.value)


# --- directory and file ----------------------------------------------------


def test_prepare_dir_creates_owner_only_directory(tmp_path: Path) -> None:
    old = os.umask(0o022)
    try:
        directory = prepare_launchd_dir(tmp_path, uid=UID)
    finally:
        os.umask(old)
    assert directory == tmp_path / "launchd"
    info = directory.lstat()
    assert stat.S_ISDIR(info.st_mode)
    assert stat.S_IMODE(info.st_mode) == 0o700


def test_prepare_dir_refuses_loose_mode(tmp_path: Path) -> None:
    (tmp_path / "launchd").mkdir(mode=0o755)
    (tmp_path / "launchd").chmod(0o755)
    with pytest.raises(LaunchdRefusedError) as refused:
        prepare_launchd_dir(tmp_path, uid=UID)
    assert refused.value.kind == "unsafe_directory"


def test_prepare_dir_refuses_symlink(tmp_path: Path) -> None:
    target = tmp_path / "elsewhere"
    target.mkdir(mode=0o700)
    (tmp_path / "launchd").symlink_to(target)
    with pytest.raises(LaunchdRefusedError) as refused:
        prepare_launchd_dir(tmp_path, uid=UID)
    assert refused.value.kind == "unsafe_directory"


def test_prepare_dir_refuses_foreign_owner(tmp_path: Path) -> None:
    (tmp_path / "launchd").mkdir(mode=0o700)
    with pytest.raises(LaunchdRefusedError) as refused:
        prepare_launchd_dir(tmp_path, uid=UID + 1)
    assert refused.value.kind == "unsafe_directory"


def test_write_plist_creates_owner_only_file_by_fixed_name(tmp_path: Path) -> None:
    directory = prepare_launchd_dir(tmp_path, uid=UID)
    old = os.umask(0o000)
    try:
        path = write_plist(directory, VECTOR_LABEL, b"<plist/>")
    finally:
        os.umask(old)
    assert path == directory / f"{VECTOR_LABEL}.plist"
    assert stat.S_IMODE(path.lstat().st_mode) == 0o600
    assert path.read_bytes() == b"<plist/>"


def test_write_plist_refuses_existing_file(tmp_path: Path) -> None:
    directory = prepare_launchd_dir(tmp_path, uid=UID)
    existing = directory / f"{VECTOR_LABEL}.plist"
    existing.write_bytes(b"prior")
    with pytest.raises(LaunchdRefusedError) as refused:
        write_plist(directory, VECTOR_LABEL, b"<plist/>")
    assert refused.value.kind == "plist_exists"
    assert existing.read_bytes() == b"prior"


def test_write_plist_never_follows_a_symlink(tmp_path: Path) -> None:
    directory = prepare_launchd_dir(tmp_path, uid=UID)
    victim = tmp_path / "victim"
    victim.write_bytes(b"untouched")
    (directory / f"{VECTOR_LABEL}.plist").symlink_to(victim)
    with pytest.raises(LaunchdRefusedError):
        write_plist(directory, VECTOR_LABEL, b"<plist/>")
    assert victim.read_bytes() == b"untouched"


# --- launchd record --------------------------------------------------------


def test_job_state_reads_launchd_record() -> None:
    fake = FakeLaunchctl(loaded=True, pid=58219)
    assert job_state(VECTOR_LABEL, runner=fake) == host_launchd.JobState(
        loaded=True, pid=58219, last_exit_status=0
    )
    fake = FakeLaunchctl(loaded=True, pid=None, last_exit_status=9)
    assert job_state(VECTOR_LABEL, runner=fake) == host_launchd.JobState(
        loaded=True, pid=None, last_exit_status=9
    )
    fake = FakeLaunchctl()
    assert job_state(VECTOR_LABEL, runner=fake).loaded is False
    assert fake.calls == [[LAUNCHCTL_PATH, "list", VECTOR_LABEL]]


def test_job_handle_has_no_pid_and_polls_launchd() -> None:
    fake = FakeLaunchctl(loaded=True, pid=58219)
    handle = LaunchdHostJob(VECTOR_LABEL, runner=fake)
    assert not handle.pid
    assert handle.poll() is None
    fake.pid = None
    fake.last_exit_status = 3
    assert handle.poll() == 3
    fake.loaded = False
    assert handle.poll() is not None


# --- launch flow -------------------------------------------------------------


def test_launch_bootstraps_in_gui_domain_and_deletes_plist(tmp_path: Path) -> None:
    fake = FakeLaunchctl()
    handle = _launch(tmp_path, fake)

    label = job_label(tmp_path)
    plist = tmp_path / "launchd" / f"{label}.plist"
    assert isinstance(handle, LaunchdHostJob)
    assert handle.label == label
    assert fake.calls == [
        [LAUNCHCTL_PATH, "list", label],
        [LAUNCHCTL_PATH, "bootstrap", f"gui/{UID}", str(plist)],
    ]
    assert fake.snapshots[0].mode == 0o600
    assert fake.snapshots[0].data["Label"] == label
    assert _plists(tmp_path) == []
    assert stat.S_IMODE((tmp_path / "launchd").lstat().st_mode) == 0o700


def test_launch_boots_out_a_loaded_label_with_no_host(tmp_path: Path) -> None:
    fake = FakeLaunchctl(loaded=True, pid=None, last_exit_status=1)
    _launch(tmp_path, fake)

    label = job_label(tmp_path)
    assert fake.verbs() == ["list", "bootout", "bootstrap"]
    assert fake.calls[1] == [LAUNCHCTL_PATH, "bootout", f"gui/{UID}/{label}"]


def test_launch_never_touches_a_running_host(tmp_path: Path) -> None:
    fake = FakeLaunchctl(loaded=True, pid=777)
    with pytest.raises(LaunchdHostLiveError) as live:
        _launch(tmp_path, fake)

    assert live.value.kind == "host_running"
    assert fake.verbs() == ["list"]
    assert _plists(tmp_path) == []


def test_launch_bootstrap_failure_deletes_plist_and_surfaces_bounded_stderr(
    tmp_path: Path, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG)
    fake = FakeLaunchctl(bootstrap_status=5, bootstrap_stderr="\x1b[31mInput/output error" * 50)
    env = {SENTINEL_NAME: SENTINEL_VALUE, "GTERM_LOG_FILE": str(tmp_path / "gterm.log")}
    with pytest.raises(LaunchdBootstrapError) as failed:
        _launch(tmp_path, fake, env)

    message = str(failed.value)
    assert failed.value.kind == "bootstrap_failed"
    assert "\x1b" not in message
    assert len(message) <= len("bootstrap_failed: ") + host_launchd.STDERR_EXCERPT_CHARS + 16
    assert _plists(tmp_path) == []
    for text in (message, caplog.text):
        assert SENTINEL_NAME not in text
        assert SENTINEL_VALUE not in text
        assert LAUNCHCTL_PATH not in text


@pytest.mark.parametrize("verb", ["list", "bootstrap"])
def test_launchctl_timeout_is_a_failed_call(tmp_path: Path, verb: str) -> None:
    fake = FakeLaunchctl(timeout_on=verb)
    with pytest.raises(LaunchdBootstrapError):
        _launch(tmp_path, fake)
    assert _plists(tmp_path) == []


def test_launch_sweeps_a_stale_plist_before_writing(tmp_path: Path) -> None:
    directory = prepare_launchd_dir(tmp_path, uid=UID)
    stale = directory / f"{job_label(tmp_path)}.plist"
    stale.write_bytes(plistlib.dumps({"Label": "stale"}))
    fake = FakeLaunchctl()
    _launch(tmp_path, fake)

    assert fake.snapshots[0].data["Label"] == job_label(tmp_path)
    assert _plists(tmp_path) == []


def test_refused_directory_is_never_swept_or_followed(tmp_path: Path) -> None:
    elsewhere = tmp_path / "elsewhere"
    elsewhere.mkdir(mode=0o700)
    socket_dir = tmp_path / "sock"
    socket_dir.mkdir()
    planted = elsewhere / f"{job_label(socket_dir)}.plist"
    planted.write_bytes(b"planted")
    (socket_dir / "launchd").symlink_to(elsewhere)
    fake = FakeLaunchctl()

    with pytest.raises(LaunchdRefusedError) as refused:
        _launch(socket_dir, fake)

    assert refused.value.kind == "unsafe_directory"
    assert planted.read_bytes() == b"planted"
    assert "bootstrap" not in fake.verbs()
    assert "bootout" not in fake.verbs()


def test_forbidden_character_refuses_before_anything_is_written(tmp_path: Path) -> None:
    fake = FakeLaunchctl()
    with pytest.raises(LaunchdRefusedError) as refused:
        _launch(tmp_path, fake, {"K": "bad\x01"})
    assert refused.value.kind == "forbidden_character"
    assert _plists(tmp_path) == []
    assert "bootstrap" not in fake.verbs()


# --- bootout on stop ---------------------------------------------------------


def test_bootout_exited_job_only_without_a_running_host() -> None:
    running = FakeLaunchctl(loaded=True, pid=777)
    assert bootout_exited_job(VECTOR_LABEL, runner=running, uid=UID) is False
    assert running.verbs() == ["list"]

    exited = FakeLaunchctl(loaded=True, pid=None)
    assert bootout_exited_job(VECTOR_LABEL, runner=exited, uid=UID) is True
    assert exited.calls[-1] == [LAUNCHCTL_PATH, "bootout", f"gui/{UID}/{VECTOR_LABEL}"]

    absent = FakeLaunchctl()
    assert bootout_exited_job(VECTOR_LABEL, runner=absent, uid=UID) is False
    assert absent.verbs() == ["list"]


# --- platform selection --------------------------------------------------------


def test_platform_runner_is_macos_only(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(sys, "platform", "linux")
    assert platform_runner() is None
    monkeypatch.setattr(sys, "platform", "darwin")
    assert platform_runner() is system_runner


def test_system_runner_runs_explicit_argv_without_a_shell() -> None:
    completed = subprocess.CompletedProcess(["x"], 0, "", "")
    with patch.object(subprocess, "run", return_value=completed) as run:
        assert system_runner([LAUNCHCTL_PATH, "list", VECTOR_LABEL]) is completed
    args, kwargs = run.call_args
    assert args == ([LAUNCHCTL_PATH, "list", VECTOR_LABEL],)
    assert kwargs.get("shell", False) is False
    assert kwargs["timeout"] == host_launchd.LAUNCHCTL_TIMEOUT_SECONDS
    assert kwargs["capture_output"] is True
    assert kwargs["text"] is True
    assert kwargs["check"] is False


# --- manager wiring ------------------------------------------------------------


class _BoomPopen:
    calls: list[list[str]] = []

    def __init__(self, args: list[str], **kwargs: object) -> None:
        del kwargs
        _BoomPopen.calls.append(list(args))
        raise OSError("plain spawn reached")


def _manager(socket_dir: Path, runner: FakeLaunchctl | None) -> TerminalHostManager:
    return TerminalHostManager(
        config=TerminalHostConfig(socket_dir=str(socket_dir), binary_path="/bin/echo"),
        terminal_config=TerminalConfig(),
        launchctl_runner=runner,
    )


@pytest.fixture(autouse=True)
def _reset_boom() -> None:
    _BoomPopen.calls = []


def test_manager_default_keeps_the_plain_spawn(short_socket_dir: Path) -> None:
    host = TerminalHostManager(
        config=TerminalHostConfig(socket_dir=str(short_socket_dir), binary_path="/bin/echo"),
        terminal_config=TerminalConfig(),
    )
    with patch("subprocess.Popen", _BoomPopen):
        with pytest.raises(OSError, match="plain spawn reached"):
            host._spawn_host_process()
    assert len(_BoomPopen.calls) == 1


def test_manager_spawns_host_as_launchd_job_with_todays_environment(
    short_socket_dir: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setenv(SENTINEL_NAME, SENTINEL_VALUE)
    monkeypatch.setenv("GOBBY_SUPERVISOR_FD", "17")
    monkeypatch.setenv("GOBBY_PANE_ID", "launching-seat")
    monkeypatch.setenv("GOBBY_PANE_REF", "launching-seat-ref")
    fake = FakeLaunchctl()
    host = _manager(short_socket_dir, fake)

    with patch("subprocess.Popen", _BoomPopen):
        handle = host._spawn_host_process()

    assert isinstance(handle, LaunchdHostJob)
    assert not handle.pid
    assert _BoomPopen.calls == []
    data = fake.snapshots[0].data
    expected_env = {
        key: value
        for key, value in os.environ.items()
        if key not in {"GOBBY_SUPERVISOR_FD", "GOBBY_PANE_ID", "GOBBY_PANE_REF"}
    }
    expected_env["GTERM_LOG_FILE"] = str(short_socket_dir / "logs" / "gterm.log")
    assert data["EnvironmentVariables"] == expected_env
    assert data["ProgramArguments"] == [
        "/bin/echo",
        "host",
        "--socket-dir",
        str(short_socket_dir),
        "--max-attachments-per-terminal",
        "32",
        "--native-scrollback-max-lines",
        "10000",
        "--native-scrollback-max-bytes",
        "8388608",
    ]
    assert data["StandardOutPath"] == expected_env["GTERM_LOG_FILE"]
    assert data["WorkingDirectory"] == os.getcwd()


def test_manager_falls_back_to_plain_spawn_on_bootstrap_failure(
    short_socket_dir: Path, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG)
    monkeypatch.setenv(SENTINEL_NAME, SENTINEL_VALUE)
    fake = FakeLaunchctl(bootstrap_status=5, bootstrap_stderr="denied")
    host = _manager(short_socket_dir, fake)

    with patch("subprocess.Popen", _BoomPopen):
        with pytest.raises(OSError, match="plain spawn reached"):
            host._spawn_host_process()

    label = job_label(short_socket_dir)
    warnings = [r for r in caplog.records if r.levelno == logging.WARNING]
    assert len(warnings) == 1
    assert label in warnings[0].getMessage()
    assert "bootstrap_failed" in warnings[0].getMessage()
    assert SENTINEL_NAME not in caplog.text
    assert SENTINEL_VALUE not in caplog.text
    assert str(short_socket_dir) not in warnings[0].getMessage()
    assert _plists(short_socket_dir) == []


def test_manager_falls_back_on_refusal_without_writing(
    short_socket_dir: Path, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG)
    monkeypatch.setenv(SENTINEL_NAME, "bad\x01" + SENTINEL_VALUE)
    fake = FakeLaunchctl()
    host = _manager(short_socket_dir, fake)

    with patch("subprocess.Popen", _BoomPopen):
        with pytest.raises(OSError, match="plain spawn reached"):
            host._spawn_host_process()

    warnings = [r for r in caplog.records if r.levelno == logging.WARNING]
    assert len(warnings) == 1
    assert job_label(short_socket_dir) in warnings[0].getMessage()
    assert "forbidden_character" in warnings[0].getMessage()
    assert SENTINEL_NAME not in caplog.text
    assert SENTINEL_VALUE not in caplog.text
    assert "bootstrap" not in fake.verbs()
    assert _plists(short_socket_dir) == []


def test_manager_never_falls_back_past_a_running_job(short_socket_dir: Path) -> None:
    fake = FakeLaunchctl(loaded=True, pid=777)
    host = _manager(short_socket_dir, fake)

    with patch("subprocess.Popen", _BoomPopen):
        with pytest.raises(LaunchdHostLiveError):
            host._spawn_host_process()

    assert _BoomPopen.calls == []
    assert fake.verbs() == ["list"]


@pytest.mark.asyncio
async def test_manager_stop_without_drain_makes_no_launchctl_call(short_socket_dir: Path) -> None:
    fake = FakeLaunchctl(loaded=True, pid=777)
    host = _manager(short_socket_dir, fake)
    await host.stop()
    assert fake.calls == []


@pytest.mark.asyncio
async def test_manager_drain_boots_out_only_an_exited_job(
    short_socket_dir: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    label = job_label(short_socket_dir)
    exited = FakeLaunchctl(loaded=True, pid=None)
    host = _manager(short_socket_dir, exited)
    monkeypatch.setattr(host, "_host_shutdown", AsyncMock())
    await host.stop(drain_host=True)
    assert exited.calls[-1] == [LAUNCHCTL_PATH, "bootout", f"gui/{UID}/{label}"]

    running = FakeLaunchctl(loaded=True, pid=777)
    host = _manager(short_socket_dir, running)
    monkeypatch.setattr(host, "_host_shutdown", AsyncMock())
    await host.stop(drain_host=True)
    assert "bootout" not in running.verbs()
    assert running.verbs() == ["list"]


# --- the enabling key (supplemental RED) -----------------------------------------


def test_launchd_job_key_defaults_off(monkeypatch: pytest.MonkeyPatch) -> None:
    assert TerminalHostConfig.model_fields["launchd_job"].default is False
    monkeypatch.setattr(sys, "platform", "darwin")
    assert host_launchd.runner_for(TerminalHostConfig()) is None


def test_launchd_job_key_on_selects_the_system_runner_on_macos_only(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    enabled = TerminalHostConfig.model_validate({"launchd_job": True})
    monkeypatch.setattr(sys, "platform", "darwin")
    assert host_launchd.runner_for(enabled) is system_runner
    monkeypatch.setattr(sys, "platform", "linux")
    assert host_launchd.runner_for(enabled) is None


@pytest.mark.parametrize("key_on", [False, True])
def test_wiring_passes_the_runner_only_when_the_key_is_on(
    monkeypatch: pytest.MonkeyPatch, key_on: bool
) -> None:
    from gobby.runner_init import terminal_wiring
    from tests.terminals.fakes import FakeRuntime

    host_class = MagicMock()
    monkeypatch.setattr("gobby.terminals.host_manager.TerminalHostManager", host_class)
    for target in (
        "gobby.storage.terminals.TerminalManager",
        "gobby.storage.agents.LocalAgentRunManager",
        "gobby.storage.workspaces.WorkspaceManager",
        "gobby.terminals.composer_lock.bind_composer_coordinator",
        "gobby.runner_init.terminal_wiring.bind_wake_write_services",
    ):
        monkeypatch.setattr(target, MagicMock())
    monkeypatch.setattr("gobby.utils.machine_id.require_machine_id", lambda: "machine-1")
    native = FakeRuntime(backend="native")
    monkeypatch.setattr(
        "gobby.terminals.native_runtime.NativeTerminalRuntime",
        lambda *args, **kwargs: native,
    )
    monkeypatch.setattr(sys, "platform", "darwin")
    runner = MagicMock()
    runner.agent_runner = None
    runner.bootstrap_config.front_door.enabled = False
    runner.bootstrap_config.front_door.routes = {}
    config = MagicMock()
    config.terminals = TerminalConfig()
    config.terminal_host = TerminalHostConfig.model_validate({"launchd_job": key_on})

    terminal_wiring.init_terminal_wiring(cast(Any, runner), cast(Any, config))

    host_class.assert_called_once()
    kwargs = host_class.call_args.kwargs
    assert kwargs["config"] is config.terminal_host
    assert runner.terminal_host_config is config.terminal_host
    assert runner.terminal_host_manager is host_class.return_value
    assert kwargs["launchctl_runner"] is (system_runner if key_on else None)


# --- directory fd and sweep (supplemental RED) -----------------------------------


def test_write_plist_refuses_a_symlinked_directory(tmp_path: Path) -> None:
    target = tmp_path / "elsewhere"
    target.mkdir(mode=0o700)
    swapped = tmp_path / "launchd"
    swapped.symlink_to(target)
    with pytest.raises(LaunchdRefusedError) as refused:
        write_plist(swapped, VECTOR_LABEL, b"<plist/>")
    assert refused.value.kind == "unsafe_directory"
    assert list(target.iterdir()) == []


def test_sweep_plist_refuses_a_symlinked_directory(tmp_path: Path) -> None:
    target = tmp_path / "elsewhere"
    target.mkdir(mode=0o700)
    planted = target / f"{VECTOR_LABEL}.plist"
    planted.write_bytes(b"planted")
    swapped = tmp_path / "launchd"
    swapped.symlink_to(target)
    with pytest.raises(LaunchdRefusedError) as refused:
        host_launchd.sweep_plist(swapped, VECTOR_LABEL)
    assert refused.value.kind == "unsafe_directory"
    assert planted.read_bytes() == b"planted"


def _loose_dir(tmp_path: Path) -> Path:
    # A real directory swapped in after the path check: the open succeeds, so
    # only the descriptor check refuses it.
    directory = tmp_path / "launchd"
    directory.mkdir()
    directory.chmod(0o755)
    return directory


def test_write_plist_refuses_a_swapped_loose_directory(tmp_path: Path) -> None:
    directory = _loose_dir(tmp_path)
    with pytest.raises(LaunchdRefusedError) as refused:
        write_plist(directory, VECTOR_LABEL, b"<plist/>")
    assert refused.value.kind == "unsafe_directory"
    assert list(directory.iterdir()) == []


def test_sweep_plist_refuses_a_swapped_loose_directory(tmp_path: Path) -> None:
    directory = _loose_dir(tmp_path)
    planted = directory / f"{VECTOR_LABEL}.plist"
    planted.write_bytes(b"planted")
    with pytest.raises(LaunchdRefusedError) as refused:
        host_launchd.sweep_plist(directory, VECTOR_LABEL)
    assert refused.value.kind == "unsafe_directory"
    assert planted.read_bytes() == b"planted"


def test_unreadable_directory_descriptor_is_closed_and_refused(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    directory = prepare_launchd_dir(tmp_path, uid=UID)
    closed: list[int] = []

    class FstatFailsOs:
        """host_launchd's own os binding only: the shared os module stays real."""

        def __getattr__(self, name: str) -> object:
            return getattr(os, name)

        def fstat(self, fd: int) -> os.stat_result:
            raise OSError("fstat failed")

        def close(self, fd: int) -> None:
            closed.append(fd)
            os.close(fd)

    monkeypatch.setattr(host_launchd, "os", FstatFailsOs())
    with pytest.raises(LaunchdRefusedError) as refused:
        write_plist(directory, VECTOR_LABEL, b"<plist/>")
    assert refused.value.kind == "unsafe_directory"
    assert len(closed) == 1
    assert list(directory.iterdir()) == []


def test_sweep_plist_removes_the_file_and_tolerates_its_absence(tmp_path: Path) -> None:
    directory = prepare_launchd_dir(tmp_path, uid=UID)
    write_plist(directory, VECTOR_LABEL, b"<plist/>")
    host_launchd.sweep_plist(directory, VECTOR_LABEL)
    assert list(directory.iterdir()) == []
    host_launchd.sweep_plist(directory, VECTOR_LABEL)


def test_write_plist_in_an_unwritable_directory_is_plist_unwritable(tmp_path: Path) -> None:
    directory = prepare_launchd_dir(tmp_path, uid=UID)
    directory.chmod(0o500)
    try:
        with pytest.raises(LaunchdRefusedError) as refused:
            write_plist(directory, VECTOR_LABEL, b"<plist/>")
    finally:
        directory.chmod(0o700)
    assert refused.value.kind == "plist_unwritable"


# --- canonical listing integers (supplemental RED) --------------------------------


def _listing_with(line: str) -> str:
    return (
        "{\n"
        f'\t"Label" = "{VECTOR_LABEL}";\n'
        '\t"OnDemand" = true;\n'
        f"\t{line}\n"
        '\t"Program" = "/example/bin/gterm";\n'
        "};\n"
    )


@pytest.mark.parametrize(
    "line",
    [
        '"PID" = +5;',
        '"PID" = ٥;',
        '"PID" = 4294967296;',
        '"LastExitStatus" = +5;',
        '"LastExitStatus" = ٥;',
        '"LastExitStatus" = 2147483648;',
        '"LastExitStatus" = -2147483649;',
        # Past the interpreter's int() digit limit, which raises ValueError.
        f'"PID" = {"9" * 5000};',
        f'"LastExitStatus" = -{"9" * 5000};',
    ],
)
def test_job_state_refuses_non_canonical_listing_integers(line: str) -> None:
    listing = _listing_with(line)

    def raw(argv: Sequence[str]) -> subprocess.CompletedProcess[str]:
        return subprocess.CompletedProcess(list(argv), 0, listing, "")

    with pytest.raises(LaunchdBootstrapError) as failed:
        job_state(VECTOR_LABEL, runner=raw)
    assert failed.value.kind == "unreadable_listing"


@pytest.mark.parametrize(
    ("line", "pid", "status"),
    [
        ('"PID" = 4294967295;', 4294967295, None),
        ('"LastExitStatus" = 2147483647;', None, 2147483647),
        ('"LastExitStatus" = -2147483648;', None, -2147483648),
    ],
)
def test_job_state_accepts_listing_integers_at_their_bounds(
    line: str, pid: int | None, status: int | None
) -> None:
    listing = _listing_with(line)

    def raw(argv: Sequence[str]) -> subprocess.CompletedProcess[str]:
        return subprocess.CompletedProcess(list(argv), 0, listing, "")

    assert job_state(VECTOR_LABEL, runner=raw) == host_launchd.JobState(
        loaded=True, pid=pid, last_exit_status=status
    )


# --- bootstrap errors carry the exit status only (supplemental RED) -----------------


def test_bootstrap_error_carries_the_exit_status_and_no_stderr(tmp_path: Path) -> None:
    echoed = f"{SENTINEL_NAME}={SENTINEL_VALUE} /example/bin/gterm"
    fake = FakeLaunchctl(bootstrap_status=5, bootstrap_stderr=echoed)
    with pytest.raises(LaunchdBootstrapError) as failed:
        _launch(tmp_path, fake)
    message = str(failed.value)
    assert failed.value.kind == "bootstrap_failed"
    assert "exit 5" in message
    assert SENTINEL_NAME not in message
    assert SENTINEL_VALUE not in message
    assert "/example/bin/gterm" not in message
