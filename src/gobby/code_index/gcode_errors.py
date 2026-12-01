"""Typed gcode gateway errors and the classifier that maps gcode exits onto them."""

from __future__ import annotations

import json
import re
from collections.abc import Sequence
from dataclasses import dataclass
from pathlib import PurePath, PureWindowsPath
from typing import Any

from gobby.runtime_output import is_daemon_effective_config_transport_error

_PROJECT_NOT_FOUND_PATTERN = re.compile(r"Project '([^']+)' not found")
# gcode reports an unregistered or moved checkout as a one-line typed JSON
# payload on stderr: {"error": "checkout_required" | "checkout_mismatch",
# "message": ..., "recovery": ...} (since #21444).
_CHECKOUT_ERROR_CODES = frozenset({"checkout_required", "checkout_mismatch"})


def _typed_gcode_error(stderr_text: str) -> dict[str, Any] | None:
    """Return gcode's typed JSON error payload from stderr, when it printed one."""
    for line in reversed(stderr_text.strip().splitlines()):
        candidate = line.strip()
        if not candidate.startswith("{"):
            continue
        try:
            payload = json.loads(candidate)
        except ValueError:
            continue
        if isinstance(payload, dict) and isinstance(payload.get("error"), str):
            return payload
    return None


# Stderr signatures for embedding-endpoint transport failures (incident #18196
# logged: "embedding response was invalid: AI transport failed: error sending
# request for url (http://localhost:1234/v1/embeddings)").
_EMBEDDING_TRANSPORT_SIGNATURES = (
    "ai transport failed",
    "embedding response was invalid",
)
_FALKOR_TRANSPORT_SIGNATURES = (
    "os error 35",
    "resource temporarily unavailable",
    "would block",
    "query timed out",
    "max execution time",
)
_INDEXED_FILE_NOT_FOUND_PATTERN = re.compile(
    r"indexed file `([^`]+)` was not found for project (\S+)"
)


class GcodeGatewayError(RuntimeError):
    """Base error for gcode graph gateway failures."""


class GcodeUnavailableError(GcodeGatewayError):
    """Raised when the gcode binary cannot be executed."""


class GcodeVersionError(GcodeGatewayError):
    """Raised when gcode is too old for daemon graph cutover."""


class GcodeTimeoutError(GcodeGatewayError):
    """Raised when gcode or one of its grant operations exceeds its timeout."""

    def __init__(self, message: str, *, stdout: str = "", stderr: str = "") -> None:
        self.stdout = stdout
        self.stderr = stderr
        super().__init__(message)


class GcodeCommandError(GcodeGatewayError):
    """Raised when gcode exits non-zero."""

    def __init__(
        self,
        command: Sequence[str],
        returncode: int,
        stderr: str,
        *,
        stdout: str = "",
    ) -> None:
        self.command = tuple(command)
        self.returncode = returncode
        self.stdout = stdout
        self.stderr = stderr
        detail = stderr or "<no stderr>"
        super().__init__(f"gcode exited {returncode}: {detail}")


class GcodeProjectNoLongerOrphanedError(GcodeCommandError):
    """The project revived before a maintenance projection clear obtained its lock."""


class GcodeDaemonConfigUnavailableError(GcodeCommandError):
    """Raised when gcode cannot fetch daemon-served effective configuration."""


class GcodeBusyError(GcodeCommandError):
    """Raised when every requested gcode file lock is contended."""

    def __init__(
        self,
        command: Sequence[str],
        returncode: int,
        stdout: str,
        busy_files: Sequence[str],
    ) -> None:
        self.busy_files = tuple(busy_files)
        super().__init__(command, returncode, "gcode file locks busy", stdout=stdout)


@dataclass(frozen=True)
class GcodeCommandResult:
    """Captured gcode command outcome for maintenance logging."""

    command: tuple[str, ...]
    returncode: int | None
    stdout: str
    stderr: str
    started_at: str
    completed_at: str
    duration_seconds: float
    timeout_seconds: float | None
    timed_out: bool = False

    @property
    def success(self) -> bool:
        return not self.timed_out and self.returncode == 0


class GcodeProjectNotFoundError(GcodeCommandError):
    """Raised when gcode no longer has a project for the requested root."""

    def __init__(
        self,
        command: Sequence[str],
        returncode: int,
        stderr: str,
        project_path: str,
        *,
        stdout: str = "",
    ) -> None:
        self.project_path = project_path
        super().__init__(command, returncode, stderr, stdout=stdout)


class GcodeIndexedFileNotFoundError(GcodeCommandError):
    """Raised when an indexed file is not found in the gcode index."""

    def __init__(
        self,
        command: Sequence[str],
        returncode: int,
        stderr: str,
        file_path: str,
        project_id: str,
        *,
        stdout: str = "",
    ) -> None:
        self.file_path = file_path
        self.project_id = project_id
        super().__init__(command, returncode, stderr, stdout=stdout)


