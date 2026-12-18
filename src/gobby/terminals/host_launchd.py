"""Launch the gterm host as a per-user launchd job on macOS.

A host started as a launchd job is its own responsible process, so pane shells
and the builds they run are attributed to it instead of to themselves. The job
is bootstrapped from a plist written under ``<socket_dir>/launchd/`` and the
plist is deleted on every exit path; the host's environment is exactly what the
plain spawn would pass.
"""

from __future__ import annotations

import subprocess  # nosec B404
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path

# Every gterm host job label starts with this prefix. `job_label` appends the
# first 12 hex digits of sha256(resolved socket_dir), so an isolated test daemon
# or a second GOBBY_HOME never shares, and so never boots out, the production job.
LABEL_PREFIX = "com.gobby.gterm"
LABEL_DIGEST_CHARS = 12
LAUNCHCTL_PATH = "/bin/launchctl"
LAUNCHD_DIR_NAME = "launchd"
# launchctl answers `list` and `bootstrap` locally; a call slower than this is
# treated as a failed call, so the spawn falls back instead of hanging.
LAUNCHCTL_TIMEOUT_SECONDS = 10.0
# launchctl stderr is surfaced only as a truncated, escaped excerpt.
STDERR_EXCERPT_CHARS = 200
# `launchctl list <label>` exits with this status when the label is not loaded.
LAUNCHCTL_NOT_FOUND_EXIT = 113

Runner = Callable[[Sequence[str]], "subprocess.CompletedProcess[str]"]


class LaunchdError(Exception):
    """A launchd job could not be used; ``kind`` is a fixed refusal token."""

    def __init__(self, kind: str, detail: str = "") -> None:
        super().__init__(f"{kind}: {detail}" if detail else kind)
        self.kind = kind


class LaunchdRefusedError(LaunchdError):
    """Refused before anything was written or bootstrapped."""


class LaunchdBootstrapError(LaunchdError):
    """``launchctl bootstrap`` (or a launchctl call before it) failed."""


class LaunchdHostLiveError(LaunchdError):
    """launchd reports a host running under the label: never fall back or boot out."""


@dataclass(frozen=True)
class JobState:
    loaded: bool
    pid: int | None
    last_exit_status: int | None


def label_for_resolved(resolved_socket_dir: str) -> str:
    raise NotImplementedError


def job_label(socket_dir: Path) -> str:
    raise NotImplementedError


def plist_bytes(
    *,
    label: str,
    argv: Sequence[str],
    env: Mapping[str, str],
    log_path: Path,
    cwd: Path,
) -> bytes:
    raise NotImplementedError


def prepare_launchd_dir(socket_dir: Path, *, uid: int) -> Path:
    raise NotImplementedError


def write_plist(directory: Path, label: str, data: bytes) -> Path:
    raise NotImplementedError


def job_state(label: str, *, runner: Runner) -> JobState:
    raise NotImplementedError


class LaunchdHostJob:
    """Process-like handle for a host running as a launchd job.

    ``pid`` is 0, so the spawn path writes no pidfile for it; the host writes
    its own. ``poll`` reads launchd's record for the label.
    """

    pid = 0

    def __init__(self, label: str, *, runner: Runner) -> None:
        self.label = label
        self._runner = runner

    def poll(self) -> int | None:
        raise NotImplementedError


def launch_host_job(
    *,
    socket_dir: Path,
    argv: Sequence[str],
    env: Mapping[str, str],
    log_path: Path,
    cwd: Path,
    runner: Runner,
    uid: int,
) -> LaunchdHostJob:
    raise NotImplementedError


def bootout_exited_job(label: str, *, runner: Runner, uid: int) -> bool:
    raise NotImplementedError


def system_runner(argv: Sequence[str]) -> subprocess.CompletedProcess[str]:
    raise NotImplementedError


def platform_runner() -> Runner | None:
    raise NotImplementedError


__all__ = [
    "LABEL_PREFIX",
    "LAUNCHCTL_PATH",
    "JobState",
    "LaunchdBootstrapError",
    "LaunchdError",
    "LaunchdHostJob",
    "LaunchdHostLiveError",
    "LaunchdRefusedError",
    "bootout_exited_job",
    "job_label",
    "job_state",
    "launch_host_job",
    "platform_runner",
    "plist_bytes",
    "prepare_launchd_dir",
    "system_runner",
    "write_plist",
]
