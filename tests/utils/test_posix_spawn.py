"""Daemon spawns start through posix_spawn (#22815)."""

from __future__ import annotations

import ast
import asyncio
import errno
import os
import re
import signal
import subprocess
import sys
import threading
import time
from collections.abc import KeysView
from pathlib import Path
from typing import Any

import pytest

from gobby.utils import spawn

pytestmark = pytest.mark.unit

_SRC = Path(spawn.__file__).resolve().parents[1]
_SPAWN_CALLS = frozenset(
    {
        "subprocess.run",
        "subprocess.Popen",
        "subprocess.call",
        "subprocess.check_call",
        "subprocess.check_output",
        "subprocess.getoutput",
        "subprocess.getstatusoutput",
        "asyncio.create_subprocess_exec",
        "asyncio.create_subprocess_shell",
        "asyncio.subprocess.create_subprocess_exec",
        "asyncio.subprocess.create_subprocess_shell",
        "concurrent.futures.ProcessPoolExecutor",
        "multiprocessing.Process",
        "multiprocessing.Pool",
        "os.system",
        "os.popen",
        "os.fork",
        "os.forkpty",
        *(f"os.spawn{kind}" for kind in ("l", "le", "lp", "lpe", "v", "ve", "vp", "vpe")),
        "pty.spawn",
        "pty.fork",
    }
)
# Event-loop methods, whatever the loop expression: loop.subprocess_exec(...).
_LOOP_SPAWNS = frozenset({"subprocess_exec", "subprocess_shell"})
# Modules whose names the scan resolves through import aliases.
_SPAWN_MODULES = frozenset(
    {
        "subprocess",
        "os",
        "pty",
        "asyncio",
        "asyncio.subprocess",
        "concurrent.futures",
        "multiprocessing",
    }
)
# Every call in _SPAWN_CALLS names its module or function in the source text, so
# the scan parses only the files that could hold one.
_MAY_SPAWN = re.compile(
    r"subprocess|\bsystem\b|\bpopen\b|\bfork(?:pty)?\b|\bpty\b|\bspawn[lv]"
    r"|ProcessPool|multiprocessing"
)
# CLI commands, processes of their own (the stdio MCP proxy)
# and bundled templates. Daemon code also calls into some of these modules, so
# every module a daemon module imports, transitively, is scanned as well.
_NOT_DAEMON = (
    "cli/",
    "install/shared/",
    "guard_set_g.py",
    "test_types/",
    "ui_exposure.py",
    "mcp_proxy/daemon_control.py",
    "mcp_proxy/stdio",
)
# Scanned sites that still fork, keyed path::qualname, each with its reason: the
# daemon sites that need an option neither helper gives (spawn.create_session_exec
# starts a session leader with input given up front and reads its output at exit), and
# the CLI-only functions of modules the daemon imports. A key the scan no longer
# finds fails the lint.
_MUST_FORK = {
    "agents/build_sweep.py::_check_workspace_git_index": "`gobby build-sweep` only",
    "agents/build_sweep.py::_workspace_folder_in_use": "`gobby build-sweep` only",
    "agents/srt_monitor.py::_node_executable": (
        "own process group to kill launcher descendants after the bounded Node identity probe"
    ),
    "agents/srt_monitor.py::_start_monitor": (
        "private readiness pass_fds and own session to survive daemon restarts; "
        "once per immutable runner identity, not per execution or recovery"
    ),
    "runner_windows_restart.py::spawn_restart_helper": (
        "Windows-only legacy restart handoff; Windows subprocess creation does not fork"
    ),
    "runner_windows_restart.py::restart_after_exit": (
        "Windows-only helper process, after the daemon has exited"
    ),
    "cli/install_setup_impeccable.py::_detect_node": (
        "`gobby install` only; the daemon calls just inspect_impeccable_installation"
    ),
    "cli/install_setup_impeccable.py::_run_owned_process": (
        "own session for npm and the Chrome download; `gobby install` only"
    ),
    "cli/installers/postgres.py::_install_docker": (
        "`gobby install` only; the daemon calls just get_postgres_status"
    ),
    "cli/installers/postgres.py::_wait_for_pg_isready": (
        "`gobby install` only; the daemon calls just get_postgres_status"
    ),
    "cli/installers/service.py::install_service_macos": "`gobby install` only",
    "cli/installers/service.py::enable_service_macos": "CLI service commands only",
    "cli/installers/service.py::_launchctl_bootout": (
        "CLI service commands and the restart helper process only"
    ),
    "cli/installers/service.py::_macos_restart": (
        "the restart helper process, after the daemon has exited"
    ),
    "cli/installers/service.py::_get_service_status_macos": (
        "once per admin restart, to ask whether launchd owns the daemon"
    ),
    "cli/installers/service_linux.py::_get_service_status_linux": (
        "once per admin restart, to ask whether systemd owns the daemon"
    ),
    "cli/installers/service_linux.py::_check_linger": (
        "part of the Linux service status, once per admin restart"
    ),
    "cli/installers/service_linux.py::_linux_restart": (
        "the restart helper process, after the daemon has exited"
    ),
    "cli/installers/service_linux.py::install_service_linux": "`gobby install` only",
    "cli/installers/service_linux.py::uninstall_service_linux": "CLI service commands only",
    "cli/installers/service_linux.py::enable_service_linux": "CLI service commands only",
    "cli/installers/service_linux.py::disable_service_linux": "CLI service commands only",
    "cli/installers/service_windows.py::_run_schtasks": (
        "Windows only, where subprocess starts processes without fork"
    ),
    "cli/installers/service_common.py::_ensure_cli_on_path": "`gobby install` only",
    "cli/install_setup.py::_run_npm_install": "`gobby install` only",
    "cli/install_setup_gdaemon.py::_install_from_workspace": "`gobby install` only",
    "cli/install_setup_gdaemon.py::_probe_identity": "`gobby install` only",
    "cli/install_setup_gdaemon.py::_probe_version": "`gobby install` only",
    "cli/install_setup_srt.py::_install_srt_runtime": "`gobby install` only",
    "cli/installers/docker_guard.py::<module>": (
        "an identity reference that recognizes the real runner; never called"
    ),
    "cli/utils_ui.py::spawn_ui_server": (
        "own session: the UI dev server outlives the daemon; once per start in UI dev mode"
    ),
    "runner_gate.py::acquire_runner_gate": (
        "own session, apart from the terminal's signals; once per start, before the daemon grows"
    ),
    "servers/websocket/chat/backends/agy.py::AgyWebChatBackend.attach_session": (
        "own session with live ACP pipes: detach killpg()s agy's children; once per chat attach"
    ),
    "servers/websocket/chat/backends/droid.py::DroidWebChatBackend.attach_session": (
        "own session with live ACP pipes: detach killpg()s droid's children; once per chat attach"
    ),
    "skills/materialization.py::_run_owned_subprocess": (
        "own session and pass_fds for the ownership pipe; once per skill materialization"
    ),
    "tasks/transcript_evidence_pool.py::_get_pool": (
        "the spawn context starts its one worker and the resource tracker through"
        " multiprocessing's fork_exec, once per pool creation"
    ),
    "terminals/host_manager.py::TerminalHostManager._spawn_host_process": (
        "own session: the gterm host outlives daemon restarts; once per host start"
    ),
    "utils/daemon_git.py::_spawn_git": (
        "the Popen session fallback only runs where spawn.can_posix_spawn() is false"
    ),
    "utils/child_supervisor.py::main": (
        "runs in its own `python -m` process; the daemon imports only supervised_argv"
    ),
}


