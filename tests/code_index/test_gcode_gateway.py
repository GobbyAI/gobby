"""Tests for the gcode graph gateway."""

from __future__ import annotations

import asyncio
import os
import signal
import sys
import tomllib
from collections.abc import Mapping
from pathlib import Path
from typing import Any

import pytest

from gobby.code_index import gcode_gateway
from gobby.code_index.gcode_gateway import (
    MIN_GCODE_PRUNE_BUDGET_VERSION,
    GcodeBusyError,
    GcodeCommandError,
    GcodeDaemonConfigUnavailableError,
    GcodeFalkorTransportError,
    GcodeGateway,
    GcodeGatewayError,
    GcodeIndexedFileNotFoundError,
    GcodeInputValidationError,
    GcodeJsonError,
    GcodeProjectNotFoundError,
    GcodeTimeoutError,
    GcodeUnavailableError,
    GcodeVersionError,
)
from gobby.install.version_pins import MANAGED_BIN_VERSION_PINS
from gobby.utils import spawn

pytestmark = [pytest.mark.unit, pytest.mark.asyncio]
GCODE_PIN = MANAGED_BIN_VERSION_PINS["gcode"]
GCODE_PIN_STDOUT = f"gcode {GCODE_PIN}\n".encode()
PRUNE_BUDGET_VERSION_STDOUT = f"gcode {MIN_GCODE_PRUNE_BUDGET_VERSION}\n".encode()


