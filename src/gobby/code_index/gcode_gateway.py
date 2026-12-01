"""Async gateway for gcode-owned code-index projection operations."""

from __future__ import annotations

import asyncio
import json
import os
import re
import signal
import sys
from collections.abc import Callable, Mapping, Sequence
from contextlib import suppress
from datetime import UTC, datetime
from enum import Enum
from pathlib import Path
from time import perf_counter
from typing import Any

from gobby.code_index.gcode_errors import (
    GcodeBusyError,
    GcodeCommandError,
    GcodeCommandResult,
    GcodeDaemonConfigUnavailableError,
    GcodeEmbeddingTransportError,
    GcodeFalkorTransportError,
    GcodeGatewayError,
    GcodeIndexedFileNotFoundError,
    GcodeInputValidationError,
    GcodeJsonError,
    GcodeProjectNotFoundError,
    GcodeTimeoutError,
    GcodeUnavailableError,
    GcodeVersionError,
    _validate_user_gcode_value,
)

# Private helpers re-exported for importers that predate gcode_errors.
from gobby.code_index.gcode_errors import (
    _classify_gcode_command_error as _classify_gcode_command_error,
)
from gobby.code_index.gcode_errors import (
    _typed_gcode_error as _typed_gcode_error,
)
from gobby.code_index.gcode_reconcile import GcodeReconcileMixin
from gobby.code_index.gcode_versions import (
    GCODE_ALLOW_MISSING_INDEXED_FILE_VERSION,
    MIN_GCODE_GRAPH_VERSION,
    MIN_GCODE_PRUNE_BUDGET_VERSION,
)
from gobby.install.bin_freshness_models import is_at_least_version
from gobby.runtime_grants.launch import ManagedLaunch, merge_child_env
from gobby.runtime_output import (
    forward_subprocess_stderr,
    is_daemon_effective_config_transport_error,
)
from gobby.utils import spawn
from gobby.utils.native_bin import resolve_native_bin


class GcodeIndexLock(Enum):
    """How an index run treats a project lock another indexer holds."""

    SKIP = "skip"  # exit 3 at once; the caller owns the retry
    WAIT = "wait"  # block until the lock frees, under gcode's bounded wait


_VERSION_PATTERN = re.compile(r"\b(\d+\.\d+\.\d+(?:\.\d+)?)\b")
_TIMEOUT_OUTPUT_LIMIT_BYTES = 4096
_PROCESS_CLEANUP_TIMEOUT_SECONDS = 1.0
# Process-wide reader installed by the daemon; None keeps pinning on.
_code_index_enabled: Callable[[], bool] | None = None


def set_code_index_enabled_resolver(resolver: Callable[[], bool] | None) -> None:
    """Install the reader that says whether code indexing is on."""
    global _code_index_enabled
    _code_index_enabled = resolver


def _bounded_timeout_output(data: bytes, *, suffix: bytes = b"") -> bytes:
    """Keep the newest subprocess evidence within the timeout diagnostic budget."""
    combined = data.rstrip() + suffix
    if len(combined) <= _TIMEOUT_OUTPUT_LIMIT_BYTES:
        return combined

    omitted = len(combined) - _TIMEOUT_OUTPUT_LIMIT_BYTES
    marker = f"[... {omitted} earlier bytes omitted ...]\n".encode()
    tail_size = _TIMEOUT_OUTPUT_LIMIT_BYTES - len(marker)
    return marker + combined[-tail_size:]