def _spawn_references(tree: ast.Module) -> list[tuple[str, str]]:
    """Return (qualname, dotted name) for each process-creating call or reference.

    A spawn function passed as a value (``asyncio.to_thread(subprocess.run, ...)``,
    a ``runner=subprocess.run`` default) forks when called, and so does code
    handed the ``subprocess`` module itself.
    """
    aliases: dict[str, str] = {}
    for node in ast.walk(tree):
        if isinstance(node, ast.ImportFrom) and node.module in _SPAWN_MODULES:
            for name in node.names:
                aliases[name.asname or name.name] = f"{node.module}.{name.name}"
        elif isinstance(node, ast.Import):
            for name in node.names:
                if name.name in _SPAWN_MODULES and name.asname:
                    aliases[name.asname] = name.name
    annotations = {
        id(part)
        for node in ast.walk(tree)
        for annotation in (getattr(node, "annotation", None), getattr(node, "returns", None))
        if isinstance(annotation, ast.expr)
        for part in ast.walk(annotation)
    }
    found: list[tuple[str, str]] = []

    def visit(node: ast.AST, scope: list[str]) -> None:
        for child in ast.iter_child_nodes(node):
            if isinstance(child, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)):
                visit(child, [*scope, child.name])
                continue
            # The whole dotted name, outside annotations and generics like Popen[bytes].
            if (
                isinstance(child, (ast.Name, ast.Attribute))
                and not isinstance(node, ast.Attribute)
                and not (isinstance(node, ast.Subscript) and child is node.value)
                and id(child) not in annotations
            ):
                # __import__("subprocess").Popen names the module inline.
                dotted = re.sub(r"^__import__\('(\w+)'\)", r"\1", ast.unparse(child))
                head, _, tail = dotted.partition(".")
                resolved = aliases.get(head, head) + (f".{tail}" if tail else "")
                if (
                    resolved in _SPAWN_CALLS
                    or resolved in {"subprocess", "pty"}
                    or resolved.rpartition(".")[2] in _LOOP_SPAWNS
                ):
                    found.append((".".join(scope) or "<module>", resolved))
            visit(child, scope)

    visit(tree, [])
    return found