class GcodeEmbeddingTransportError(GcodeCommandError):
    """Raised when gcode fails because the embedding endpoint is unreachable.

    Distinct from generic ``GcodeCommandError`` so the vector-sync circuit
    breaker trips only on embedding-transport failures, never on unrelated
    per-file command errors.
    """


class GcodeFalkorTransportError(GcodeCommandError):
    """Raised when gcode fails because FalkorDB I/O timed out or returned EAGAIN.

    Distinct from generic ``GcodeCommandError`` so graph sync can retry
    transient Redis/FalkorDB contention without treating Cypher errors as
    transport failures.
    """


class GcodeJsonError(GcodeGatewayError):
    """Raised when gcode returns invalid JSON."""


class GcodeInputValidationError(GcodeGatewayError):
    """Raised when user-controlled gcode argv values fail daemon validation."""

    def __init__(self, parameter: str, value: str, reason: str) -> None:
        self.parameter = parameter
        self.value = value
        self.reason = reason
        super().__init__(f"Invalid {parameter}: {reason}")


def _validate_user_gcode_value(parameter: str, value: str) -> str:
    # A value may start with '-' (a repository file can be named that way), so callers
    # attach it to its option (``--file=<value>``) where gcode cannot read it as an option.
    if PurePath(value).is_absolute() or PureWindowsPath(value).is_absolute():
        raise GcodeInputValidationError(parameter, value, "value must not be an absolute path")
    if ".." in PurePath(value).parts or ".." in PureWindowsPath(value).parts:
        raise GcodeInputValidationError(parameter, value, "value must not contain '..' segments")
    return value


def _command_project_path(command: Sequence[str]) -> str | None:
    try:
        project_arg_index = command.index("--project")
    except ValueError:
        return None
    project_path_index = project_arg_index + 1
    if project_path_index >= len(command):
        return None
    return command[project_path_index]


def _classify_gcode_command_error(
    command: Sequence[str],
    returncode: int,
    stderr_text: str,
    stdout_text: str = "",
) -> GcodeCommandError | GcodeTimeoutError:
    if returncode == 3:
        try:
            payload = json.loads(stdout_text)
        except ValueError:
            payload = None
        busy = payload.get("busy_files") if isinstance(payload, dict) else None
        completed = payload.get("completed_files") if isinstance(payload, dict) else None
        if (
            isinstance(busy, list)
            and busy
            and all(isinstance(path, str) for path in busy)
            and completed == []
        ):
            return GcodeBusyError(command, returncode, stdout_text, busy)
    if is_daemon_effective_config_transport_error(stderr_text):
        return GcodeDaemonConfigUnavailableError(
            command,
            returncode,
            stderr_text,
            stdout=stdout_text,
        )
    if match := _INDEXED_FILE_NOT_FOUND_PATTERN.search(stderr_text):
        return GcodeIndexedFileNotFoundError(
            command,
            returncode,
            stderr_text,
            match.group(1),
            match.group(2),
            stdout=stdout_text,
        )
    if match := _PROJECT_NOT_FOUND_PATTERN.search(stderr_text):
        return GcodeProjectNotFoundError(
            command,
            returncode,
            stderr_text,
            match.group(1),
            stdout=stdout_text,
        )
    payload = _typed_gcode_error(stderr_text)
    if payload is not None and payload["error"] == "code_project_no_longer_orphaned":
        return GcodeProjectNoLongerOrphanedError(
            command, returncode, stderr_text, stdout=stdout_text
        )
    if payload is not None and payload.get("error") == "timeout":
        return GcodeTimeoutError(
            f"gcode exited {returncode}: {stderr_text}",
            stdout=stdout_text,
            stderr=stderr_text,
        )
    if payload is not None and payload.get("error") in _CHECKOUT_ERROR_CODES:
        project_path = _command_project_path(command)
        if project_path is not None:
            return GcodeProjectNotFoundError(
                command,
                returncode,
                stderr_text,
                project_path,
                stdout=stdout_text,
            )
    lowered = stderr_text.lower()
    if any(signature in lowered for signature in _EMBEDDING_TRANSPORT_SIGNATURES):
        return GcodeEmbeddingTransportError(command, returncode, stderr_text, stdout=stdout_text)
    if any(signature in lowered for signature in _FALKOR_TRANSPORT_SIGNATURES):
        return GcodeFalkorTransportError(command, returncode, stderr_text, stdout=stdout_text)
    return GcodeCommandError(command, returncode, stderr_text, stdout=stdout_text)