async def _kill_collect_and_reap(
    proc: spawn.SessionProcess,
    communication: asyncio.Task[tuple[bytes, bytes]],
    *,
    collect_output: bool,
) -> tuple[bytes, bytes]:
    """Kill an owned process group and settle its pipes and leader under bounds."""

    async def cleanup() -> tuple[bytes, bytes]:
        pid = getattr(proc, "pid", None)
        if sys.platform != "win32" and isinstance(pid, int):
            try:
                os.killpg(pid, signal.SIGKILL)
            except ProcessLookupError:
                if proc.returncode is None:
                    with suppress(ProcessLookupError):
                        proc.kill()
        else:
            with suppress(ProcessLookupError):
                proc.kill()

        stdout, stderr = b"", b""
        try:
            if collect_output:
                done, _ = await asyncio.wait(
                    {communication},
                    timeout=_PROCESS_CLEANUP_TIMEOUT_SECONDS,
                )
                if not done:
                    communication.cancel()
            else:
                communication.cancel()

            if not communication.done():
                done, _ = await asyncio.wait(
                    {communication},
                    timeout=_PROCESS_CLEANUP_TIMEOUT_SECONDS,
                )
                if not done:
                    raise GcodeGatewayError("gcode output collection did not stop after kill")
            try:
                collected = communication.result()
            except asyncio.CancelledError:
                pass
            else:
                if collect_output:
                    stdout, stderr = collected
        finally:
            try:
                await asyncio.wait_for(
                    proc.wait(),
                    timeout=_PROCESS_CLEANUP_TIMEOUT_SECONDS,
                )
            except TimeoutError as exc:
                raise GcodeGatewayError("gcode subprocess did not reap after kill") from exc
        return stdout, stderr

    cleanup_task = asyncio.create_task(cleanup())
    cancellation: asyncio.CancelledError | None = None
    while not cleanup_task.done():
        try:
            await asyncio.shield(cleanup_task)
        except asyncio.CancelledError as exc:
            cancellation = cancellation or exc

    result: tuple[bytes, bytes] | None = None
    cleanup_error: BaseException | None = None
    try:
        result = cleanup_task.result()
    except BaseException as exc:
        cleanup_error = exc
    if cancellation is not None:
        raise cancellation
    if cleanup_error is not None:
        raise cleanup_error
    assert result is not None
    return result