# Import statements, including lazy ones inside functions and parenthesized name lists.
_IMPORT = re.compile(
    r"^[ \t]*(?:from[ \t]+(\.*)([\w.]*)[ \t]+import[ \t]+(\([^)]*\)|[^\n]*)|import[ \t]+([^\n]*))",
    re.M,
)


def _imported_modules(relative: str, source: str, modules: KeysView[str]) -> set[str]:
    """Modules whose code ``relative`` imports; ``from pkg import sub`` reaches pkg/sub, not pkg."""

    def files(stem: str) -> set[str]:
        return {f"{stem}.py", f"{stem}/__init__.py"} & modules

    def names(listing: str) -> list[str]:
        cleaned = re.sub(r"#[^\n]*", "", listing).strip("()")
        return [part.split()[0] for part in cleaned.split(",") if part.strip()]

    package = relative.split("/")[:-1]
    reached: set[str] = set()
    for dots, module, imported, plain in _IMPORT.findall(source):
        if plain:
            for name in names(plain):
                if name.startswith("gobby."):
                    reached |= files(name.removeprefix("gobby.").replace(".", "/"))
            continue
        parts = module.split(".") if module else []
        if dots:
            stem = "/".join([*package[: len(package) - len(dots) + 1], *parts])
        elif parts[:1] == ["gobby"]:
            stem = "/".join(parts[1:])
        else:
            continue
        for name in names(imported):
            submodule = files(f"{stem}/{name}" if stem else name)
            reached |= submodule or (files(stem) if stem else set())
    return reached


