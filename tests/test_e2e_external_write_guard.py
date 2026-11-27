"""Focused tests for the E2E real-home write guard."""

from __future__ import annotations

import inspect
import os
import sqlite3
import subprocess
import sys
from collections.abc import Callable, Generator
from importlib.machinery import SourceFileLoader
from pathlib import Path
from typing import cast

import psutil
import pytest

from tests.e2e import conftest as e2e
from tests.e2e.conftest import _snapshot_dir


@pytest.mark.parametrize("child", [False, True])
def test_audit_environment_prevents_import_bytecode_writes(
    tmp_path: Path,
    tmp_path_factory: pytest.TempPathFactory,
    monkeypatch: pytest.MonkeyPatch,
    child: bool,
) -> None:
    home = tmp_path / "operator-home"
    source = home / ".gobby" / "worktrees" / "sample" / "fresh_module.py"
    source.parent.mkdir(parents=True)
    source.write_text("VALUE = 42\n")
    monkeypatch.setattr(Path, "home", classmethod(lambda cls: home))
    monkeypatch.setattr(sys, "dont_write_bytecode", False)
    monkeypatch.delenv("PYTHONDONTWRITEBYTECODE", raising=False)
    factory = cast(
        Callable[[pytest.TempPathFactory], Generator[None]],
        inspect.unwrap(e2e.external_write_audit_environment),
    )
    guard = factory(tmp_path_factory)
    next(guard)
    try:
        if child:
            subprocess.run(
                [
                    sys.executable,
                    "-c",
                    "import sys; from importlib.machinery import SourceFileLoader; "
                    "from tests.fixtures.external_write_audit import daemon_write_audit; "
                    "\nwith daemon_write_audit():\n"
                    "    SourceFileLoader('fresh_module', sys.argv[1]).get_code('fresh_module')",
                    str(source),
                ],
                check=True,
            )
        else:
            code = SourceFileLoader("fresh_module", str(source)).get_code("fresh_module")
            assert code is not None
        assert not (source.parent / "__pycache__").exists()
        with pytest.raises(StopIteration):
            next(guard)
    finally:
        guard.close()
    assert sys.dont_write_bytecode is False
    assert "PYTHONDONTWRITEBYTECODE" not in os.environ


def _write(path: Path, content: str = "x") -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content)


@pytest.mark.skipif(sys.platform != "darwin", reason="macOS descriptor-path resolution")
@pytest.mark.parametrize("inside_home", [False, True], ids=["temp-cleanup", "home-write"])
def test_macos_relative_unlink_uses_directory_descriptor(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, inside_home: bool
) -> None:
    from tests.fixtures.external_write_audit import observe_writes

    root = tmp_path / "home" / ".gobby"
    lane = root / "worktrees" / "lane"
    lane.mkdir(parents=True)
    directory = root if inside_home else tmp_path / "isolated"
    directory.mkdir(exist_ok=True)
    target = directory / "removed.txt"
    target.write_text("temporary")
    monkeypatch.chdir(lane)
    descriptor = os.open(directory, os.O_RDONLY)
    try:
        with observe_writes(root) as observer:
            os.unlink(target.name, dir_fd=descriptor)
    finally:
        os.close(descriptor)

    expected = [f"pid={os.getpid()} os.remove: ~/.gobby/removed.txt"] if inside_home else []
    assert observer.writes == expected
    assert not target.exists()


def test_ordinary_files_are_recorded_by_relative_path(tmp_path: Path) -> None:
    _write(tmp_path / "config.json")
    _write(tmp_path / "logs" / "daemon.log")

    snapshot = _snapshot_dir(tmp_path)

    assert "config.json" in snapshot
    assert "logs/daemon.log" in snapshot


def test_worktrees_are_recorded_one_level_deep(tmp_path: Path) -> None:
    """A new worktree is still caught; its contents are never walked."""
    _write(tmp_path / "worktrees" / "gobby" / "task-1" / "src" / "runner.py")
    _write(tmp_path / "worktrees" / "gobby" / "task-1" / ".ruff_cache" / "entry")

    snapshot = _snapshot_dir(tmp_path)

    assert "worktrees/gobby" in snapshot
    assert not [key for key in snapshot if key.startswith("worktrees/gobby/")]


def test_excluded_and_exempt_directories_are_pruned(tmp_path: Path) -> None:
    _write(tmp_path / "skill-cache" / "cached.json")
    _write(tmp_path / "hooks" / "inbox" / "message.json")
    _write(tmp_path / "session_wiki" / "page.md")
    _write(tmp_path / "hooks" / "settings.json")

    snapshot = _snapshot_dir(tmp_path)

    assert "skill-cache/cached.json" not in snapshot
    assert "hooks/inbox/message.json" not in snapshot
    assert "session_wiki/page.md" not in snapshot
    assert "hooks/settings.json" in snapshot


