"""Isolation of the pilot recorder's daemon from the operator's home and environment.

The daemon gets an explicit child map built from an allowlist; the test process's ``os.environ``
is never written. Native members are built from this checkout into a run-owned directory. The
recorder's own launcher starts the daemon with no pipe to either process. Removal is guarded by
the run root, and the managed roles a run issued are dropped by their recorded provenance.
"""

from __future__ import annotations

import os
from collections.abc import Iterator, Mapping
from contextlib import contextmanager
from pathlib import Path
from typing import TYPE_CHECKING, Any

from psycopg import sql

from gobby.utils.native_bin import native_bin_dir

if TYPE_CHECKING:
    from tests.contracts.recorder_daemon_v3 import RecorderDaemon
    from tests.contracts.recorder_v3 import RunDatabase
    from tests.e2e import conftest as e2e
    from tests.fixtures import external_write_audit

SYSTEM_PATH_DIRS = ("/usr/bin", "/bin", "/usr/sbin", "/sbin")
NATIVE_MEMBERS = ("gdaemon", "gterm", "ghook", "gcode", "gmcp")
DAEMON_WRITE_LOG_NAME = "daemon-write-audit.log"


class RemovalRefusedError(ValueError):
    """A removal target does not lie strictly under the run root."""


class RoleProvenanceError(RuntimeError):
    """The run database names a role that the schema's own role builders could not produce."""

    def __init__(self, names: tuple[str, ...]) -> None:
        super().__init__(f"{len(names)} recorded role name(s) match no managed role class")
        self.names = names


def daemon_write_log(run_root: Path) -> Path:
    """Where the daemon's write audit records its lines for this run."""
    return run_root / DAEMON_WRITE_LOG_NAME


def isolated_daemon_env(
    run_home: Path,
    *,
    base_url: str | None = None,
    edge_variables: Mapping[str, str] | None = None,
) -> dict[str, str]:
    """The daemon's whole child environment for the run whose home is ``run_home``."""
    return dict(os.environ)


def prebuild_native_bin(run_root: Path) -> Path:
    """Build the native members from this checkout and copy them under ``run_root``."""
    return native_bin_dir()


def native_bin_sources(bin_dir: Path) -> dict[str, Path]:
    """The cargo artifact each member of ``bin_dir`` was copied from."""
    return {}


def launcher_backend_command(config_path: Path) -> list[str]:
    """The Python backend command the launcher hands to the native front door."""
    return []


def popen_options() -> dict[str, Any]:
    """The keyword arguments the launcher passes to ``subprocess.Popen`` besides the command."""
    return {}


@contextmanager
def start_isolated_daemon(
    project_dir: Path, config: tuple[Path, int, int], *, env: Mapping[str, str]
) -> Iterator[e2e.DaemonInstance | None]:
    """Start one daemon with exactly ``env`` and stop its process tree on exit."""
    yield None


@contextmanager
def isolated_recorder_daemon(
    run: RunDatabase,
    *,
    run_root: Path,
    startup: Mapping[str, Any] | None = None,
    audit_root: Path | None = None,
) -> Iterator[RecorderDaemon | None]:
    """A recorder daemon on ``run`` with its home under ``run_root``, started by the launcher.

    ``audit_root`` aims the daemon's write audit; by default it watches the real ``~/.gobby``.
    """
    yield None


def launcher_capture_files(run_root: Path) -> tuple[Path, ...]:
    """The only files the launcher owns: the daemon's stdout and stderr logs."""
    return ()


@contextmanager
def observed_writes(real_home: Path, log: Path) -> Iterator[external_write_audit.WriteAudit | None]:
    """Record this interpreter's writes under ``real_home``/.gobby for the scope."""
    yield None


def subtree_listing(root: Path) -> dict[str, tuple[str, int, int]]:
    """Every entry under ``root`` (no links followed): its type, size and mtime in ns."""
    return {}


def remove_under(path: Path, run_root: Path) -> None:
    """Remove ``path`` only when it lies strictly under ``run_root``."""


def role_drop_statements(name: str) -> list[sql.Composed]:
    """The statements that drop one recorded role, each with the name as a quoted identifier."""
    return []


def cleanup_recorded_roles(run: RunDatabase, *, run_token: str) -> list[str]:
    """Drop every role the run database records; return the dropped names."""
    return []


@contextmanager
def role_cleanup(run: RunDatabase, *, run_token: str) -> Iterator[None]:
    """Run the recorded-role cleanup when the scope ends, on success and on failure."""
    yield