def _daemon_modules() -> dict[str, ast.Module]:
    """Parsed daemon modules that may spawn, following imports transitively into cli/ and install/.

    An import closure only bounds what the daemon can call, so _MUST_FORK names
    the CLI-only functions it reaches.
    """
    sources = {path.relative_to(_SRC).as_posix(): path.read_text() for path in _SRC.rglob("*.py")}
    pending = [relative for relative in sources if not relative.startswith(_NOT_DAEMON)]
    daemon = set(pending)
    while pending:
        relative = pending.pop()
        reached = _imported_modules(relative, sources[relative], sources.keys()) - daemon
        daemon |= reached
        pending.extend(reached)
    daemon.discard("utils/spawn.py")
    return {
        relative: ast.parse(sources[relative])
        for relative in daemon
        if _MAY_SPAWN.search(sources[relative])
    }


def test_daemon_spawns_go_through_the_helper() -> None:
    unexpected = []
    scanned = set()
    for relative, tree in sorted(_daemon_modules().items()):
        for qualname, call in _spawn_references(tree):
            scanned.add(f"{relative}::{qualname}")
            if f"{relative}::{qualname}" not in _MUST_FORK:
                unexpected.append(f"{relative}::{qualname} {call}")
    assert unexpected == []
    assert set(_MUST_FORK) - scanned == set()


@pytest.mark.parametrize(
    "source",
    [
        "async def f(loop, protocol):\n    await loop.subprocess_exec(protocol, 'ls')\n",
        "from asyncio import subprocess\nasync def f():\n    await subprocess.create_subprocess_exec('ls')\n",
        "import asyncio.subprocess\nasync def f():\n    await asyncio.subprocess.create_subprocess_shell('ls')\n",
        "from concurrent.futures import ProcessPoolExecutor\ndef f():\n    return ProcessPoolExecutor()\n",
        "import multiprocessing as mp\ndef f():\n    mp.Process(target=print).start()\n",
        "import os\ndef f():\n    os.spawnv(os.P_WAIT, '/bin/ls', ['ls'])\n",
    ],
)
def test_the_scan_sees_each_process_creating_form(source: str) -> None:
    assert _MAY_SPAWN.search(source)
    assert [qualname for qualname, _ in _spawn_references(ast.parse(source))] == ["f"]