def test_symlinked_directory_is_recorded_not_followed(tmp_path: Path) -> None:
    """A symlink appearing in ~/.gobby is itself the leak worth catching."""
    target = tmp_path / "outside"
    _write(target / "secret.token")
    (tmp_path / "linked").symlink_to(target, target_is_directory=True)

    snapshot = _snapshot_dir(tmp_path)

    assert "linked" in snapshot
    assert "linked/secret.token" not in snapshot


def test_missing_root_yields_empty_snapshot(tmp_path: Path) -> None:
    assert _snapshot_dir(tmp_path / "absent") == {}


def test_before_after_diff_detects_creation_and_modification(tmp_path: Path) -> None:
    """The guard's leak signal: a new key, or a changed mtime on an existing one."""
    _write(tmp_path / "config.json", "before")
    before = _snapshot_dir(tmp_path)

    _write(tmp_path / "escaped.db")
    (tmp_path / "config.json").write_text("after")
    os.utime(tmp_path / "config.json", (0, 0))
    after = _snapshot_dir(tmp_path)

    created = [key for key in after if key not in before]
    modified = [key for key in after if key in before and after[key] != before[key]]

    assert created == ["escaped.db"]
    assert modified == ["config.json"]


@pytest.mark.parametrize("foreign_writer", [True, False])
def test_recovery_write_is_attributed_to_its_process(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, foreign_writer: bool
) -> None:
    """A concurrent seat and the test can write the exact same recovery path."""
    home = tmp_path / "real-home"
    recovery = home / ".gobby" / "recovery"
    recovery.mkdir(parents=True)
    path = recovery / "live-session.json"
    monkeypatch.setattr(Path, "home", classmethod(lambda cls: home))
    monkeypatch.setattr(e2e, "_production_daemon_running", lambda: True)
    factory = cast(Callable[[], Generator[None]], inspect.unwrap(e2e.assert_no_external_writes))
    guard = factory()
    next(guard)
    if foreign_writer:
        subprocess.run(
            [
                sys.executable,
                "-c",
                "from pathlib import Path; import sys; Path(sys.argv[1]).write_text('foreign')",
                str(path),
            ],
            check=True,
        )
        with pytest.raises(StopIteration):
            next(guard)
        assert path.read_text() == "foreign"
    else:
        path.write_text("test-owned")
        with pytest.raises(pytest.fail.Exception, match="recovery/live-session.json"):
            next(guard)


