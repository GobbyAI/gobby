"""The build-sweep command sweeps the configured build root and the registered checkouts."""

import fcntl
import json
import os
import re
import shutil
import subprocess
import sys
import time
from collections.abc import Callable, Iterator
from pathlib import Path
from types import SimpleNamespace
from typing import cast

import psutil
import pytest
from click.testing import CliRunner

import gobby.agents.build_sweep as sweep
import gobby.cli.build_sweep as build_sweep_cli
from gobby.agents.build_root import configure_build_root
from gobby.agents.cargo_target import checkout_component
from gobby.storage.hub.protocol import HubDatabase

pytestmark = pytest.mark.cli

THREE_DAYS = 3 * 24 * 3600


@pytest.fixture(autouse=True)
def gobby_home(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Iterator[Path]:
    home = tmp_path / "gobby-home"
    home.mkdir()
    monkeypatch.setenv("GOBBY_HOME", str(home))
    yield home
    configure_build_root(None)


class _FakeRuntime:
    """Stands in for the DB-backed CLI runtime; only the configured build root is read."""

    def __init__(self, build_root: str) -> None:
        self._build_root = build_root

    def require_config(self, **_: object) -> SimpleNamespace:
        return SimpleNamespace(agent_build=SimpleNamespace(build_root=self._build_root))

    def require_database(self, **_: object) -> object:
        return object()


def _stale_folder(path: Path) -> Path:
    artifact = path / "debug" / "deps" / "libgobby.rlib"
    artifact.parent.mkdir(parents=True)
    artifact.write_bytes(b"x" * 64)
    old = time.time() - THREE_DAYS
    for node in [path, *path.rglob("*")]:
        os.utime(node, (old, old), follow_symlinks=False)
    return path


@pytest.fixture
def configured_root(tmp_path: Path) -> Path:
    root = tmp_path / "volume"
    root.mkdir()
    return root


@pytest.fixture
def stale_in_configured_root(configured_root: Path) -> Path:
    return _stale_folder(configured_root / "cargo-target-v2" / "proj-a" / "gone-task")


@pytest.fixture
def stale_in_default_root(gobby_home: Path) -> Path:
    return _stale_folder(gobby_home / "cache" / "cargo-target-v2" / "proj-a" / "gone-task")


@pytest.fixture
def runtime(monkeypatch: pytest.MonkeyPatch, configured_root: Path) -> _FakeRuntime:
    fake = _FakeRuntime(str(configured_root))
    monkeypatch.setattr(build_sweep_cli, "get_cli_runtime", lambda ctx=None: fake)
    monkeypatch.setattr(build_sweep_cli, "_registered_checkouts", lambda database: [])
    return fake


def test_apply_sweeps_the_configured_root_and_leaves_the_default_alone(
    runtime: _FakeRuntime,
    stale_in_configured_root: Path,
    stale_in_default_root: Path,
) -> None:
    result = CliRunner().invoke(build_sweep_cli.build_sweep, ["--apply"])

    assert result.exit_code == 0, result.output
    assert not stale_in_configured_root.exists()
    assert stale_in_default_root.is_dir()


def test_dry_run_reports_and_removes_nothing(
    runtime: _FakeRuntime, stale_in_configured_root: Path
) -> None:
    result = CliRunner().invoke(build_sweep_cli.build_sweep, [])

    assert result.exit_code == 0, result.output
    assert "would-remove" in result.output
    assert stale_in_configured_root.is_dir()


def _cargo_workspace_target(path: Path, *, idle_hours: int = 0) -> Path:
    deps = path / "debug" / "deps"
    deps.mkdir(parents=True)
    tag = path / "CACHEDIR.TAG"
    tag.write_text("Signature: 8a477f597d28d172789f06886806bc55\n")
    rustc_info = path / ".rustc_info.json"
    rustc_info.write_text("{}")
    lock = deps.parent / ".cargo-lock"
    lock.touch()
    artifact = deps / "example-0123456789abcdef.d"
    artifact.write_text("build data\n")
    if idle_hours:
        mtime = time.time() - idle_hours * 3600
        for entry in (artifact, tag, rustc_info, lock, deps, deps.parent, path):
            os.utime(entry, (mtime, mtime))
    return path


def _use_workspace(
    monkeypatch: pytest.MonkeyPatch, project: Path, sessions: dict[int, bool]
) -> None:
    monkeypatch.setattr(
        build_sweep_cli, "_workspace_inputs", lambda db: (project, sessions, sessions.get)
    )


def test_dry_run_reports_workspace_target_metadata(
    runtime: _FakeRuntime, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    project = tmp_path / "workspaces" / "project"
    target = _cargo_workspace_target(project / "seat" / "session-7" / "custom-build")
    _use_workspace(monkeypatch, project, {7: True})
    monkeypatch.setattr(sweep, "_workspace_folder_in_use", lambda path, lock_fds=(): False)

    result = CliRunner().invoke(build_sweep_cli.build_sweep, ["--json"])

    assert result.exit_code == 0, result.output
    report = next((row for row in json.loads(result.output) if row["path"] == str(target)), None)
    assert report is not None
    assert report["action"] == "would-remove"
    assert report["session"] == 7
    assert report["size_bytes"] > 0
    assert 0 <= report["age_seconds"] < 60
    assert target.is_dir()


def test_apply_removes_only_inactive_cargo_output_in_the_selected_project(
    runtime: _FakeRuntime, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    root = tmp_path / "workspaces"
    project = root / "project"
    ended_dir = project / "seat" / "session-7"
    live_dir = project / "seat" / "session-8"
    ended = _cargo_workspace_target(ended_dir / "target")
    archived = _cargo_workspace_target(
        project / "seat" / "history" / "session-7" / "job" / "target"
    )
    stale = _cargo_workspace_target(live_dir / "stale", idle_hours=13)
    fresh = _cargo_workspace_target(live_dir / "fresh", idle_hours=11)
    busy = _cargo_workspace_target(ended_dir / "in-use")
    mixed = _cargo_workspace_target(ended_dir / "mixed")
    notes = mixed / "debug" / "notes.txt"
    notes.write_text("keep this")
    (notes.parent / ".git").mkdir()
    other = _cargo_workspace_target(root / "other" / "seat" / "session-7" / "target")
    link = ended_dir / "linked-target"
    link.symlink_to(other, target_is_directory=True)
    nested_link = _cargo_workspace_target(ended_dir / "nested-link")
    (nested_link / "debug" / "deps" / "libexample-0123456789abcdef.rlib").symlink_to(notes)
    unknown = _cargo_workspace_target(project / "seat" / "session-9" / "target", idle_hours=72)
    impostor = _cargo_workspace_target(ended_dir / "marked-checkout")
    (impostor / ".git").mkdir()
    _use_workspace(monkeypatch, project, {7: True, 8: False})
    monkeypatch.setattr(sweep, "_workspace_folder_in_use", lambda path, lock_fds=(): path == busy)

    result = CliRunner().invoke(build_sweep_cli.build_sweep, ["--apply"])

    assert result.exit_code == 0, result.output
    assert not ended.exists()
    assert not archived.exists()
    assert not stale.exists()
    assert all(path.is_dir() for path in (fresh, busy, mixed, other, unknown, impostor))
    assert not nested_link.exists()
    assert link.is_symlink()
    assert notes.read_text() == "keep this"


def test_cargo_build_scripts_and_fingerprints_can_write_free_form_output(
    runtime: _FakeRuntime, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    project = tmp_path / "workspaces" / "project"
    target = _cargo_workspace_target(project / "seat" / "session-7" / "target")
    unit = "example-0123456789abcdef"
    build = target / "debug" / "build" / unit
    generated = build / "out" / "vendor-build" / "include" / "generated.h"
    fingerprint = target / "debug" / ".fingerprint" / unit / "output-lib-example"
    for path in (generated, build / "build_script_build-0123456789abcdef.abc.rcgu.o", fingerprint):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text("generated output")
    _use_workspace(monkeypatch, project, {7: True})
    monkeypatch.setattr(sweep, "_workspace_folder_in_use", lambda path, lock_fds=(): False)

    result = CliRunner().invoke(build_sweep_cli.build_sweep, ["--apply"])

    assert result.exit_code == 0, result.output
    assert not target.exists()


def test_a_cargo_shaped_folder_without_the_marker_is_reported_and_kept(
    runtime: _FakeRuntime, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    project = tmp_path / "workspaces" / "project"
    target = project / "seat" / "session-7" / "not-tagged"
    (target / "debug").mkdir(parents=True)
    (target / ".rustc_info.json").write_text("{}")
    _use_workspace(monkeypatch, project, {7: True})
    monkeypatch.setattr(sweep, "_workspace_folder_in_use", lambda path, lock_fds=(): False)

    result = CliRunner().invoke(build_sweep_cli.build_sweep, ["--apply", "--json"])

    assert result.exit_code == 0, result.output
    report = next((row for row in json.loads(result.output) if row["path"] == str(target)), None)
    assert report is not None
    assert report["action"] == "refused"
    assert "missing Cargo cache tag" in report["detail"]
    assert target.is_dir()


@pytest.mark.parametrize("platform", ["", "aarch64-pc-windows-msvc"], ids=["host", "target-triple"])
def test_cargo_profiles_own_their_generated_output_directories(
    runtime: _FakeRuntime, tmp_path: Path, monkeypatch: pytest.MonkeyPatch, platform: str
) -> None:
    project = tmp_path / "workspaces" / "project"
    target = _cargo_workspace_target(project / "seat" / "session-7" / "target")
    profile = target / platform / "debug"
    profile.mkdir(exist_ok=True, parents=True)
    (profile / ".cargo-lock").touch()
    for relative in (
        "deps/example-0123456789abcdef.example.abcdef0123456789-cgu.0.rcgu.o",
        "incremental/example-123/s-abc-def-working/dep-graph.part.bin",
        "build/example-0123456789abcdef/out/openssl-build/arbitrary-output",
        ".fingerprint/example-0123456789abcdef/output-lib-example",
        "examples/launcher-9876543210abcdef.metadata",
    ):
        output = profile / relative
        output.parent.mkdir(parents=True, exist_ok=True)
        output.touch()
    _use_workspace(monkeypatch, project, {7: True})
    monkeypatch.setattr(sweep, "_workspace_folder_in_use", lambda path, lock_fds=(): False)

    result = CliRunner().invoke(build_sweep_cli.build_sweep, ["--apply"])

    assert result.exit_code == 0, result.output
    assert not target.exists(), result.output


@pytest.mark.parametrize(
    ("relative", "triple_profile", "removable"),
    [
        ("gobby-test-srt-home/tools/srt/payload", False, True),
        ("aarch64-pc-windows-msvc/tmp/payload", True, True),
        ("aarch64-pc-windows-msvc/tmp/payload", False, False),
        ("gobby-test-srt-home/tools/srt/.git", False, False),
        ("gobby-test-srt-home-copy/payload", False, False),
        ("debug/gobby-test-srt-home/payload", False, False),
    ],
)
def test_cargo_target_accepts_only_verified_auxiliary_output(
    runtime: _FakeRuntime,
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    relative: str,
    triple_profile: bool,
    removable: bool,
) -> None:
    project = tmp_path / "workspaces" / "project"
    target = _cargo_workspace_target(project / "seat" / "session-7" / "target")
    payload = target / relative
    payload.parent.mkdir(parents=True)
    payload.write_bytes(b"test output")
    if triple_profile:
        profile = target / "aarch64-pc-windows-msvc" / "debug"
        profile.mkdir()
        (profile / ".cargo-lock").touch()
    _use_workspace(monkeypatch, project, {7: True})
    monkeypatch.setattr(sweep, "_workspace_folder_in_use", lambda path, lock_fds=(): False)

    result = CliRunner().invoke(build_sweep_cli.build_sweep, ["--apply"])

    assert result.exit_code == 0, result.output
    if removable:
        assert not target.exists(), result.output
    else:
        assert payload.read_bytes() == b"test output", result.output


def _capture_workspace_lsof(
    target: Path, monkeypatch: pytest.MonkeyPatch, probe_stdout: Callable[[], bytes] | None
) -> tuple[list[subprocess.CompletedProcess[bytes]], list[str]]:
    results: list[subprocess.CompletedProcess[bytes]] = []
    diagnostics: list[str] = []
    probe = ["lsof", "-nP", "-F0pf", "+D", str(target)]

    def run(
        command: list[str],
        *,
        capture_output: bool,
        timeout: int,
        check: bool,
        env: dict[str, str] | None = None,
    ) -> subprocess.CompletedProcess[bytes]:
        if command == probe and probe_stdout is not None:
            stdout = probe_stdout()
            return subprocess.CompletedProcess(command, 0 if stdout else 1, stdout, b"")
        try:
            result = subprocess.run(
                command, capture_output=capture_output, timeout=timeout, check=check, env=env
            )
        except (OSError, subprocess.TimeoutExpired) as exc:
            if command == probe:
                diagnostics.append(f"fixture lsof raised {type(exc).__name__}")
            raise
        if command == probe:
            results.append(result)
            # The requested stdout fields contain only PIDs and descriptor IDs.
            # Warnings can include unrelated mount paths, so omit those paths.
            stderr = re.sub(rb"/[^\r\n]*", b"<path omitted>", result.stderr[:512])
            diagnostics.append(
                f"fixture lsof exit={result.returncode} sweeper_pid={os.getpid()} "
                f"stdout[:512]={result.stdout[:512]!r} stderr[:512]={stderr!r}"
            )
        return result

    monkeypatch.setattr(
        sweep, "subprocess", SimpleNamespace(run=run, TimeoutExpired=subprocess.TimeoutExpired)
    )
    return results, diagnostics


_LSOF_MOUNT_WARNING = re.compile(
    rb"^lsof: WARNING: can't stat\(\) (?:overlay|nsfs) file system (/[^\r\n]+)\n"
    rb"      Output information may be incomplete\.\n",
    re.MULTILINE,
)


def _fixture_lsof_is_incomplete(
    target: Path, probes: list[subprocess.CompletedProcess[bytes]], detail: str
) -> bool:
    assert len(probes) == 1, detail
    probe = probes[0]
    assert probe.returncode in (0, 1), detail
    if not probe.stderr:
        return False
    assert probe.returncode == 1 and not _LSOF_MOUNT_WARNING.sub(b"", probe.stderr), detail
    mounts = (Path(os.fsdecode(match[1])) for match in _LSOF_MOUNT_WARNING.finditer(probe.stderr))
    assert all(
        not target.is_relative_to(mount) and not mount.is_relative_to(target) for mount in mounts
    ), detail
    return True


def _target_snapshot(target: Path) -> dict[Path, tuple[int, ...]]:
    snapshot: dict[Path, tuple[int, ...]] = {}
    for path in (target, *target.rglob("*")):
        info = path.lstat()
        snapshot[path] = (
            info.st_ino,
            info.st_mode,
            info.st_size,
            info.st_mtime_ns,
            info.st_ctime_ns,
        )
    return snapshot


@pytest.fixture(
    params=[
        pytest.param(
            True, marks=pytest.mark.skipif(shutil.which("lsof") is None, reason="requires lsof")
        ),
        False,
    ],
    ids=["real-probe", "controlled-probe"],
)
def real_probe(request: pytest.FixtureRequest) -> bool:
    return cast(bool, request.param)


@pytest.mark.skipif(shutil.which("cargo") is None, reason="requires a local Cargo build")
def test_apply_removes_real_cargo_profile_without_following_links(
    runtime: _FakeRuntime, tmp_path: Path, monkeypatch: pytest.MonkeyPatch, real_probe: bool
) -> None:
    project = tmp_path / "workspaces" / "project"
    target = project / "seat" / "session-7" / "target"
    target.parent.mkdir(parents=True)
    source = tmp_path / "crate"
    (source / "src").mkdir(parents=True)
    # Use the checkout's Cargo layout even when CI defaults to a newer toolchain.
    shutil.copyfile(
        Path(__file__).resolve().parents[2] / "rust-toolchain.toml",
        source / "rust-toolchain.toml",
    )
    (source / "Cargo.toml").write_text(
        '[package]\nname = "sweep-fixture"\nversion = "0.1.0"\nedition = "2021"\n'
    )
    (source / "src" / "main.rs").write_text("fn main() {}\n")
    (source / "build.rs").write_text(
        "fn main() {\n"
        '    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());\n'
        '    std::fs::write(out.join("payload"), b"generated").unwrap();\n'
        "}\n"
    )
    subprocess.run(
        ["cargo", "build", "--offline", "--jobs", "1", "--target-dir", str(target)],
        cwd=source,
        check=True,
        capture_output=True,
        timeout=120,
    )
    profile = target / "debug"
    binary = profile / "sweep-fixture"
    assert binary.is_file()
    generated = next(profile.glob("build/*/out/payload"))
    assert generated.read_bytes() == b"generated"
    helper = profile / ".sweep-helper"
    os.link(binary, helper)
    assert binary.samefile(helper)
    outside = tmp_path / "outside"
    outside.mkdir()
    outside_file = outside / "file"
    outside_file.write_bytes(b"external file\x00")
    outside_dir = outside / "directory"
    outside_dir.mkdir()
    outside_child = outside_dir / "payload"
    outside_child.write_bytes(b"external directory payload\xff")
    (generated.parent / "linked-file").symlink_to(outside_file)
    (generated.parent / "linked-directory").symlink_to(outside_dir, target_is_directory=True)
    _use_workspace(monkeypatch, project, {7: True})
    probes, diagnostics = _capture_workspace_lsof(
        target, monkeypatch, None if real_probe else bytes
    )
    before = _target_snapshot(target) if real_probe else {}

    result = CliRunner().invoke(build_sweep_cli.build_sweep, ["--apply"])

    detail = "\n".join([result.output, *diagnostics])
    assert result.exit_code == 0, detail
    assert outside_file.read_bytes() == b"external file\x00"
    assert list(outside_dir.iterdir()) == [outside_child]
    assert outside_child.read_bytes() == b"external directory payload\xff"
    if real_probe and _fixture_lsof_is_incomplete(target, probes, detail):
        assert "folder is in use or open files could not be checked" in result.output, detail
        assert _target_snapshot(target) == before, detail
    else:
        assert not target.exists(), detail


def test_cargo_tag_requires_rustc_metadata(
    runtime: _FakeRuntime, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    project = tmp_path / "workspaces" / "project"
    target = _cargo_workspace_target(project / "seat" / "session-7" / "target")
    (target / ".rustc_info.json").unlink()
    _use_workspace(monkeypatch, project, {7: True})
    monkeypatch.setattr(sweep, "_workspace_folder_in_use", lambda path, lock_fds=(): False)

    result = CliRunner().invoke(build_sweep_cli.build_sweep, ["--apply"])

    assert result.exit_code == 0, result.output
    assert target.is_dir(), result.output
    assert "missing Cargo rustc metadata" in result.output


def test_cargo_profile_with_a_tracked_file_is_kept(
    runtime: _FakeRuntime, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    project = tmp_path / "workspaces" / "project"
    checkout = project / "seat" / "session-7" / "checkout"
    target = _cargo_workspace_target(checkout / "target")
    tracked = target / "debug" / "deps" / "example-0123456789abcdef.d"
    subprocess.run(["git", "init", "-q"], cwd=checkout, check=True, capture_output=True, timeout=10)
    subprocess.run(
        ["git", "add", "--", str(tracked)],
        cwd=checkout,
        check=True,
        capture_output=True,
        timeout=10,
    )
    marker = tmp_path / "fsmonitor-ran"
    monitor = checkout / "fsmonitor"
    monitor.write_text(f'#!/bin/sh\nprintf ran > "{marker}"\n')
    monitor.chmod(0o700)
    subprocess.run(
        ["git", "config", "core.fsmonitor", str(monitor)],
        cwd=checkout,
        check=True,
        capture_output=True,
        timeout=10,
    )
    monkeypatch.setenv("GIT_INDEX_FILE", str(tmp_path / "foreign-index"))
    _use_workspace(monkeypatch, project, {7: True})
    monkeypatch.setattr(sweep, "_workspace_folder_in_use", lambda path, lock_fds=(): False)

    result = CliRunner().invoke(build_sweep_cli.build_sweep, ["--apply"])

    assert result.exit_code == 0, result.output
    assert not marker.exists()
    assert tracked.is_file(), result.output
    assert tracked.read_text() == "build data\n", result.output
    assert "Git tracks files in the Cargo target" in result.output


@pytest.mark.parametrize("option", [[], ["--json"]], ids=["text", "json"])
def test_dry_run_lists_direct_profile_files_and_refuses_foreign_root_files(
    runtime: _FakeRuntime, tmp_path: Path, monkeypatch: pytest.MonkeyPatch, option: list[str]
) -> None:
    project = tmp_path / "workspaces" / "project"
    session = project / "seat" / "session-7"
    eligible = _cargo_workspace_target(session / "eligible")
    (eligible / "debug" / "notes.txt").write_text("enumerate me")
    foreign = _cargo_workspace_target(session / "foreign")
    (foreign / "evidence.log").write_text("keep me")
    _use_workspace(monkeypatch, project, {7: True})
    monkeypatch.setattr(sweep, "_workspace_folder_in_use", lambda path, lock_fds=(): False)

    result = CliRunner().invoke(build_sweep_cli.build_sweep, option)

    assert result.exit_code == 0, result.output
    assert eligible.is_dir() and foreign.is_dir()
    assert "would-remove" in result.output
    assert "debug/notes.txt" in result.output
    assert "unrecognized Cargo output: evidence.log" in result.output
    if option:
        report = next(row for row in json.loads(result.output) if row["path"] == str(eligible))
        assert report["profile_files"] == ["debug/notes.txt"]


@pytest.mark.parametrize("location", ["parent", "root", "nested"])
def test_workspace_cargo_target_does_not_cross_mount_points(
    runtime: _FakeRuntime, tmp_path: Path, monkeypatch: pytest.MonkeyPatch, location: str
) -> None:
    project = tmp_path / "workspaces" / "project"
    target = _cargo_workspace_target(project / "seat" / "session-7" / "target")
    mounted = {"parent": target.parent, "root": target, "nested": target / "debug" / "deps"}
    monkeypatch.setattr(
        psutil, "disk_partitions", lambda all: [SimpleNamespace(mountpoint=str(mounted[location]))]
    )
    _use_workspace(monkeypatch, project, {7: True})
    monkeypatch.setattr(sweep, "_workspace_folder_in_use", lambda path, lock_fds=(): False)

    result = CliRunner().invoke(build_sweep_cli.build_sweep, ["--apply"])

    assert result.exit_code == 0, result.output
    assert "Cargo target crosses a mount point" in result.output
    assert (target / "CACHEDIR.TAG").read_text().startswith("Signature:")
    assert (target / ".rustc_info.json").read_text() == "{}"
    assert (target / "debug" / ".cargo-lock").read_bytes() == b""
    assert (target / "debug" / "deps" / "example-0123456789abcdef.d").read_text() == "build data\n"


def test_unavailable_process_probe_keeps_the_target(
    runtime: _FakeRuntime, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    project = tmp_path / "workspaces" / "project"
    target = _cargo_workspace_target(project / "seat" / "session-7" / "target")
    _use_workspace(monkeypatch, project, {7: True})

    def unavailable(*args: object, **kwargs: object) -> None:
        raise FileNotFoundError("lsof missing")

    monkeypatch.setattr(subprocess, "run", unavailable)
    result = CliRunner().invoke(build_sweep_cli.build_sweep, ["--apply"])

    assert result.exit_code == 0, result.output
    assert "open files could not be checked" in result.output
    assert target.is_dir()


def test_a_process_with_an_open_artifact_keeps_the_target(
    runtime: _FakeRuntime, tmp_path: Path, monkeypatch: pytest.MonkeyPatch, real_probe: bool
) -> None:
    project = tmp_path / "workspaces" / "project"
    target = _cargo_workspace_target(project / "seat" / "session-7" / "target")
    _use_workspace(monkeypatch, project, {7: True})
    artifact = target / "debug" / "deps" / "example-0123456789abcdef.d"
    script = (
        "import sys\nwith open(sys.argv[1], 'rb'):\n print('open', flush=True)\n sys.stdin.read()"
    )
    with subprocess.Popen(
        [sys.executable, "-I", "-c", script, str(artifact)],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
    ) as process:
        assert process.stdout is not None and process.stdout.readline() == b"open\n"

        def probe_stdout() -> bytes:
            if process.poll() is None:
                return f"p{process.pid}\0\nf3\0\n".encode()
            return b""

        probes, diagnostics = _capture_workspace_lsof(
            target, monkeypatch, None if real_probe else probe_stdout
        )
        before = _target_snapshot(target)
        busy = CliRunner().invoke(build_sweep_cli.build_sweep, ["--apply"])
        detail = "\n".join([busy.output, *diagnostics])
        assert busy.exit_code == 0, detail
        assert "folder is in use" in busy.output, detail
        assert _target_snapshot(target) == before, detail
        if real_probe:
            _fixture_lsof_is_incomplete(target, probes, detail)
            assert f"p{process.pid}\0".encode() in probes[0].stdout.splitlines(), detail
        process.communicate(timeout=5)

    probes.clear()
    idle = CliRunner().invoke(build_sweep_cli.build_sweep, ["--apply"])
    detail = "\n".join([idle.output, *diagnostics])
    assert idle.exit_code == 0, detail
    if real_probe and _fixture_lsof_is_incomplete(target, probes, detail):
        assert "folder is in use or open files could not be checked" in idle.output, detail
        assert _target_snapshot(target) == before, detail
    else:
        assert "removed" in idle.output, detail
        assert not target.exists(), detail


@pytest.mark.skipif(shutil.which("lsof") is None, reason="requires the local open-file probe")
def test_artifact_open_in_the_sweeping_process_keeps_the_target(
    runtime: _FakeRuntime, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    project = tmp_path / "workspaces" / "project"
    target = _cargo_workspace_target(project / "seat" / "session-7" / "target")
    _use_workspace(monkeypatch, project, {7: True})
    artifact = target / "debug" / "deps" / "example-0123456789abcdef.d"

    with artifact.open("rb"):
        result = CliRunner().invoke(build_sweep_cli.build_sweep, ["--apply"])

    assert result.exit_code == 0, result.output
    assert "folder is in use" in result.output
    assert artifact.is_file()


def test_an_active_cargo_profile_lock_keeps_the_target(
    runtime: _FakeRuntime, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    project = tmp_path / "workspaces" / "project"
    target = _cargo_workspace_target(project / "seat" / "session-7" / "target")
    _use_workspace(monkeypatch, project, {7: True})
    monkeypatch.setattr(sweep, "_workspace_folder_in_use", lambda path, lock_fds=(): False)
    artifact_lock = target / "debug" / ".cargo-artifact-lock"
    with artifact_lock.open("x") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        result = CliRunner().invoke(build_sweep_cli.build_sweep, ["--apply"])

    assert result.exit_code == 0, result.output
    assert "refused" in result.output
    assert target.is_dir()


@pytest.mark.parametrize("link_index", [0, 1, 2, 3], ids=["root", "project", "seat", "session"])
def test_workspace_ancestry_links_keep_the_target(
    runtime: _FakeRuntime, tmp_path: Path, monkeypatch: pytest.MonkeyPatch, link_index: int
) -> None:
    components = ("workspaces", "project", "seat", "session-7")
    linked = tmp_path.joinpath(*components[: link_index + 1])
    linked.parent.mkdir(parents=True, exist_ok=True)
    outside = tmp_path / "outside"
    target = _cargo_workspace_target(outside.joinpath(*components[link_index + 1 :], "target"))
    linked.symlink_to(outside, target_is_directory=True)
    _use_workspace(monkeypatch, tmp_path.joinpath(*components[:2]), {7: True})
    monkeypatch.setattr(sweep, "_workspace_folder_in_use", lambda path, lock_fds=(): False)

    result = CliRunner().invoke(build_sweep_cli.build_sweep, ["--apply"])

    assert result.exit_code == 0, result.output
    assert target.is_dir()
    assert linked.is_symlink()


@pytest.mark.parametrize("change", ["extra-file", "replace-with-link"])
def test_target_changed_during_the_process_probe_is_refused(
    runtime: _FakeRuntime, tmp_path: Path, monkeypatch: pytest.MonkeyPatch, change: str
) -> None:
    project = tmp_path / "workspaces" / "project"
    target = _cargo_workspace_target(project / "seat" / "session-7" / "target")
    _use_workspace(monkeypatch, project, {7: True})
    displaced = tmp_path / "displaced"

    def probe(folder: Path, lock_fds: object) -> bool:
        if change == "extra-file":
            (folder / "evidence.txt").write_text("keep")
        else:
            folder.rename(displaced)
            folder.symlink_to(displaced, target_is_directory=True)
        return False

    monkeypatch.setattr(sweep, "_workspace_folder_in_use", probe)
    result = CliRunner().invoke(build_sweep_cli.build_sweep, ["--apply"])

    assert result.exit_code == 0, result.output
    assert "refused" in result.output
    assert (target / "CACHEDIR.TAG").exists()
    if change == "extra-file":
        assert (target / "evidence.txt").read_text() == "keep"
    else:
        assert target.is_symlink()
        assert (displaced / "CACHEDIR.TAG").exists()


def test_a_resumed_session_keeps_its_target(
    runtime: _FakeRuntime, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    project = tmp_path / "workspaces" / "project"
    target = _cargo_workspace_target(project / "seat" / "session-7" / "target")
    monkeypatch.setattr(
        build_sweep_cli, "_workspace_inputs", lambda db: (project, {7: True}, lambda session: False)
    )
    monkeypatch.setattr(sweep, "_workspace_folder_in_use", lambda path, lock_fds=(): False)

    result = CliRunner().invoke(build_sweep_cli.build_sweep, ["--apply"])

    assert result.exit_code == 0, result.output
    assert "session status changed" in result.output
    assert target.is_dir()


@pytest.mark.parametrize("move_parent", [False, True], ids=["target", "session-directory"])
def test_a_workspace_move_during_session_recheck_preserves_the_payload(
    runtime: _FakeRuntime, tmp_path: Path, monkeypatch: pytest.MonkeyPatch, move_parent: bool
) -> None:
    project = tmp_path / "workspaces" / "project"
    target = _cargo_workspace_target(project / "seat" / "session-7" / "target")
    source = target.parent if move_parent else target
    outside = tmp_path / "outside"
    moved_target = outside / target.name if move_parent else outside

    def confirm(session: int) -> bool:
        source.rename(outside)
        source.mkdir()
        return True

    monkeypatch.setattr(
        build_sweep_cli, "_workspace_inputs", lambda db: (project, {7: True}, confirm)
    )
    monkeypatch.setattr(sweep, "_workspace_folder_in_use", lambda path, lock_fds=(): False)

    result = CliRunner().invoke(build_sweep_cli.build_sweep, ["--apply"])

    assert result.exit_code == 0, result.output
    assert (moved_target / "CACHEDIR.TAG").is_file()
    assert (moved_target / "debug" / "deps" / "example-0123456789abcdef.d").is_file()
    assert "refused" in result.output


def test_cargo_hard_links_are_counted_once_and_removed_completely(
    runtime: _FakeRuntime, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    project = tmp_path / "workspaces" / "project"
    target = _cargo_workspace_target(project / "seat" / "session-7" / "target")
    original = target / "debug" / "deps" / "example-0123456789abcdef.o"
    original.write_bytes(b"object data")
    incremental = target / "debug" / "incremental" / "example-123" / "s-abc-def-ghi"
    incremental.mkdir(parents=True)
    os.link(original, incremental / "abc.o")
    unique_files = (
        target / "CACHEDIR.TAG",
        target / ".rustc_info.json",
        original,
        original.with_suffix(".d"),
    )
    size = sum(path.stat().st_size for path in unique_files)
    _use_workspace(monkeypatch, project, {7: True})
    monkeypatch.setattr(sweep, "_workspace_folder_in_use", lambda path, lock_fds=(): False)

    result = CliRunner().invoke(build_sweep_cli.build_sweep, ["--apply", "--json"])

    assert result.exit_code == 0, result.output
    assert not target.exists(), result.output
    report = next(row for row in json.loads(result.output) if row["path"] == str(target))
    assert report["action"] == "removed"
    assert report["size_bytes"] == size


@pytest.mark.parametrize("kind", ["missing", "wrong-project", "unreadable", "symlink"])
def test_unverified_project_receipt_disables_workspace_sweeping(
    runtime: _FakeRuntime, gobby_home: Path, monkeypatch: pytest.MonkeyPatch, kind: str
) -> None:
    root = gobby_home / "agents_workspaces"
    target = _cargo_workspace_target(root / "project" / "seat" / "session-7" / "target")
    git_dir = root / "project.git"
    git_dir.mkdir()
    receipt = git_dir / "workspace-project.json"
    if kind == "wrong-project":
        receipt.write_text('{"project_id":"other","name":"project"}')
    elif kind == "unreadable":
        receipt.mkdir()
    elif kind == "symlink":
        valid = root / "other-receipt.json"
        valid.write_text('{"project_id":"project-id","name":"project"}')
        receipt.symlink_to(valid)
    monkeypatch.setattr(build_sweep_cli, "get_project_context", lambda **kw: {"id": "project-id"})
    monkeypatch.setattr(
        build_sweep_cli, "registered_workspace_project_name", lambda db, project_id: "project"
    )

    result = CliRunner().invoke(build_sweep_cli.build_sweep, ["--apply"])

    assert result.exit_code == 0, result.output
    assert str(target) not in result.output
    assert target.is_dir()


def test_workspace_sweep_reads_session_state_for_the_current_project_and_machine(
    runtime: _FakeRuntime, gobby_home: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    root = gobby_home / "agents_workspaces"
    target = _cargo_workspace_target(root / "project" / "seat" / "session-7" / "target")
    git_dir = root / "project.git"
    git_dir.mkdir()
    (git_dir / "workspace-project.json").write_text('{"project_id":"project-id","name":"project"}')
    calls: list[dict[str, object]] = []

    class Sessions:
        def list(self, **filters: object) -> list[SimpleNamespace]:
            calls.append(filters)
            return [SimpleNamespace(seq_num=7, status="completed")]

    monkeypatch.setattr(build_sweep_cli, "get_project_context", lambda **kw: {"id": "project-id"})
    monkeypatch.setattr(
        build_sweep_cli, "registered_workspace_project_name", lambda db, project_id: "project"
    )
    monkeypatch.setattr(build_sweep_cli, "SessionManager", lambda db: Sessions())
    monkeypatch.setattr(build_sweep_cli, "require_machine_id", lambda: "local-machine")
    monkeypatch.setattr(sweep, "_workspace_folder_in_use", lambda path, lock_fds=(): False)

    result = CliRunner().invoke(build_sweep_cli.build_sweep, ["--apply"])

    assert result.exit_code == 0, result.output
    assert not target.exists()
    assert len(calls) == 2
    assert all(call["project_id"] == "project-id" for call in calls)
    assert all(call["machine_id"] == "local-machine" for call in calls)
    assert calls[1]["session_seq_min"] == calls[1]["session_seq_max"] == 7


def test_an_invalid_build_root_fails_with_a_message_not_a_traceback(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    fake = _FakeRuntime("relative/build-root")
    monkeypatch.setattr(build_sweep_cli, "get_cli_runtime", lambda ctx=None: fake)

    result = CliRunner().invoke(build_sweep_cli.build_sweep, [])

    assert result.exit_code == 1, result.output
    assert "must be absolute" in result.output
    assert not isinstance(result.exception, ValueError)


def test_json_output_names_each_finding(
    runtime: _FakeRuntime, stale_in_configured_root: Path
) -> None:
    result = CliRunner().invoke(build_sweep_cli.build_sweep, ["--json"])

    assert result.exit_code == 0, result.output
    findings = json.loads(result.output)
    assert {
        "path": str(stale_in_configured_root),
        "action": "would-remove",
        "size_bytes": 64,
        "detail": "",
    } in findings


def test_registered_checkouts_cover_checkouts_worktrees_and_clones(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    seen: dict[str, object] = {}

    class _Checkouts:
        def __init__(self, database: object) -> None:
            seen["database"] = database

        def list_for_machine(self, machine_id: str) -> list[SimpleNamespace]:
            seen["machine_id"] = machine_id
            return [SimpleNamespace(root_path="/repo/main")]

    class _Worktrees:
        def __init__(self, database: object) -> None:
            pass

        def list_worktrees(self, *, limit: int | None) -> list[SimpleNamespace]:
            seen["worktree_limit"] = limit
            return [SimpleNamespace(worktree_path="/wt/task-a")]

    class _Clones:
        def __init__(self, database: object) -> None:
            pass

        def list_clones(self, *, limit: int) -> list[SimpleNamespace]:
            seen["clone_limit"] = limit
            return [SimpleNamespace(clone_path="/clone/task-b")]

    monkeypatch.setattr(build_sweep_cli, "require_machine_id", lambda: "machine-a")
    monkeypatch.setattr(build_sweep_cli, "LocalProjectCheckoutManager", _Checkouts)
    monkeypatch.setattr(build_sweep_cli, "LocalWorktreeManager", _Worktrees)
    monkeypatch.setattr(build_sweep_cli, "LocalCloneManager", _Clones)

    # The fake managers ignore the database, so a sentinel stands in for the hub handle.
    database = cast(HubDatabase, "database")
    paths = build_sweep_cli._registered_checkouts(database)

    assert paths == [Path("/repo/main"), Path("/wt/task-a"), Path("/clone/task-b")]
    assert seen["machine_id"] == "machine-a"
    assert seen["worktree_limit"] is None
    clone_limit = seen["clone_limit"]
    assert isinstance(clone_limit, int)
    assert clone_limit > 1000


def test_live_checkout_folders_survive_apply(
    runtime: _FakeRuntime,
    configured_root: Path,
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    live = tmp_path / "checkouts" / "live-task"
    live.mkdir(parents=True)
    live_folder = _stale_folder(
        configured_root / "cargo-target-v2" / "proj-a" / f"{checkout_component(live)}-agent"
    )
    monkeypatch.setattr(build_sweep_cli, "_registered_checkouts", lambda database: [live])

    result = CliRunner().invoke(build_sweep_cli.build_sweep, ["--apply"])

    assert result.exit_code == 0, result.output
    assert live_folder.is_dir()