def test_helper_builds_posix_spawn_eligible_arguments(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    calls: list[tuple[tuple[Any, ...], dict[str, Any]]] = []

    def record(*args: Any, **kwargs: Any) -> Any:
        calls.append((args, kwargs))
        return None

    async def record_async(*args: Any, **kwargs: Any) -> Any:
        return record(*args, **kwargs)

    monkeypatch.setattr(subprocess, "run", record)
    monkeypatch.setattr(subprocess, "Popen", record)
    monkeypatch.setattr(asyncio, "create_subprocess_exec", record_async)
    spawn.run(["git", "status"], capture_output=True)
    spawn.popen(["git", "status"], text=True)
    asyncio.run(spawn.create_subprocess_exec("git", "status", cwd=tmp_path))

    (run_args, run_kwargs), (popen_args, popen_kwargs), (exec_args, exec_kwargs) = calls
    # argv stays as written; CPython checks the executable path, not argv[0].
    assert run_args == popen_args == (["git", "status"],)
    assert Path(run_kwargs["executable"]).is_absolute()
    assert popen_kwargs["executable"] == run_kwargs["executable"]
    assert exec_args[:5] == ("/bin/sh", "-c", spawn._CHDIR_EXEC, "gobby-spawn", str(tmp_path))
    assert exec_args[5] == run_kwargs["executable"] and exec_args[6:] == ("status",)
    assert exec_kwargs["executable"] == "/bin/sh"
    for kwargs in (run_kwargs, popen_kwargs, exec_kwargs):
        assert kwargs["close_fds"] is False and kwargs["cwd"] is None
        assert not {"start_new_session", "process_group", "pass_fds"} & kwargs.keys()
    with pytest.raises(TypeError):
        spawn.run(["git", "status"], start_new_session=True)
    with pytest.raises(FileNotFoundError):
        spawn.run(["git", "status"], cwd=tmp_path / "missing")
    # A command that is not installed reaches subprocess as written, which raises its own error.
    calls.clear()
    spawn.run(["gobby-no-such-command-22815", "x"], cwd=tmp_path)
    assert calls == [
        (
            (["gobby-no-such-command-22815", "x"],),
            {
                "executable": None,
                "cwd": str(tmp_path),
                "env": None,
                "close_fds": False,
                "text": False,
            },
        )
    ]
    monkeypatch.undo()
    with pytest.raises(FileNotFoundError):
        spawn.run(["gobby-no-such-command-22815"])


def test_helper_runs_in_the_directory_it_was_given(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    (tmp_path / "work").mkdir()
    (tmp_path / "decoy" / "work").mkdir(parents=True)
    monkeypatch.chdir(tmp_path)
    # A shell cd searches CDPATH for a relative directory; Popen's cwd never does.
    env = {**os.environ, "CDPATH": str(tmp_path / "decoy")}

    result = spawn.run(["pwd", "-P"], cwd="work", env=env, capture_output=True, text=True)

    assert result.stdout == f"{(tmp_path / 'work').resolve()}\n"


def test_an_absolute_directory_needs_no_daemon_cwd(tmp_path: Path) -> None:
    gone = tmp_path / "gone"
    gone.mkdir()
    previous = os.getcwd()
    os.chdir(gone)
    try:
        gone.rmdir()
        result = spawn.run(["pwd", "-P"], cwd=tmp_path, capture_output=True, text=True)
    finally:
        os.chdir(previous)

    assert result.stdout == f"{tmp_path.resolve()}\n"


@pytest.mark.skipif(sys.platform != "darwin", reason="posix_spawn eligibility is macOS-specific")
def test_helper_never_takes_the_fork_path(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    def forbidden(*args: Any, **kwargs: Any) -> int:
        raise AssertionError("fork_exec forks the whole daemon")

    monkeypatch.setattr(subprocess, "_fork_exec", forbidden)
    assert spawn.run(["pwd"], cwd=tmp_path, capture_output=True, text=True).stdout.strip() == str(
        tmp_path.resolve()
    )

    async def exec_from(directory: Path) -> bytes:
        process = await spawn.create_subprocess_exec(
            "pwd", cwd=directory, stdout=asyncio.subprocess.PIPE
        )
        stdout, _ = await process.communicate()
        return stdout

    assert asyncio.run(exec_from(tmp_path)).decode().strip() == str(tmp_path.resolve())


@pytest.mark.skipif(os.name != "posix", reason="POSIX sessions")
@pytest.mark.parametrize("setsid_unavailable", [False, True])
def test_a_session_leader_starts_without_forking(
    monkeypatch: pytest.MonkeyPatch, setsid_unavailable: bool
) -> None:
    def forbidden(*args: Any, **kwargs: Any) -> int:
        raise AssertionError("fork_exec forks the whole daemon")

    spawned: list[dict[str, Any]] = []
    real_posix_spawn = os.posix_spawn

    def recording_posix_spawn(path: str, argv: Any, env: Any, **kwargs: Any) -> int:
        spawned.append(kwargs)
        if setsid_unavailable and kwargs.get("setsid"):
            raise NotImplementedError("posix_spawn: setsid unavailable on this platform")
        return real_posix_spawn(path, argv, env, **kwargs)

    monkeypatch.setattr(subprocess, "_fork_exec", forbidden)
    monkeypatch.setattr(os, "posix_spawn", recording_posix_spawn)
    program = "import os,sys\nprint(os.getsid(0))\nprint('late', file=sys.stderr)\n"

    async def lead_a_session() -> tuple[int, tuple[bytes, bytes], int]:
        process = await spawn.create_session_exec(sys.executable, "-c", program)
        # Both awaiters share the one reap; a second waitpid would fail with ECHILD.
        output, returncode = await asyncio.gather(process.communicate(), process.wait())
        return process.pid, output, returncode

    pid, (stdout, stderr), returncode = asyncio.run(lead_a_session())

    assert (int(stdout), stderr, returncode) == (pid, b"late\n", 0)
    assert spawned[0]["setsid"] is True


@pytest.mark.skipif(os.name != "posix", reason="POSIX sessions")
@pytest.mark.parametrize("setsid_unavailable", [False, True])
def test_a_session_leader_takes_a_directory_and_its_input_without_forking(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, setsid_unavailable: bool
) -> None:
    def forbidden(*args: Any, **kwargs: Any) -> int:
        raise AssertionError("fork_exec forks the whole daemon")

    spawned: list[tuple[str, bool]] = []
    real_posix_spawn = os.posix_spawn

    def recording_posix_spawn(path: str, argv: Any, env: Any, **kwargs: Any) -> int:
        spawned.append((path, bool(kwargs.get("setsid"))))
        if setsid_unavailable and kwargs.get("setsid"):
            raise NotImplementedError("posix_spawn: setsid unavailable on this platform")
        return real_posix_spawn(path, argv, env, **kwargs)

    monkeypatch.setattr(subprocess, "_fork_exec", forbidden)
    monkeypatch.setattr(os, "posix_spawn", recording_posix_spawn)
    program = "import os,sys\nprint(os.getcwd())\nsys.stdout.write(sys.stdin.read())\n"

    async def lead_from(directory: Path) -> tuple[bytes, bytes]:
        process = await spawn.create_session_exec(
            sys.executable, "-c", program, cwd=directory, input_bytes=b"the prompt\n"
        )
        return await process.communicate()

    stdout, stderr = asyncio.run(lead_from(tmp_path))

    assert (stdout, stderr) == (f"{tmp_path.resolve()}\nthe prompt\n".encode(), b"")
    assert spawned[0] == ("/bin/sh", True)


@pytest.mark.skipif(os.name != "posix", reason="POSIX sessions")
@pytest.mark.parametrize("cancel_count", [1, 2])
def test_cancelled_session_spawn_reaps_its_process(
    monkeypatch: pytest.MonkeyPatch, cancel_count: int
) -> None:
    started = threading.Event()
    release = threading.Event()
    pids: list[int] = []
    real_posix_spawn = os.posix_spawn

    def delayed_spawn(path: str, argv: Any, env: Any, **kwargs: Any) -> int:
        if kwargs.get("setsid"):
            raise NotImplementedError("posix_spawn: setsid unavailable on this platform")
        pid = real_posix_spawn(path, argv, env, **kwargs)
        pids.append(pid)
        started.set()
        assert release.wait(5), "spawn cancellation never released its worker"
        return pid

    monkeypatch.setattr(os, "posix_spawn", delayed_spawn)

    async def cancel_spawn() -> None:
        task = asyncio.create_task(
            spawn.create_session_exec(sys.executable, "-c", "import time; time.sleep(30)")
        )
        try:
            assert await asyncio.to_thread(started.wait, 5), "no child was spawned"
            for _ in range(cancel_count):
                task.cancel()
                # Deliver each cancellation while the spawn worker is still held.
                await asyncio.sleep(0)
        finally:
            release.set()
        with pytest.raises(asyncio.CancelledError):
            await task

    asyncio.run(cancel_spawn())
    assert len(pids) == 1
    with pytest.raises(ProcessLookupError):
        os.kill(pids[0], 0)


@pytest.mark.skipif(os.name != "posix", reason="POSIX sessions")
def test_fallback_session_is_ready_for_immediate_group_kill(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    real_posix_spawn = os.posix_spawn

    def unsupported_setsid(path: str, argv: Any, env: Any, **kwargs: Any) -> int:
        if kwargs.get("setsid"):
            raise NotImplementedError("posix_spawn: setsid unavailable on this platform")
        return real_posix_spawn(path, argv, env, **kwargs)

    monkeypatch.setattr(os, "posix_spawn", unsupported_setsid)

    async def kill_group() -> None:
        process = await spawn.create_session_exec(
            sys.executable, "-c", "import time; time.sleep(30)"
        )
        try:
            assert os.getsid(process.pid) == process.pid
            os.killpg(process.pid, 9)
        finally:
            try:
                process.kill()
            except ProcessLookupError:
                pass
            await process.communicate()
        assert await process.wait() == -9

    asyncio.run(kill_group())


@pytest.mark.skipif(os.name != "posix", reason="POSIX sessions")
def test_fallback_restores_target_signal_defaults(monkeypatch: pytest.MonkeyPatch) -> None:
    real_posix_spawn = os.posix_spawn

    def unsupported_setsid(path: str, argv: Any, env: Any, **kwargs: Any) -> int:
        if kwargs.get("setsid"):
            raise NotImplementedError("posix_spawn: setsid unavailable on this platform")
        return real_posix_spawn(path, argv, env, **kwargs)

    monkeypatch.setattr(os, "posix_spawn", unsupported_setsid)

    async def signal_child() -> None:
        process = await spawn.create_session_exec("/bin/sh", "-c", "kill -PIPE $$; printf survived")
        assert await process.communicate() == (b"", b"")
        assert await process.wait() == -signal.SIGPIPE

    asyncio.run(signal_child())


@pytest.mark.skipif(os.name != "posix", reason="POSIX sessions")
@pytest.mark.parametrize("setsid_unavailable", [False, True])
def test_session_spawn_reports_exec_format_errors(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, setsid_unavailable: bool
) -> None:
    invalid = tmp_path / "invalid-command"
    invalid.write_text("invalid executable\n")
    invalid.chmod(0o755)
    real_posix_spawn = os.posix_spawn

    def spawn_with_optional_setsid(path: str, argv: Any, env: Any, **kwargs: Any) -> int:
        if setsid_unavailable and kwargs.get("setsid"):
            raise NotImplementedError("posix_spawn: setsid unavailable on this platform")
        return real_posix_spawn(path, argv, env, **kwargs)

    monkeypatch.setattr(os, "posix_spawn", spawn_with_optional_setsid)
    with pytest.raises(OSError) as error:
        asyncio.run(spawn.create_session_exec(str(invalid)))
    assert error.value.errno == errno.ENOEXEC


@pytest.mark.skipif(os.name != "posix", reason="POSIX sessions")
def test_a_session_leader_that_is_not_installed_fails_to_start(tmp_path: Path) -> None:
    missing = "gobby-no-such-program"

    with pytest.raises(FileNotFoundError) as raised:
        asyncio.run(spawn.create_session_exec(missing, cwd=tmp_path))

    assert raised.value.filename == missing


def test_a_thread_deadline_caps_the_callers_run_timeout(monkeypatch: pytest.MonkeyPatch) -> None:
    timeouts: list[float] = []

    def record(*_args: Any, **kwargs: Any) -> subprocess.CompletedProcess[bytes]:
        timeouts.append(kwargs["timeout"])
        return subprocess.CompletedProcess([], 0, b"", b"")

    monkeypatch.setattr(subprocess, "run", record)
    with spawn.thread_deadline(time.monotonic() + 2):
        spawn.run([sys.executable, "--version"], timeout=10)
        spawn.run([sys.executable, "--version"])
        spawn.run([sys.executable, "--version"], timeout=0.5)
    spawn.run([sys.executable, "--version"], timeout=10)

    capped, uncapped_default, shorter, outside = timeouts
    assert 0 < capped <= 2
    assert 0 < uncapped_default <= 2
    assert shorter == 0.5
    assert outside == 10


def test_a_run_after_its_thread_deadline_raises_without_starting(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    started: list[object] = []
    monkeypatch.setattr(subprocess, "run", lambda *args, **_kwargs: started.append(args))

    with (
        spawn.thread_deadline(time.monotonic() - 1),
        pytest.raises(subprocess.TimeoutExpired),
    ):
        spawn.run([sys.executable, "--version"], timeout=10)

    assert started == []