async def test_vector_rebuild_hands_the_caller_env_and_timeout_to_the_child(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    """The nightly grant env and budget reach the rebuild child, not the gateway default."""
    processes = [
        FakeProcess(stdout=PRUNE_BUDGET_VERSION_STDOUT),
        FakeProcess(stdout=b'{"success": true, "rebuilt": true}'),
    ]
    spawned: list[tuple[tuple[Any, ...], Mapping[str, str] | None]] = []

    async def fake_create_session_exec(
        *args: Any,
        env: Mapping[str, str] | None = None,
        **_kwargs: Any,
    ) -> FakeProcess:
        spawned.append((args, env))
        return processes.pop(0)

    monkeypatch.setattr(spawn, "create_session_exec", fake_create_session_exec)
    timeouts: list[float | None] = []

    async def fake_wait_for(awaitable: Any, timeout: float | None = None) -> Any:
        timeouts.append(timeout)
        return await awaitable

    monkeypatch.setattr(asyncio, "wait_for", fake_wait_for)
    gateway = GcodeGateway(binary="/tmp/gcode", timeout_seconds=7.0, rebuild_timeout_seconds=42.0)
    grant = {"GOBBY_TEST_GRANT": "grant"}

    assert await gateway.vector_rebuild(tmp_path, timeout=5.0, env=grant) == {
        "success": True,
        "rebuilt": True,
    }

    args, env = spawned[-1]
    assert args[1:3] == ("vector", "rebuild")
    assert env == grant
    assert timeouts[-1] == 5.0


async def test_maintenance_index_full_forces_the_full_index_flag(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    """A forced maintenance index reaches the child as --full, after the existing args."""
    processes = [
        FakeProcess(stdout=GCODE_PIN_STDOUT),
        FakeProcess(stdout=b'{"status": "ok"}'),
    ]
    calls = _patch_subprocess(monkeypatch, processes)
    gateway = GcodeGateway(binary="/tmp/gcode")

    await gateway.maintenance_index(tmp_path, full=True)

    assert calls[1] == (
        "/tmp/gcode",
        "index",
        "--project",
        str(tmp_path),
        "--skip-if-locked",
        "--full",
    )


async def test_maintenance_index_default_keeps_the_incremental_argv(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    """Routine maintenance stays incremental: no --full unless the caller asks for it."""
    processes = [
        FakeProcess(stdout=GCODE_PIN_STDOUT),
        FakeProcess(stdout=b'{"status": "ok"}'),
    ]
    calls = _patch_subprocess(monkeypatch, processes)
    gateway = GcodeGateway(binary="/tmp/gcode")

    await gateway.maintenance_index(tmp_path)

    assert calls[1] == ("/tmp/gcode", "index", "--project", str(tmp_path), "--skip-if-locked")


async def test_managed_gcode_pin_matches_prune_budget_floor() -> None:
    assert GCODE_PIN == MIN_GCODE_PRUNE_BUDGET_VERSION


async def test_prune_budget_version_matches_gcode_crate_version() -> None:
    repo_root = Path(__file__).resolve().parents[2]
    manifest = tomllib.loads(
        (repo_root / "crates" / "gcode" / "Cargo.toml").read_text(encoding="utf-8")
    )

    assert MIN_GCODE_PRUNE_BUDGET_VERSION == manifest["package"]["version"]


class FakeProcess:
    def __init__(
        self,
        *,
        returncode: int = 0,
        stdout: bytes = b'{"success": true}',
        stderr: bytes = b"",
        timeout: bool = False,
    ) -> None:
        self.returncode = returncode
        self.stdout = stdout
        self.stderr = stderr
        self.timeout = timeout
        self.killed = False
        self.waited = False
        self._released = asyncio.Event()
        self.started = asyncio.Event()

    async def communicate(self) -> tuple[bytes, bytes]:
        self.started.set()
        if self.timeout:
            await self._released.wait()
        return self.stdout, self.stderr

    def kill(self) -> None:
        self.killed = True
        self._released.set()

    async def wait(self) -> None:
        self.waited = True


def _patch_subprocess(
    monkeypatch: pytest.MonkeyPatch,
    processes: list[FakeProcess],
) -> list[tuple[Any, ...]]:
    calls: list[tuple[Any, ...]] = []

    async def fake_create_session_exec(*args: Any, **_kwargs: Any) -> FakeProcess:
        calls.append(args)
        return processes.pop(0)

    monkeypatch.setattr("gobby.utils.spawn.create_session_exec", fake_create_session_exec)
    return calls


async def test_gateway_checks_version_once_and_builds_sync_file_args(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    processes = [
        FakeProcess(stdout=GCODE_PIN_STDOUT),
        FakeProcess(stdout=b'{"status": "ok"}'),
        FakeProcess(stdout=b'{"nodes": []}'),
    ]
    calls = _patch_subprocess(monkeypatch, processes)
    gateway = GcodeGateway(binary="/tmp/gcode")

    assert await gateway.graph_sync_file(tmp_path, "src/app.py") == {"status": "ok"}
    assert await gateway.graph_overview(tmp_path, limit=25) == {"nodes": []}

    assert calls == [
        ("/tmp/gcode", "--version"),
        (
            "/tmp/gcode",
            "graph",
            "sync-file",
            "--file=src/app.py",
            "--project",
            str(tmp_path),
            "--allow-missing-indexed-file",
            "--format",
            "json",
        ),
        (
            "/tmp/gcode",
            "graph",
            "overview",
            "--project",
            str(tmp_path),
            "--limit",
            "25",
            "--format",
            "json",
        ),
    ]
    assert gateway.checked_version == GCODE_PIN


async def test_gateway_forwards_success_stderr_once(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    processes = [
        FakeProcess(stdout=GCODE_PIN_STDOUT),
        FakeProcess(stdout=b'{"status": "ok"}', stderr=b"gcode diagnostic\n"),
    ]
    _patch_subprocess(monkeypatch, processes)
    gateway = GcodeGateway(binary="/tmp/gcode")

    assert await gateway.graph_sync_file(tmp_path, "src/app.py") == {"status": "ok"}

    assert capsys.readouterr().err == "gcode diagnostic\n"


async def test_gateway_forwards_sync_file_timeouts(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    processes = [
        FakeProcess(stdout=GCODE_PIN_STDOUT),
        FakeProcess(stdout=b'{"status": "ok"}'),
        FakeProcess(stdout=b'{"success": true, "file": "-app.py"}'),
    ]
    calls = _patch_subprocess(monkeypatch, processes)
    timeouts: list[float | None] = []

    async def fake_wait_for(awaitable: Any, timeout: float | None = None) -> Any:
        timeouts.append(timeout)
        return await awaitable

    monkeypatch.setattr(asyncio, "wait_for", fake_wait_for)
    gateway = GcodeGateway(binary="/tmp/gcode", timeout_seconds=7.0)

    # A repository file may be named like an option; it must still sync.
    assert await gateway.graph_sync_file(tmp_path, "-app.py", timeout=31.0) == {"status": "ok"}
    assert await gateway.vector_sync_file(tmp_path, "-app.py", timeout=32.0) == {
        "success": True,
        "file": "-app.py",
    }

    assert timeouts == [7.0, 31.0, 32.0]
    assert calls[1:] == [
        (
            "/tmp/gcode",
            "graph",
            "sync-file",
            "--file=-app.py",
            "--project",
            str(tmp_path),
            "--allow-missing-indexed-file",
            "--format",
            "json",
        ),
        (
            "/tmp/gcode",
            "vector",
            "sync-file",
            "--file=-app.py",
            "--project",
            str(tmp_path),
            "--allow-missing-indexed-file",
            "--format",
            "json",
        ),
    ]


async def test_gateway_builds_clear_and_rebuild_args(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    processes = [
        FakeProcess(stdout=GCODE_PIN_STDOUT),
        FakeProcess(stdout=b'{"success": true}'),
        FakeProcess(stdout=b'{"success": true}'),
    ]
    calls = _patch_subprocess(monkeypatch, processes)
    gateway = GcodeGateway(binary="/tmp/gcode")

    await gateway.graph_clear("proj-1")
    await gateway.graph_rebuild(tmp_path)

    assert calls[1:] == [
        (
            "/tmp/gcode",
            "graph",
            "clear",
            "--project-id=proj-1",
            "--format",
            "json",
        ),
        (
            "/tmp/gcode",
            "graph",
            "rebuild",
            "--project",
            str(tmp_path),
            "--format",
            "json",
        ),
    ]


async def test_graph_projects_reads_the_project_ids_list(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    """The listing runs through the given root and returns the namespaces gcode printed."""
    processes = [
        FakeProcess(stdout=GCODE_PIN_STDOUT),
        FakeProcess(stdout=b'{"project_ids": ["11111111-1111-4111-8111-111111111111"]}'),
    ]
    calls = _patch_subprocess(monkeypatch, processes)
    gateway = GcodeGateway(binary="/tmp/gcode")

    project_ids = await gateway.graph_projects(tmp_path)

    assert project_ids == ["11111111-1111-4111-8111-111111111111"]
    assert calls[1] == (
        "/tmp/gcode",
        "graph",
        "projects",
        "--project",
        str(tmp_path),
        "--format",
        "json",
    )


@pytest.mark.parametrize(
    "stdout",
    [b'{"success": true}', b'{"project_ids": "one-id"}', b'{"project_ids": [1]}'],
)
async def test_graph_projects_refuses_output_without_a_string_list(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
    stdout: bytes,
) -> None:
    """A malformed answer is an error, never an empty listing that adopts nothing silently."""
    _patch_subprocess(
        monkeypatch, [FakeProcess(stdout=GCODE_PIN_STDOUT), FakeProcess(stdout=stdout)]
    )
    gateway = GcodeGateway(binary="/tmp/gcode")

    with pytest.raises(GcodeJsonError, match="project_ids"):
        await gateway.graph_projects(tmp_path)


async def test_gateway_passes_option_like_project_id_as_a_value_on_clear(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    processes = [
        FakeProcess(stdout=GCODE_PIN_STDOUT),
        FakeProcess(stdout=b'{"success": true}'),
        FakeProcess(stdout=b'{"success": true}'),
    ]
    calls = _patch_subprocess(monkeypatch, processes)
    gateway = GcodeGateway(binary="/tmp/gcode")

    await gateway.graph_clear("--help")
    await gateway.vector_clear(project_id="--help")

    assert calls[1:] == [
        ("/tmp/gcode", "graph", "clear", "--project-id=--help", "--format", "json"),
        ("/tmp/gcode", "vector", "clear", "--project-id=--help", "--format", "json"),
    ]


async def test_incremental_index_enables_phase_timing_without_mutating_launch_env(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    processes = [FakeProcess(stdout=GCODE_PIN_STDOUT), FakeProcess(stdout=b"{}")]
    captured_envs: list[dict[str, str] | None] = []

    async def create_process(*args: str, env: Mapping[str, str] | None = None) -> FakeProcess:
        captured_envs.append(dict(env) if env is not None else None)
        return processes.pop(0)

    monkeypatch.setattr("gobby.utils.spawn.create_session_exec", create_process)
    launch_env = {"GOBBY_HOME": str(tmp_path), "EXISTING_LAUNCH_SETTING": "kept"}
    gateway = GcodeGateway(binary="/tmp/gcode")
    await gateway.incremental_index(tmp_path, ["src/app.py"], env=launch_env)

    assert captured_envs[1] == {**launch_env, "GCODE_INDEX_TIMINGS": "1"}
    assert "GCODE_INDEX_TIMINGS" not in launch_env


@pytest.mark.asyncio
async def test_gateway_builds_incremental_index_args(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    processes = [
        FakeProcess(stdout=GCODE_PIN_STDOUT),
        FakeProcess(
            stdout=b'{"completed_files": ["src/app.py"], "busy_files": []}',
            stderr=b"gcode_index_phase phase=command.index event=end\ngcode diagnostic\n",
        ),
    ]
    calls = _patch_subprocess(monkeypatch, processes)
    gateway = GcodeGateway(binary="/tmp/gcode")

    result = await gateway.incremental_index(
        tmp_path,
        ["src/app.py", "-l"],
        timeout=11,
    )

    assert result.success is True
    assert "gcode_index_phase " in result.stderr
    assert capsys.readouterr().err == "gcode diagnostic\n"
    assert calls[1] == (
        "/tmp/gcode",
        "index",
        "--project",
        str(tmp_path),
        "--files=src/app.py",
        "--files=-l",
        "--quiet",
        "--skip-if-locked",
        "--format",
        "json",
    )
    assert result.timeout_seconds == 11


async def test_gateway_preserves_bounded_partial_output_on_incremental_timeout(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    timeout_proc = FakeProcess(
        stdout=b"partial-json",
        stderr=b"x" * 5000 + b"\nstage=discovery elapsed_ms=29900",
        timeout=True,
    )
    processes = [FakeProcess(stdout=GCODE_PIN_STDOUT), timeout_proc]
    _patch_subprocess(monkeypatch, processes)
    gateway = GcodeGateway(binary="/tmp/gcode")
    await gateway._ensure_version()
    gateway._timeout_seconds = 0.01

    result = await gateway.incremental_index(tmp_path, ["src/app.py"])

    assert result.timed_out is True
    assert result.returncode is None
    assert result.stdout == "partial-json"
    assert len(result.stderr.encode()) <= 4096
    assert "earlier bytes omitted" in result.stderr
    assert "stage=discovery elapsed_ms=29900" in result.stderr
    assert "gcode timed out after 0.01s" in result.stderr
    assert timeout_proc.killed is True
    assert timeout_proc.waited is True


async def test_gateway_vector_clear_by_project_id_can_drop_collection(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    processes = [
        FakeProcess(stdout=GCODE_PIN_STDOUT),
        FakeProcess(stdout=b'{"status": "ok", "action": "clear"}'),
    ]
    calls = _patch_subprocess(monkeypatch, processes)
    gateway = GcodeGateway(binary="/tmp/gcode")

    result = await gateway.vector_clear(
        project_id="11111111-1111-1111-1111-111111111111",
        drop_collection=True,
        env={"GOBBY_MANAGED_EXECUTION_BOOTSTRAP": "/tmp/grant.json"},
    )

    assert result == {"status": "ok", "action": "clear"}
    assert calls[1] == (
        "/tmp/gcode",
        "vector",
        "clear",
        "--project-id=11111111-1111-1111-1111-111111111111",
        "--drop-collection",
        "--format",
        "json",
    )


async def test_gateway_builds_vector_and_prune_args_with_timeouts(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    processes = [
        FakeProcess(stdout=PRUNE_BUDGET_VERSION_STDOUT),
        FakeProcess(stdout=b'{"success": true, "file": "src/app.py"}'),
        FakeProcess(stdout=b'{"success": true, "cleared": true}'),
        FakeProcess(stdout=b'{"success": true, "rebuilt": true}'),
        FakeProcess(stdout=b"No stale projects found."),
        FakeProcess(stdout=b"indexed"),
        FakeProcess(stdout=b'{"indexed_files": 1}'),
        FakeProcess(stdout=b"targeted prune"),
        FakeProcess(stdout=b"invalidated"),
    ]
    calls = _patch_subprocess(monkeypatch, processes)
    timeouts: list[float | None] = []

    async def fake_wait_for(awaitable: Any, timeout: float | None = None) -> Any:
        timeouts.append(timeout)
        return await awaitable

    monkeypatch.setattr(asyncio, "wait_for", fake_wait_for)
    gateway = GcodeGateway(binary="/tmp/gcode", timeout_seconds=7.0, rebuild_timeout_seconds=42.0)

    assert await gateway.vector_sync_file(tmp_path, "src/app.py") == {
        "success": True,
        "file": "src/app.py",
    }
    assert await gateway.vector_clear(tmp_path) == {"success": True, "cleared": True}
    assert await gateway.vector_rebuild(tmp_path) == {"success": True, "rebuilt": True}
    assert await gateway.prune(tmp_path) == {
        "success": True,
        "output": "No stale projects found.",
    }
    maintenance_result = await gateway.maintenance_index(tmp_path, timeout=11)
    nightly_result = await gateway.nightly_repair(tmp_path, timeout=12)
    targeted_prune_result = await gateway.prune_project_for_maintenance(
        tmp_path, retention_days=45, max_seconds=90, timeout=14
    )
    invalidate_result = await gateway.invalidate_project_by_id("project-1", timeout=15)

    assert maintenance_result.success is True
    assert nightly_result.success is True
    assert targeted_prune_result.success is True
    assert invalidate_result.success is True
    assert timeouts == [7.0, 7.0, 42.0, 42.0, 42.0, 11, 12, 14, 15]
    assert calls[1:] == [
        (
            "/tmp/gcode",
            "vector",
            "sync-file",
            "--file=src/app.py",
            "--project",
            str(tmp_path),
            "--allow-missing-indexed-file",
            "--format",
            "json",
        ),
        (
            "/tmp/gcode",
            "vector",
            "clear",
            "--project",
            str(tmp_path),
            "--format",
            "json",
        ),
        (
            "/tmp/gcode",
            "vector",
            "rebuild",
            "--project",
            str(tmp_path),
            "--format",
            "json",
        ),
        (
            "/tmp/gcode",
            "prune",
            "--force",
            "--project",
            str(tmp_path),
            "--format",
            "json",
        ),
        (
            "/tmp/gcode",
            "index",
            "--project",
            str(tmp_path),
            "--skip-if-locked",
        ),
        (
            "/tmp/gcode",
            "repair",
            "--project",
            str(tmp_path),
            "--format",
            "json",
        ),
        (
            "/tmp/gcode",
            "prune",
            "--force",
            "--project",
            str(tmp_path),
            "--retention-days",
            "45",
            "--max-seconds",
            "90",
        ),
        (
            "/tmp/gcode",
            "invalidate",
            "--project-id=project-1",
            "--force",
        ),
    ]


@pytest.mark.asyncio
async def test_gateway_builds_graph_read_args(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    processes = [
        FakeProcess(stdout=GCODE_PIN_STDOUT),
        FakeProcess(stdout=b'{"nodes": []}'),
        FakeProcess(stdout=b'{"nodes": []}'),
        FakeProcess(stdout=b'{"nodes": []}'),
        FakeProcess(stdout=b'{"nodes": []}'),
        FakeProcess(stdout=b'{"path": []}'),
    ]
    calls = _patch_subprocess(monkeypatch, processes)
    gateway = GcodeGateway(binary="/tmp/gcode")

    # Option values that start with '-' stay attached to their option.
    await gateway.graph_file(tmp_path, "-app.py")
    await gateway.graph_neighbors(tmp_path, "-sym-1", limit=7)
    await gateway.graph_blast_radius(tmp_path, symbol_id="-sym-1", depth=2, limit=9)
    await gateway.graph_blast_radius(tmp_path, file_path="-app.py", depth=4, limit=11)
    await gateway.symbol_path(tmp_path, "from-symbol", "to-symbol", 8)

    assert calls[1:] == [
        (
            "/tmp/gcode",
            "graph",
            "file",
            "--file=-app.py",
            "--project",
            str(tmp_path),
            "--format",
            "json",
        ),
        (
            "/tmp/gcode",
            "graph",
            "neighbors",
            "--symbol-id=-sym-1",
            "--project",
            str(tmp_path),
            "--limit",
            "7",
            "--format",
            "json",
        ),
        (
            "/tmp/gcode",
            "graph",
            "blast-radius",
            "--project",
            str(tmp_path),
            "--symbol-id=-sym-1",
            "--depth",
            "2",
            "--limit",
            "9",
            "--format",
            "json",
        ),
        (
            "/tmp/gcode",
            "graph",
            "blast-radius",
            "--project",
            str(tmp_path),
            "--file=-app.py",
            "--depth",
            "4",
            "--limit",
            "11",
            "--format",
            "json",
        ),
        (
            "/tmp/gcode",
            "path",
            "from-symbol",
            "to-symbol",
            "--project",
            str(tmp_path),
            "--max-depth",
            "8",
            "--format",
            "json",
        ),
    ]


@pytest.mark.parametrize(
    ("invalid_value", "expected_reason"),
    [
        ("/tmp/app.py", "value must not be an absolute path"),
        ("src/../app.py", "value must not contain '..' segments"),
    ],
)
@pytest.mark.parametrize("operation", ["sync_file", "graph_file", "blast_radius"])
async def test_gateway_rejects_invalid_file_paths_before_subprocess(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
    operation: str,
    invalid_value: str,
    expected_reason: str,
) -> None:
    calls = _patch_subprocess(monkeypatch, [])
    gateway = GcodeGateway(binary="/tmp/gcode")

    with pytest.raises(GcodeInputValidationError, match=expected_reason):
        if operation == "sync_file":
            await gateway.graph_sync_file(tmp_path, invalid_value)
        elif operation == "graph_file":
            await gateway.graph_file(tmp_path, invalid_value)
        else:
            await gateway.graph_blast_radius(tmp_path, file_path=invalid_value)

    assert calls == []


@pytest.mark.parametrize(
    ("invalid_value", "expected_reason"),
    [
        ("/sym-1", "value must not be an absolute path"),
        ("symbols/../sym-1", "value must not contain '..' segments"),
    ],
)
@pytest.mark.parametrize("operation", ["neighbors", "blast_radius"])
async def test_gateway_rejects_invalid_symbol_ids_before_subprocess(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
    operation: str,
    invalid_value: str,
    expected_reason: str,
) -> None:
    calls = _patch_subprocess(monkeypatch, [])
    gateway = GcodeGateway(binary="/tmp/gcode")

    with pytest.raises(GcodeInputValidationError, match=expected_reason):
        if operation == "neighbors":
            await gateway.graph_neighbors(tmp_path, invalid_value)
        else:
            await gateway.graph_blast_radius(tmp_path, symbol_id=invalid_value)

    assert calls == []


async def test_gateway_rejects_option_like_path_queries_before_subprocess(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    calls = _patch_subprocess(monkeypatch, [])
    gateway = GcodeGateway(binary="/tmp/gcode")

    # `gcode path` takes positional queries, which cannot be attached to an option.
    with pytest.raises(GcodeInputValidationError, match="symbol_a: value must not start with '-'"):
        await gateway.symbol_path(tmp_path, "--help", "to-symbol", 8)
    with pytest.raises(GcodeInputValidationError, match="symbol_b: value must not start with '-'"):
        await gateway.symbol_path(tmp_path, "from-symbol", "-x", 8)

    assert calls == []


async def test_gateway_rejects_blast_radius_without_target(tmp_path: Path) -> None:
    gateway = GcodeGateway(binary="/tmp/gcode")

    with pytest.raises(ValueError, match="exactly one"):
        await gateway.graph_blast_radius(tmp_path)


async def test_gateway_rejects_blast_radius_with_multiple_targets(tmp_path: Path) -> None:
    gateway = GcodeGateway(binary="/tmp/gcode")

    with pytest.raises(ValueError, match="exactly one"):
        await gateway.graph_blast_radius(tmp_path, symbol_id="sym-1", file_path="src/app.py")


async def test_gateway_rejects_stale_version(monkeypatch: pytest.MonkeyPatch) -> None:
    _patch_subprocess(monkeypatch, [FakeProcess(stdout=b"gcode 0.0.0\n")])
    gateway = GcodeGateway(binary="/tmp/gcode")

    with pytest.raises(GcodeVersionError, match=f"gcode >= {GCODE_PIN} required"):
        await gateway.graph_clear("proj-1")


@pytest.mark.parametrize("resolver", [None, lambda: True])
async def test_pin_project_pins_when_code_indexing_is_on_or_unset(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
    resolver: Any,
) -> None:
    monkeypatch.setattr(gcode_gateway, "_code_index_enabled", resolver)
    calls = _patch_subprocess(monkeypatch, [FakeProcess(stdout=GCODE_PIN_STDOUT), FakeProcess()])

    await GcodeGateway(binary="/tmp/gcode").pin_project(tmp_path)

    assert calls == [
        ("/tmp/gcode", "--version"),
        ("/tmp/gcode", "pin", "--quiet", "--project", str(tmp_path)),
    ]


async def test_pin_project_skips_pin_when_code_indexing_is_off(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    monkeypatch.setattr(gcode_gateway, "_code_index_enabled", lambda: False)
    calls = _patch_subprocess(monkeypatch, [FakeProcess(stdout=GCODE_PIN_STDOUT), FakeProcess()])

    await GcodeGateway(binary="/tmp/gcode").pin_project(tmp_path)

    assert calls == []


async def test_pin_project_keeps_named_failure_when_code_indexing_is_on(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    monkeypatch.setattr(gcode_gateway, "_code_index_enabled", lambda: True)
    _patch_subprocess(
        monkeypatch,
        [
            FakeProcess(stdout=GCODE_PIN_STDOUT),
            FakeProcess(
                returncode=1,
                stdout=b"",
                stderr=b"parent code index missing for /tmp/repo (00000000)\n",
            ),
        ],
    )

    with pytest.raises(GcodeGatewayError, match="parent code index missing"):
        await GcodeGateway(binary="/tmp/gcode").pin_project(tmp_path)


async def test_gateway_prune_refuses_outdated_binary(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    calls = _patch_subprocess(monkeypatch, [FakeProcess(stdout=b"gcode 1.6.1\n")])
    gateway = GcodeGateway(binary="/tmp/gcode")

    with pytest.raises(
        GcodeVersionError,
        match=(rf"gcode >= {GCODE_PIN} required; found 1\.6\.1"),
    ):
        await gateway.prune_project_for_maintenance(
            tmp_path,
            retention_days=1,
            max_seconds=90,
        )

    assert calls == [("/tmp/gcode", "--version")]


async def test_gateway_raises_for_invalid_json(monkeypatch: pytest.MonkeyPatch) -> None:
    processes = [
        FakeProcess(stdout=GCODE_PIN_STDOUT),
        FakeProcess(stdout=b"not-json"),
    ]
    _patch_subprocess(monkeypatch, processes)
    gateway = GcodeGateway(binary="/tmp/gcode")

    with pytest.raises(GcodeJsonError, match="invalid JSON"):
        await gateway.graph_clear("proj-1")


async def test_gateway_raises_for_timeout(monkeypatch: pytest.MonkeyPatch) -> None:
    timeout_proc = FakeProcess(
        stdout=b"",
        stderr=b"stage=graph-clear elapsed_ms=9",
        timeout=True,
    )
    processes = [
        FakeProcess(stdout=GCODE_PIN_STDOUT),
        timeout_proc,
    ]
    _patch_subprocess(monkeypatch, processes)
    gateway = GcodeGateway(binary="/tmp/gcode")
    await gateway._ensure_version()
    gateway._timeout_seconds = 0.01

    with pytest.raises(GcodeTimeoutError, match="stderr tail: stage=graph-clear") as exc_info:
        await gateway.graph_clear("proj-1")

    assert exc_info.value.stdout == ""
    assert exc_info.value.stderr == "stage=graph-clear elapsed_ms=9"
    assert timeout_proc.killed is True
    assert timeout_proc.waited is True


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX process-group contract")
async def test_gateway_timeout_reaps_child_holding_pipes(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    ready = asyncio.Event()

    def child_ready(_reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        ready.set()
        writer.close()

    async with await asyncio.start_server(child_ready, "127.0.0.1", 0) as server:
        port = server.sockets[0].getsockname()[1]
        program = (
            "import os,signal,socket,sys\n"
            "if os.getpid() != os.getpgrp():\n"
            "    os.setsid()\n"
            "print('partial-output',flush=True)\n"
            "print('stage=child-held-pipes',file=sys.stderr,flush=True)\n"
            "if os.fork() == 0:\n"
            "    signal.pause()\n"
            f"socket.create_connection(('127.0.0.1',{port})).close()\n"
            "signal.pause()\n"
        )
        gateway = GcodeGateway(binary=sys.executable, timeout_seconds=0.25)
        process = await spawn.create_session_exec(sys.executable, "-c", program)

        async def ready_process(*_args: str, **_kwargs: Any) -> spawn.SessionProcess:
            return process

        monkeypatch.setattr("gobby.utils.spawn.create_session_exec", ready_process)

        try:
            # The signal follows both output writes and the pipe-holding fork.
            # Bound startup separately from the unchanged communication timeout.
            async with asyncio.timeout(10.0):
                await ready.wait()
            with pytest.raises(GcodeTimeoutError) as exc_info:
                await asyncio.wait_for(
                    gateway._run_command(
                        [sys.executable, "-c", program],
                        check_version=False,
                    ),
                    timeout=2.0,
                )

            assert exc_info.value.stdout == "partial-output"
            assert exc_info.value.stderr == "stage=child-held-pipes"
            assert process.returncode is not None and process.returncode < 0
            with pytest.raises(ProcessLookupError):
                os.killpg(process.pid, 0)
        finally:
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            await process.wait()


async def test_gateway_cleans_up_process_when_cancelled(monkeypatch: pytest.MonkeyPatch) -> None:
    cancelled_proc = FakeProcess(timeout=True)
    processes = [
        FakeProcess(stdout=GCODE_PIN_STDOUT),
        cancelled_proc,
    ]
    _patch_subprocess(monkeypatch, processes)
    gateway = GcodeGateway(binary="/tmp/gcode")

    command = asyncio.create_task(gateway.graph_clear("proj-1"))
    await asyncio.wait_for(cancelled_proc.started.wait(), timeout=1.0)
    command.cancel()
    with pytest.raises(asyncio.CancelledError):
        await command

    assert cancelled_proc.killed is True
    assert cancelled_proc.waited is True


async def test_gateway_raises_when_binary_missing(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr("gobby.code_index.gcode_gateway.resolve_native_bin", lambda _name: None)
    gateway = GcodeGateway()

    with pytest.raises(GcodeUnavailableError, match="gcode is not installed"):
        await gateway.graph_clear("proj-1")


async def test_gateway_raises_for_nonzero_command(
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    processes = [
        FakeProcess(stdout=GCODE_PIN_STDOUT),
        FakeProcess(returncode=2, stderr=b"boom"),
    ]
    _patch_subprocess(monkeypatch, processes)
    gateway = GcodeGateway(binary="/tmp/gcode")

    with pytest.raises(GcodeCommandError, match="gcode exited 2: boom"):
        await gateway.graph_clear("proj-1")

    assert capsys.readouterr().err == ""


async def test_gateway_classifies_structured_file_lock_contention(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    processes = [
        FakeProcess(stdout=GCODE_PIN_STDOUT),
        FakeProcess(
            returncode=3,
            stdout=b'{"completed_files": [], "busy_files": ["src/app.py"]}',
        ),
    ]
    _patch_subprocess(monkeypatch, processes)
    gateway = GcodeGateway(binary="/tmp/gcode")

    with pytest.raises(GcodeBusyError) as exc_info:
        await gateway.graph_sync_file(tmp_path, "src/app.py")

    assert exc_info.value.busy_files == ("src/app.py",)


async def test_gateway_does_not_misclassify_unstructured_exit_three(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    processes = [
        FakeProcess(stdout=GCODE_PIN_STDOUT),
        FakeProcess(returncode=3, stdout=b"{}", stderr=b"real failure"),
    ]
    _patch_subprocess(monkeypatch, processes)
    gateway = GcodeGateway(binary="/tmp/gcode")

    with pytest.raises(GcodeCommandError) as exc_info:
        await gateway.graph_sync_file(tmp_path, "src/app.py")

    assert type(exc_info.value) is GcodeCommandError
    assert exc_info.value.stderr == "real failure"


async def test_gateway_classifies_grant_timeout(
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    stderr = b'{"error":"timeout","message":"grant operation timed out"}'
    processes = [
        FakeProcess(stdout=GCODE_PIN_STDOUT),
        FakeProcess(returncode=2, stderr=stderr),
    ]
    _patch_subprocess(monkeypatch, processes)
    gateway = GcodeGateway(binary="/tmp/gcode")

    with pytest.raises(GcodeTimeoutError, match="grant operation timed out") as caught:
        await gateway.vector_sync_file(Path("/tmp/project"), "src/app.py")

    assert caught.value.stderr == stderr.decode()
    assert capsys.readouterr().err == ""


@pytest.mark.parametrize("error_code", ["managed_capability_missing", "io", "expired"])
async def test_gateway_preserves_permanent_grant_error_classification(
    error_code: str,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    stderr = f'{{"error":"{error_code}","message":"grant rejected"}}'.encode()
    processes = [
        FakeProcess(stdout=GCODE_PIN_STDOUT),
        FakeProcess(returncode=2, stderr=stderr),
    ]
    _patch_subprocess(monkeypatch, processes)
    gateway = GcodeGateway(binary="/tmp/gcode")

    with pytest.raises(GcodeCommandError, match="grant rejected") as caught:
        await gateway.vector_sync_file(Path("/tmp/project"), "src/app.py")

    assert caught.value.stderr == stderr.decode()
    assert processes == []


async def test_gateway_classifies_daemon_config_transport_without_forwarding_stderr(
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    stderr = (
        b"Error: daemon effective config request failed: daemon could not be reached (unreachable)"
    )
    processes = [
        FakeProcess(stdout=GCODE_PIN_STDOUT),
        FakeProcess(returncode=1, stderr=stderr),
    ]
    _patch_subprocess(monkeypatch, processes)
    gateway = GcodeGateway(binary="/tmp/gcode")

    with pytest.raises(GcodeDaemonConfigUnavailableError, match="daemon could not be reached"):
        await gateway.graph_clear("proj-1")

    assert capsys.readouterr().err == ""


async def test_incremental_index_filters_phases_from_daemon_config_error(
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
    tmp_path: Path,
) -> None:
    error = b"Error: daemon effective config request failed: daemon could not be reached (timeout)"
    phases = (
        b"gcode_index_phase pid=12 phase=dispatch.context event=start elapsed_ms=0 total_ms=0\n"
    )
    processes = [
        FakeProcess(stdout=GCODE_PIN_STDOUT),
        FakeProcess(returncode=1, stderr=phases * 2_000 + error),
    ]
    _patch_subprocess(monkeypatch, processes)
    gateway = GcodeGateway(binary="/tmp/gcode")

    with pytest.raises(GcodeDaemonConfigUnavailableError) as caught:
        await gateway.incremental_index(tmp_path, ["src/foo.py"])

    assert caught.value.stderr == error.decode()
    assert "gcode_index_phase" not in str(caught.value)
    assert capsys.readouterr().err == ""


@pytest.mark.asyncio
async def test_maintenance_command_classifies_daemon_config_transport(
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
    tmp_path: Path,
) -> None:
    stderr = b"Error: daemon effective config request failed: daemon could not be reached (timeout)"
    processes = [
        FakeProcess(stdout=PRUNE_BUDGET_VERSION_STDOUT),
        FakeProcess(returncode=1, stderr=stderr),
    ]
    _patch_subprocess(monkeypatch, processes)
    gateway = GcodeGateway(binary="/tmp/gcode")

    with pytest.raises(GcodeDaemonConfigUnavailableError):
        await gateway.prune_project_for_maintenance(tmp_path, retention_days=30)

    assert capsys.readouterr().err == ""


async def test_gateway_classifies_project_not_found(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    processes = [
        FakeProcess(stdout=GCODE_PIN_STDOUT),
        FakeProcess(
            returncode=2,
            stderr=f"Project '{tmp_path}' not found".encode(),
        ),
    ]
    _patch_subprocess(monkeypatch, processes)
    gateway = GcodeGateway(binary="/tmp/gcode")

    with pytest.raises(GcodeProjectNotFoundError) as exc_info:
        await gateway.graph_sync_file(tmp_path, "src/app.py")

    assert exc_info.value.project_path == str(tmp_path)
    assert exc_info.value.returncode == 2


async def test_gateway_classifies_current_project_not_found_stderr(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    processes = [
        FakeProcess(stdout=GCODE_PIN_STDOUT),
        FakeProcess(
            returncode=1,
            stderr=(
                b'{"error":"checkout_required","message":"no Gobby project is registered at '
                b'/tmp/project: .gobby/project.json is missing","recovery":"run `gobby init` '
                b'in /tmp/project"}\n'
            ),
        ),
    ]
    _patch_subprocess(monkeypatch, processes)
    gateway = GcodeGateway(binary="/tmp/gcode")

    with pytest.raises(GcodeProjectNotFoundError) as exc_info:
        await gateway.graph_sync_file(tmp_path, "src/app.py")

    assert exc_info.value.project_path == str(tmp_path)
    assert exc_info.value.returncode == 1


async def test_gateway_classifies_indexed_file_not_found(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    processes = [
        FakeProcess(stdout=GCODE_PIN_STDOUT),
        FakeProcess(
            returncode=2,
            stderr=b"indexed file `src/app.py` was not found for project proj-1",
        ),
    ]
    _patch_subprocess(monkeypatch, processes)
    gateway = GcodeGateway(binary="/tmp/gcode")

    with pytest.raises(GcodeIndexedFileNotFoundError) as exc_info:
        await gateway.graph_sync_file(tmp_path, "src/app.py")

    assert exc_info.value.file_path == "src/app.py"
    assert exc_info.value.project_id == "proj-1"
    assert exc_info.value.returncode == 2


async def test_gateway_classifies_falkor_eagain_as_transport_error(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    processes = [
        FakeProcess(stdout=GCODE_PIN_STDOUT),
        FakeProcess(
            returncode=1,
            stderr=b"Error: FalkorDB graph query failed: Resource temporarily unavailable (os error 35)",
        ),
    ]
    _patch_subprocess(monkeypatch, processes)
    gateway = GcodeGateway(binary="/tmp/gcode")

    with pytest.raises(GcodeFalkorTransportError, match="os error 35"):
        await gateway.graph_sync_file(tmp_path, "src/app.py")


async def test_gateway_classifies_unrelated_graph_stderr_as_command_error(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    processes = [
        FakeProcess(stdout=GCODE_PIN_STDOUT),
        FakeProcess(returncode=1, stderr=b"Error: FalkorDB graph query failed: syntax error"),
    ]
    _patch_subprocess(monkeypatch, processes)
    gateway = GcodeGateway(binary="/tmp/gcode")

    with pytest.raises(GcodeCommandError, match="syntax error") as exc_info:
        await gateway.graph_sync_file(tmp_path, "src/app.py")

    assert type(exc_info.value) is GcodeCommandError


async def test_gateway_returns_indexed_file_not_found_skip_response(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    processes = [
        FakeProcess(stdout=GCODE_PIN_STDOUT),
        FakeProcess(stdout=b'{"status": "skipped", "reason": "indexed_file_not_found"}'),
    ]
    _patch_subprocess(monkeypatch, processes)
    gateway = GcodeGateway(binary="/tmp/gcode")

    assert await gateway.graph_sync_file(tmp_path, "src/app.py") == {
        "status": "skipped",
        "reason": "indexed_file_not_found",
    }


async def test_gateway_classifies_checkout_mismatch_as_project_not_found(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    """A moved/unregistered primary checkout is typed checkout_mismatch (#21450)."""
    processes = [
        FakeProcess(stdout=GCODE_PIN_STDOUT),
        FakeProcess(
            returncode=2,
            stderr=(
                b'{"error":"checkout_mismatch","message":"registered checkout /old/root does '
                b'not match /tmp/project","recovery":"run `gobby projects rebind '
                b'<project-id> /tmp/project`"}\n'
            ),
        ),
    ]
    _patch_subprocess(monkeypatch, processes)
    gateway = GcodeGateway(binary="/tmp/gcode")

    with pytest.raises(GcodeProjectNotFoundError) as exc_info:
        await gateway.graph_sync_file(tmp_path, "src/app.py")

    assert exc_info.value.project_path == str(tmp_path)
    assert exc_info.value.returncode == 2
    assert "gobby projects rebind" in exc_info.value.stderr


async def test_maintenance_prune_keeps_success_totals_off_daemon_stderr(
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
    tmp_path: Path,
) -> None:
    """Prune totals stay on the result for the JSONL maintenance log, not runtime.log."""
    totals = (
        b"Stale project reconciliation: scanned=0, active=0, deleted=0\n"
        b"Content GC: 1 version(s), 0 symbol(s) deleted\n"
    )
    processes = [
        FakeProcess(stdout=PRUNE_BUDGET_VERSION_STDOUT),
        FakeProcess(stderr=totals),
    ]
    _patch_subprocess(monkeypatch, processes)
    gateway = GcodeGateway(binary="/tmp/gcode")

    result = await gateway.prune_project_for_maintenance(tmp_path, retention_days=30)

    assert result.success
    assert result.stderr == totals.decode()
    assert capsys.readouterr().err == ""