class GcodeGateway(GcodeReconcileMixin):
    """Small async subprocess wrapper for gcode projection commands."""

    def __init__(
        self,
        *,
        binary: str | None = None,
        timeout_seconds: float = 30.0,
        rebuild_timeout_seconds: float = 120.0,
        managed_launch: ManagedLaunch | None = None,
    ) -> None:
        self._binary = binary
        self._timeout_seconds = timeout_seconds
        self._rebuild_timeout_seconds = rebuild_timeout_seconds
        self._checked_version: str | None = None
        self._child_env: Mapping[str, str] | None = (
            merge_child_env(managed_launch.env) if managed_launch is not None else None
        )

    @property
    def checked_version(self) -> str | None:
        return self._checked_version

    async def graph_sync_file(
        self,
        project_root: Path,
        file_path: str,
        *,
        timeout: float | None = None,
    ) -> dict[str, Any]:
        file_path = _validate_user_gcode_value("file_path", file_path)
        await self._ensure_version()
        args = [
            "graph",
            "sync-file",
            f"--file={file_path}",
            "--project",
            str(project_root),
        ]
        assert self._checked_version is not None
        if is_at_least_version(
            self._checked_version,
            GCODE_ALLOW_MISSING_INDEXED_FILE_VERSION,
        ):
            args.append("--allow-missing-indexed-file")
        return await self._run_json(args, timeout=timeout)

    async def graph_overview(self, project_root: Path, *, limit: int = 100) -> dict[str, Any]:
        return await self._run_json(
            [
                "graph",
                "overview",
                "--project",
                str(project_root),
                "--limit",
                str(limit),
            ]
        )

    async def graph_file(self, project_root: Path, file_path: str) -> dict[str, Any]:
        file_path = _validate_user_gcode_value("file_path", file_path)
        return await self._run_json(
            [
                "graph",
                "file",
                f"--file={file_path}",
                "--project",
                str(project_root),
            ]
        )

    async def graph_neighbors(
        self,
        project_root: Path,
        symbol_id: str,
        *,
        limit: int = 100,
    ) -> dict[str, Any]:
        symbol_id = _validate_user_gcode_value("symbol_id", symbol_id)
        return await self._run_json(
            [
                "graph",
                "neighbors",
                f"--symbol-id={symbol_id}",
                "--project",
                str(project_root),
                "--limit",
                str(limit),
            ]
        )

    async def graph_blast_radius(
        self,
        project_root: Path,
        *,
        symbol_id: str | None = None,
        file_path: str | None = None,
        depth: int = 3,
        limit: int = 100,
    ) -> dict[str, Any]:
        args = ["graph", "blast-radius", "--project", str(project_root)]
        if (symbol_id is None) == (file_path is None):
            raise ValueError("Provide exactly one of symbol_id or file_path")
        if symbol_id is not None:
            symbol_id = _validate_user_gcode_value("symbol_id", symbol_id)
            args.append(f"--symbol-id={symbol_id}")
        else:
            if file_path is None:
                raise ValueError("file_path must be provided when symbol_id is None")
            file_path = _validate_user_gcode_value("file_path", file_path)
            args.append(f"--file={file_path}")
        args.extend(["--depth", str(depth), "--limit", str(limit)])
        return await self._run_json(args)

    async def symbol_path(
        self,
        project_root: Path,
        symbol_a: str,
        symbol_b: str,
        max_depth: int,
    ) -> dict[str, Any]:
        # Positional queries have no option to attach to, and _run_json appends --format
        # after them, so a leading '-' would reach gcode as an option.
        for parameter, value in (("symbol_a", symbol_a), ("symbol_b", symbol_b)):
            if value.startswith("-"):
                raise GcodeInputValidationError(parameter, value, "value must not start with '-'")
        symbol_a = _validate_user_gcode_value("symbol_a", symbol_a)
        symbol_b = _validate_user_gcode_value("symbol_b", symbol_b)
        if max_depth < 1:
            raise ValueError("max_depth must be greater than or equal to 1")
        return await self._run_json(
            [
                "path",
                symbol_a,
                symbol_b,
                "--project",
                str(project_root),
                "--max-depth",
                str(max_depth),
            ]
        )

    async def graph_clear(
        self,
        project_id: str,
        *,
        orphan_only: bool = False,
        env: Mapping[str, str] | None = None,
    ) -> dict[str, Any]:
        project_id = _validate_user_gcode_value("project_id", project_id)
        args = ["graph", "clear", f"--project-id={project_id}"]
        if orphan_only:
            args.append("--orphan-only")
        return await self._run_json(args, env=env)

    async def graph_projects(
        self, project_root: Path, *, env: Mapping[str, str] | None = None
    ) -> list[str]:
        """Every project namespace the code-index graph holds, read through ``project_root``."""
        return await self._graph_projects(["--project", str(project_root)], env=env)

    async def graph_projects_for_id(
        self, project_id: str, *, env: Mapping[str, str] | None = None
    ) -> list[str]:
        """List namespaces under a maintenance grant for a project with no local checkout."""
        project_id = _validate_user_gcode_value("project_id", project_id)
        return await self._graph_projects(["--project-id", project_id], env=env)

    async def graph_projects_without_project(self, *, env: Mapping[str, str]) -> list[str]:
        """List namespaces from a project-less maintenance grant."""
        return await self._graph_projects([], env=env)

    async def _graph_projects(
        self, selectors: list[str], *, env: Mapping[str, str] | None
    ) -> list[str]:
        result = await self._run_json(["graph", "projects", *selectors], env=env)
        project_ids = result.get("project_ids")
        if not isinstance(project_ids, list) or not all(
            isinstance(project_id, str) for project_id in project_ids
        ):
            raise GcodeJsonError("gcode graph projects returned no project_ids string list")
        return list(project_ids)

    async def graph_rebuild(self, project_root: Path) -> dict[str, Any]:
        return await self._run_json(
            ["graph", "rebuild", "--project", str(project_root)],
            timeout=self._rebuild_timeout_seconds,
        )

    async def vector_sync_file(
        self,
        project_root: Path,
        file_path: str,
        *,
        timeout: float | None = None,
    ) -> dict[str, Any]:
        file_path = _validate_user_gcode_value("file_path", file_path)
        await self._ensure_version()
        args = [
            "vector",
            "sync-file",
            f"--file={file_path}",
            "--project",
            str(project_root),
        ]
        assert self._checked_version is not None
        if is_at_least_version(
            self._checked_version,
            GCODE_ALLOW_MISSING_INDEXED_FILE_VERSION,
        ):
            args.append("--allow-missing-indexed-file")
        return await self._run_json(args, timeout=timeout)

    async def vector_clear(
        self,
        project_root: Path | None = None,
        *,
        project_id: str | None = None,
        drop_collection: bool = False,
        orphan_only: bool = False,
        env: Mapping[str, str] | None = None,
    ) -> dict[str, Any]:
        """Clear a project's code-symbol vectors; ``drop_collection`` deletes the collection."""
        if project_id is not None:
            project_id = _validate_user_gcode_value("project_id", project_id)
            args = ["vector", "clear", f"--project-id={project_id}"]
        elif orphan_only:
            raise GcodeInputValidationError("project_id", "", "orphan clear requires a project ID")
        elif project_root is not None:
            args = ["vector", "clear", "--project", str(project_root)]
        else:
            raise GcodeInputValidationError("project", "", "project root or project_id is required")
        if drop_collection:
            args.append("--drop-collection")
        if orphan_only:
            args.append("--orphan-only")
        return await self._run_json(
            args,
            timeout=self._rebuild_timeout_seconds,
            env=env,
        )

    async def vector_rebuild(
        self,
        project_root: Path,
        *,
        timeout: float | None = None,
        env: Mapping[str, str] | None = None,
    ) -> dict[str, Any]:
        budget = self._rebuild_timeout_seconds if timeout is None else timeout
        return await self._run_json(
            ["vector", "rebuild", "--project", str(project_root)],
            timeout=budget,
            env=env,
        )

    async def prune(self, project_root: Path) -> dict[str, Any]:
        return await self._run_json_or_text(
            ["prune", "--force", "--project", str(project_root)],
            timeout=self._rebuild_timeout_seconds,
        )

    async def maintenance_index(
        self,
        project_root: Path,
        *,
        full: bool = False,
        timeout: float | None = None,
        env: Mapping[str, str] | None = None,
    ) -> GcodeCommandResult:
        binary = await self._ensure_version()
        # --full skips the incremental hash check, which keeps unchanged file records.
        flags = ["--full"] if full else []
        return await self._run_command_result(
            [binary, "index", "--project", str(project_root), "--skip-if-locked", *flags],
            timeout=timeout,
            env=env,
        )

    async def pin_project(self, project_root: Path) -> None:
        """Pin the checkout's isolation-marker selectors into its overlay.

        Skipped when code indexing is off: pinning needs the parent code index, which
        exists only when indexing runs. Every pin caller shares this guard.
        """
        if _code_index_enabled is not None and not _code_index_enabled():
            return
        binary = await self._ensure_version()
        await self._run_command([binary, "pin", "--quiet", "--project", str(project_root)])

    async def incremental_index(
        self,
        project_root: Path,
        files: Sequence[str],
        *,
        timeout: float | None = None,
        env: Mapping[str, str] | None = None,
        lock: GcodeIndexLock = GcodeIndexLock.SKIP,
    ) -> GcodeCommandResult:
        binary = await self._ensure_version()
        base_env = env if env is not None else self._child_env
        timing_env = dict(os.environ if base_env is None else base_env)
        timing_env["GCODE_INDEX_TIMINGS"] = "1"
        return await self._run_command_result(
            [
                binary,
                "index",
                "--project",
                str(project_root),
                *(f"--files={file}" for file in files),
                "--quiet",
                *(["--skip-if-locked"] if lock is GcodeIndexLock.SKIP else []),
                "--format",
                "json",
            ],
            timeout=timeout,
            env=timing_env,
        )

    async def nightly_repair(
        self,
        project_root: Path,
        *,
        timeout: float | None = None,
        env: Mapping[str, str] | None = None,
    ) -> GcodeCommandResult:
        binary = await self._ensure_version()
        return await self._run_command_result(
            [
                binary,
                "repair",
                "--project",
                str(project_root),
                "--format",
                "json",
            ],
            timeout=timeout,
            env=env,
        )

    async def prune_project_for_maintenance(
        self,
        project_root: Path,
        *,
        retention_days: int,
        max_seconds: int | None = None,
        timeout: float | None = None,
        env: Mapping[str, str] | None = None,
    ) -> GcodeCommandResult:
        """Prune one project.

        ``max_seconds`` bounds its content GC so the run completes and reports
        deferred versions instead of being killed at ``timeout``.
        """
        binary = await self._ensure_version()
        assert self._checked_version is not None
        if not is_at_least_version(
            self._checked_version,
            MIN_GCODE_PRUNE_BUDGET_VERSION,
        ):
            raise GcodeVersionError(
                f"gcode >= {MIN_GCODE_PRUNE_BUDGET_VERSION} required for maintenance prune; "
                f"found {self._checked_version}; reinstall gcode"
            )
        command = [
            binary,
            "prune",
            "--force",
            "--project",
            str(project_root),
            "--retention-days",
            str(retention_days),
        ]
        if max_seconds is not None:
            command.extend(["--max-seconds", str(max_seconds)])
        # Callers record the totals in the JSONL maintenance log; forwarding them
        # would also leak raw lines into runtime.log.
        return await self._capture_command_result(command, timeout=timeout, env=env)

    async def invalidate_project_by_id(
        self,
        project_id: str,
        *,
        timeout: float | None = None,
        env: Mapping[str, str] | None = None,
    ) -> GcodeCommandResult:
        """Invalidate one indexed project without requiring its former repo root."""
        project_id = _validate_user_gcode_value("project_id", project_id)
        binary = await self._ensure_version()
        return await self._run_command_result(
            [binary, "invalidate", f"--project-id={project_id}", "--force"],
            env=env,
            timeout=timeout,
        )

    async def _run_json(
        self,
        args: Sequence[str],
        *,
        timeout: float | None = None,
        env: Mapping[str, str] | None = None,
    ) -> dict[str, Any]:
        binary = await self._ensure_version()
        command = [binary, *args, "--format", "json"]
        stdout, _stderr = await self._run_command(command, timeout=timeout, env=env)
        text = stdout.decode(errors="replace").strip()
        try:
            parsed = json.loads(text)
        except json.JSONDecodeError as exc:
            raise GcodeJsonError(f"gcode returned invalid JSON: {text[:500]}") from exc
        if not isinstance(parsed, dict):
            raise GcodeJsonError("gcode returned JSON that was not an object")
        return parsed

    async def _run_json_or_text(
        self,
        args: Sequence[str],
        *,
        timeout: float | None = None,
    ) -> dict[str, Any]:
        binary = await self._ensure_version()
        command = [binary, *args, "--format", "json"]
        stdout, _stderr = await self._run_command(command, timeout=timeout)
        text = stdout.decode(errors="replace").strip()
        try:
            parsed = json.loads(text)
        except json.JSONDecodeError:
            return {"success": True, "output": text}
        if not isinstance(parsed, dict):
            raise GcodeJsonError("gcode returned JSON that was not an object")
        return parsed

    async def _ensure_version(self) -> str:
        if self._checked_version is not None:
            assert self._binary is not None
            return self._binary

        binary = self._binary or await asyncio.to_thread(resolve_native_bin, "gcode")
        if binary is None:
            raise GcodeUnavailableError("gcode is not installed")

        stdout, _stderr = await self._run_command(
            [binary, "--version"],
            timeout=min(self._timeout_seconds, 10.0),
            check_version=False,
        )
        version_text = stdout.decode(errors="replace").strip()
        match = _VERSION_PATTERN.search(version_text)
        if match is None:
            raise GcodeVersionError(f"unable to parse gcode version from: {version_text}")

        version = match.group(1)
        if not is_at_least_version(version, MIN_GCODE_GRAPH_VERSION):
            raise GcodeVersionError(f"gcode >= {MIN_GCODE_GRAPH_VERSION} required; found {version}")

        self._binary = binary
        self._checked_version = version
        return binary

    async def _run_command(
        self,
        command: Sequence[str],
        *,
        timeout: float | None = None,
        check_version: bool = True,
        env: Mapping[str, str] | None = None,
    ) -> tuple[bytes, bytes]:
        proc: spawn.SessionProcess | None = None
        communication: asyncio.Task[tuple[bytes, bytes]] | None = None
        try:
            proc = await spawn.create_session_exec(
                *command, env=env if env is not None else self._child_env
            )
            communication = asyncio.create_task(proc.communicate())
            stdout, stderr = await asyncio.wait_for(
                asyncio.shield(communication),
                timeout=timeout or self._timeout_seconds,
            )
        except FileNotFoundError as exc:
            raise GcodeUnavailableError(f"gcode binary not found: {command[0]}") from exc
        except asyncio.CancelledError:
            if proc is not None and communication is not None:
                await _kill_collect_and_reap(proc, communication, collect_output=False)
            raise
        except TimeoutError as exc:
            stdout = b""
            stderr = b""
            if proc is not None and communication is not None:
                stdout, stderr = await _kill_collect_and_reap(
                    proc,
                    communication,
                    collect_output=True,
                )
            stdout = _bounded_timeout_output(stdout)
            stderr = _bounded_timeout_output(stderr)
            stdout_text = stdout.decode(errors="replace").strip()
            stderr_text = stderr.decode(errors="replace").strip()
            message = f"gcode timed out: {' '.join(command)}"
            if stderr_text:
                message = f"{message}; stderr tail: {stderr_text}"
            raise GcodeTimeoutError(
                message,
                stdout=stdout_text,
                stderr=stderr_text,
            ) from exc

        stderr_text = stderr.decode(errors="replace").strip()
        if proc.returncode != 0:
            stdout_text = stdout.decode(errors="replace").strip()
            if check_version:
                raise _classify_gcode_command_error(
                    command,
                    proc.returncode or 1,
                    stderr_text,
                    stdout_text,
                )
            raise GcodeUnavailableError(stderr_text or f"gcode exited {proc.returncode}")

        forward_subprocess_stderr(stderr)
        return stdout, stderr

    async def _run_command_result(
        self,
        command: Sequence[str],
        *,
        timeout: float | None = None,
        env: Mapping[str, str] | None = None,
    ) -> GcodeCommandResult:
        result = await self._capture_command_result(command, timeout=timeout, env=env)
        if result.returncode == 0:
            forward_subprocess_stderr(
                "\n".join(
                    line
                    for line in result.stderr.splitlines()
                    if not line.startswith("gcode_index_phase ")
                )
            )
        return result

    async def _capture_command_result(
        self,
        command: Sequence[str],
        *,
        timeout: float | None = None,
        env: Mapping[str, str] | None = None,
    ) -> GcodeCommandResult:
        """Run gcode and keep its output on the result without forwarding stderr."""
        proc: spawn.SessionProcess | None = None
        communication: asyncio.Task[tuple[bytes, bytes]] | None = None
        started = datetime.now(UTC)
        started_at = started.isoformat()
        start = perf_counter()
        timeout_seconds = timeout or self._timeout_seconds
        try:
            proc = await spawn.create_session_exec(
                *command, env=env if env is not None else self._child_env
            )
            communication = asyncio.create_task(proc.communicate())
            stdout, stderr = await asyncio.wait_for(
                asyncio.shield(communication),
                timeout=timeout_seconds,
            )
            returncode = proc.returncode
            timed_out = False
        except FileNotFoundError as exc:
            raise GcodeUnavailableError(f"gcode binary not found: {command[0]}") from exc
        except asyncio.CancelledError:
            if proc is not None and communication is not None:
                await _kill_collect_and_reap(proc, communication, collect_output=False)
            raise
        except TimeoutError:
            stdout = b""
            stderr = b""
            if proc is not None and communication is not None:
                stdout, stderr = await _kill_collect_and_reap(
                    proc,
                    communication,
                    collect_output=True,
                )
            timeout_message = f"\ngcode timed out after {timeout_seconds}s".encode()
            stdout = _bounded_timeout_output(stdout)
            stderr = _bounded_timeout_output(stderr, suffix=timeout_message)
            returncode = None
            timed_out = True

        stderr_text = stderr.decode(errors="replace").strip()
        if (
            returncode is not None
            and returncode != 0
            and is_daemon_effective_config_transport_error(stderr_text)
        ):
            raise GcodeDaemonConfigUnavailableError(
                command,
                returncode,
                "\n".join(
                    line
                    for line in stderr_text.splitlines()
                    if not line.startswith("gcode_index_phase ")
                ).strip(),
                stdout=stdout.decode(errors="replace").strip(),
            )
        completed_at = datetime.now(UTC).isoformat()
        return GcodeCommandResult(
            command=tuple(command),
            returncode=returncode,
            stdout=stdout.decode(errors="replace"),
            stderr=stderr.decode(errors="replace"),
            started_at=started_at,
            completed_at=completed_at,
            duration_seconds=perf_counter() - start,
            timeout_seconds=timeout_seconds,
            timed_out=timed_out,
        )


__all__ = [
    "GcodeBusyError",
    "GcodeCommandError",
    "GcodeCommandResult",
    "GcodeDaemonConfigUnavailableError",
    "GcodeEmbeddingTransportError",
    "GcodeFalkorTransportError",
    "GcodeGateway",
    "GcodeGatewayError",
    "GcodeIndexedFileNotFoundError",
    "GcodeInputValidationError",
    "GcodeJsonError",
    "GcodeProjectNotFoundError",
    "GcodeTimeoutError",
    "GcodeUnavailableError",
    "GcodeVersionError",
    "MIN_GCODE_GRAPH_VERSION",
    "MIN_GCODE_PRUNE_BUDGET_VERSION",
]