def test_readiness_bootstrap_records_isolated_daemon_same_path_write(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """Exercise the real daemon bootstrap in another interpreter, without a server."""
    from tests.fixtures.external_write_audit import LOG_ENV, ROOT_ENV

    home = tmp_path / "real-home"
    recovery = home / ".gobby" / "recovery"
    recovery.mkdir(parents=True)
    target = recovery / "live-session.json"
    log = tmp_path / "owned-writes.jsonl"
    log.touch()
    isolated = tmp_path / "isolated"
    isolated.mkdir()
    runner = tmp_path / "audit_writer.py"
    runner.write_text(
        "import os\nfrom pathlib import Path\n"
        "Path(os.environ['E2E_FAKE_TARGET']).write_text('daemon-owned')\n"
    )
    monkeypatch.setattr(Path, "home", classmethod(lambda cls: home))
    monkeypatch.setenv(ROOT_ENV, str(home / ".gobby"))
    monkeypatch.setattr(e2e, "_production_daemon_running", lambda: True)
    monkeypatch.setenv(LOG_ENV, str(log))
    env = dict(os.environ)
    env.update(
        GOBBY_TEST_PROTECT="1",
        GOBBY_HOME=str(isolated),
        E2E_FAKE_TARGET=str(target),
        PYTHONPATH=str(tmp_path),
    )
    owner = psutil.Process()
    env["GOBBY_E2E_OWNER_PID"] = str(owner.pid)
    env["GOBBY_E2E_OWNER_CREATE_TIME"] = str(owner.create_time())
    factory = cast(Callable[[], Generator[None]], inspect.unwrap(e2e.assert_no_external_writes))
    guard = factory()
    next(guard)
    bootstrap = Path(e2e.__file__).with_name("readiness_bootstrap.py")
    result = subprocess.run(
        [sys.executable, str(bootstrap), "audit_writer"],
        env=env,
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert result.returncode == 0, result.stderr
    assert target.read_text() == "daemon-owned"
    with pytest.raises(pytest.fail.Exception, match="recovery/live-session.json"):
        next(guard)
    assert "pid=" in log.read_text()


@pytest.mark.parametrize("operation", ["read", "modify", "unlink", "alias", "unlink_alias"])
def test_guard_checks_mutations_without_flagging_reads(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, operation: str
) -> None:
    home = tmp_path / "real-home"
    path = home / ".gobby" / "recovery" / "session.json"
    _write(path, "existing")
    alias = tmp_path / "alias"
    alias.symlink_to(home / ".gobby", target_is_directory=True)
    if operation == "unlink_alias":
        outside = tmp_path / "outside.txt"
        outside.write_text("outside")
        path.unlink()
        path.symlink_to(outside)
    monkeypatch.setattr(Path, "home", classmethod(lambda cls: home))
    monkeypatch.setattr(e2e, "_production_daemon_running", lambda: True)
    factory = cast(Callable[[], Generator[None]], inspect.unwrap(e2e.assert_no_external_writes))
    guard = factory()
    next(guard)
    if operation == "read":
        assert path.read_text() == "existing"
        with pytest.raises(StopIteration):
            next(guard)
        return
    if operation in {"unlink", "unlink_alias"}:
        path.unlink()
    elif operation == "alias":
        (alias / "recovery" / "session.json").write_text("modified through alias")
    else:
        path.write_text("modified")
    with pytest.raises(pytest.fail.Exception, match="recovery/session.json"):
        next(guard)


@pytest.mark.parametrize("operation", ["child_create", "child_modify", "fifo"])
def test_quiet_guard_retains_uninstrumented_write_detection(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, operation: str
) -> None:
    home = tmp_path / "home"
    root = home / ".gobby"
    root.mkdir(parents=True)
    target = root / "escaped.db"
    if operation == "child_modify":
        target.write_text("before")
        os.utime(target, (0, 0))
    monkeypatch.setattr(Path, "home", classmethod(lambda cls: home))
    monkeypatch.setattr(e2e, "_production_daemon_running", lambda: False)
    factory = cast(Callable[[], Generator[None]], inspect.unwrap(e2e.assert_no_external_writes))
    guard = factory()
    next(guard)
    if operation == "fifo":
        os.mkfifo(target)
    else:
        subprocess.run(
            [
                sys.executable,
                "-c",
                "import sys; open(sys.argv[1], 'w').write('child')",
                str(target),
            ],
            check=True,
            timeout=10,
        )
    with pytest.raises(pytest.fail.Exception, match="escaped.db"):
        next(guard)


def test_clean_test_does_not_inherit_previous_attributed_leak(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    from tests.fixtures.external_write_audit import LOG_ENV, observe_writes

    home = tmp_path / "home"
    root = home / ".gobby"
    root.mkdir(parents=True)
    log = tmp_path / "writes.jsonl"
    log.touch()
    monkeypatch.setattr(Path, "home", classmethod(lambda cls: home))
    monkeypatch.setattr(e2e, "_production_daemon_running", lambda: True)
    monkeypatch.setenv(LOG_ENV, str(log))
    factory = cast(Callable[[], Generator[None]], inspect.unwrap(e2e.assert_no_external_writes))
    with observe_writes(root, log):
        leaking = factory()
        next(leaking)
        (root / "leak.json").write_text("leak")
        with pytest.raises(pytest.fail.Exception, match="leak.json") as failure:
            next(leaking)
        clean = factory()
        next(clean)
        with pytest.raises(StopIteration):
            next(clean)
        assert str(failure.value).count("open: ~/.gobby/leak.json") == 1


@pytest.mark.parametrize("operation", ["sqlite", "unresolved", "sqlite_readonly"])
def test_live_guard_covers_database_and_unresolved_path_attempts(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, operation: str
) -> None:
    home = tmp_path / "home"
    root = home / ".gobby"
    root.mkdir(parents=True)
    target = root / "escaped.db"
    if operation == "sqlite_readonly":
        connection = sqlite3.connect(target)
        connection.close()
    monkeypatch.setattr(Path, "home", classmethod(lambda cls: home))
    monkeypatch.setattr(e2e, "_production_daemon_running", lambda: True)
    factory = cast(Callable[[], Generator[None]], inspect.unwrap(e2e.assert_no_external_writes))
    guard = factory()
    next(guard)
    if operation == "unresolved":
        original_resolve = Path.resolve

        def resolve(path: Path, strict: bool = False) -> Path:
            if path == target:
                raise OSError("cannot resolve mutation target")
            return original_resolve(path, strict=strict)

        monkeypatch.setattr(Path, "resolve", resolve)
        target.write_text("owned")
    else:
        database = f"file:{target}?mode=ro" if operation == "sqlite_readonly" else str(target)
        connection = sqlite3.connect(database, uri=operation == "sqlite_readonly")
        connection.close()
    if operation == "sqlite_readonly":
        with pytest.raises(StopIteration):
            next(guard)
    else:
        with pytest.raises(pytest.fail.Exception, match="escaped.db"):
            next(guard)


def test_in_process_audit_exempts_the_build_cache_and_nothing_beside_it(tmp_path: Path) -> None:
    from tests.fixtures.external_write_audit import observe_writes
    from tests.fixtures.gdaemon_binary import STABLE_COPY_DIR

    root = tmp_path / ".gobby"
    root.mkdir()
    lock_dir = root / "cache" / "cargo-target" / "debug" / STABLE_COPY_DIR
    with observe_writes(root) as observer:
        lock_dir.mkdir(parents=True)
        (lock_dir / "build.lock").write_bytes(b"")
        assert observer.writes == []
        (root / "cache-other").mkdir()
        (root / "state.json").write_text("{}")

    assert [write.split(" ", 1)[1] for write in observer.writes] == [
        "os.mkdir: ~/.gobby/cache-other",
        "open: ~/.gobby/state.json",
    ]
