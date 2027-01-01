"""Launch the gterm host as a per-user launchd job on macOS.

A host started as a launchd job is its own responsible process, so pane shells
and the builds they run are attributed to it instead of to themselves. The job
is bootstrapped from a plist written under ``<socket_dir>/launchd/`` and the
plist is deleted on every exit path; the host's environment is exactly what the
plain spawn would pass.
"""

from __future__ import annotations

import hashlib
import logging
import os
import plistlib
import re
import stat
import subprocess  # nosec B404
import sys
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING

from gobby.utils import spawn

if TYPE_CHECKING:
    from gobby.config.terminal_host import TerminalHostConfig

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
# launchctl stderr is never surfaced; an error's detail (an exit status) stays
# well within this many characters.
STDERR_EXCERPT_CHARS = 200
# `launchctl list <label>` exits with this status when the label is not loaded.
LAUNCHCTL_NOT_FOUND_EXIT = 113
# What `poll` reports once launchd no longer knows the label.
_NOT_LOADED_STATUS = -1
_LABEL_PATTERN = re.compile(re.escape(LABEL_PREFIX) + rf"\.[0-9a-f]{{{LABEL_DIGEST_CHARS}}}")
_LISTING_LABEL = re.compile(r'^\s*"Label" = "([^"]*)";$', re.MULTILINE)
_LISTING_PID = re.compile(r'^\s*"PID" = (.*)$', re.MULTILINE)
_LISTING_STATUS = re.compile(r'^\s*"LastExitStatus" = (.*)$', re.MULTILINE)
# ASCII digits only: `\d` would also take other scripts' digits.
_PID_VALUE = re.compile(r"([0-9]+);")
_STATUS_VALUE = re.compile(r"(-?[0-9]+);")
_PID_RANGE = range(0, 2**32)
_STATUS_RANGE = range(-(2**31), 2**31)

logger = logging.getLogger(__name__)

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
    digest = hashlib.sha256(resolved_socket_dir.encode("utf-8")).hexdigest()
    return f"{LABEL_PREFIX}.{digest[:LABEL_DIGEST_CHARS]}"


def job_label(socket_dir: Path) -> str:
    return label_for_resolved(str(socket_dir.resolve()))


def _is_xml_char(ch: str) -> bool:
    # XML 1.0 characters, minus CR: a parser normalizes it to LF, which would
    # alter the value, so it is refused like the forbidden ones.
    code = ord(ch)
    return (
        code in (0x9, 0xA)
        or 0x20 <= code <= 0xD7FF
        or 0xE000 <= code <= 0xFFFD
        or 0x10000 <= code <= 0x10FFFF
    )


def _require_xml_text(values: Sequence[str]) -> None:
    # Fail closed: a value XML 1.0 cannot carry refuses the job; it is never
    # dropped or altered. The refusal names no value.
    for value in values:
        if not all(_is_xml_char(ch) for ch in value):
            raise LaunchdRefusedError("forbidden_character")


def plist_bytes(
    *,
    label: str,
    argv: Sequence[str],
    env: Mapping[str, str],
    log_path: Path,
    cwd: Path,
) -> bytes:
    _require_xml_text([label, str(cwd), str(log_path), *argv, *env.keys(), *env.values()])
    document: dict[str, object] = {
        "Label": label,
        "ProgramArguments": list(argv),
        "EnvironmentVariables": dict(env),
        "WorkingDirectory": str(cwd),
        "StandardOutPath": str(log_path),
        "StandardErrorPath": str(log_path),
        "RunAtLoad": True,
        "KeepAlive": False,
        "ProcessType": "Interactive",
        "AbandonProcessGroup": True,
    }
    return plistlib.dumps(document)


def prepare_launchd_dir(socket_dir: Path, *, uid: int) -> Path:
    directory = socket_dir / LAUNCHD_DIR_NAME
    try:
        # Created at its final mode, so there is no window with looser bits.
        os.mkdir(directory, 0o700)
    except FileExistsError:
        pass
    except OSError as exc:
        raise LaunchdRefusedError("unsafe_directory") from exc
    info = directory.lstat()
    # Refuse, never repair: a symlink, a non-directory, a foreign owner or any
    # group/other bit means someone else may control what launchd reads.
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != uid or stat.S_IMODE(info.st_mode) != 0o700:
        raise LaunchdRefusedError("unsafe_directory")
    return directory


def _plist_name(label: str) -> str:
    if not _LABEL_PATTERN.fullmatch(label):
        raise LaunchdRefusedError("invalid_label")
    return f"{label}.plist"


def _open_directory(directory: Path) -> int:
    try:
        fd = os.open(directory, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC)
    except OSError as exc:
        raise LaunchdRefusedError("unsafe_directory") from exc
    # The descriptor itself is checked: a directory swapped in after the path
    # check must not receive or lose a plist. Its owner must be us and no
    # group or other bit may be set.
    try:
        info = os.fstat(fd)
    except OSError as exc:
        os.close(fd)
        raise LaunchdRefusedError("unsafe_directory") from exc
    loose = info.st_mode & 0o077
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid() or loose:
        os.close(fd)
        raise LaunchdRefusedError("unsafe_directory")
    return fd


def write_plist(directory: Path, label: str, data: bytes) -> Path:
    name = _plist_name(label)
    dir_fd = _open_directory(directory)
    try:
        flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_CLOEXEC
        try:
            fd = os.open(name, flags, 0o600, dir_fd=dir_fd)
        except FileExistsError as exc:
            raise LaunchdRefusedError("plist_exists") from exc
        except OSError as exc:
            raise LaunchdRefusedError("plist_unwritable") from exc
        try:
            with os.fdopen(fd, "wb") as handle:
                handle.write(data)
        except OSError as exc:
            os.unlink(name, dir_fd=dir_fd)
            raise LaunchdRefusedError("plist_unwritable") from exc
        except BaseException:
            os.unlink(name, dir_fd=dir_fd)
            raise
    finally:
        os.close(dir_fd)
    return directory / name


def sweep_plist(directory: Path, label: str) -> None:
    # unlink removes a symlink itself and never follows it.
    dir_fd = _open_directory(directory)
    try:
        os.unlink(_plist_name(label), dir_fd=dir_fd)
    except FileNotFoundError:
        pass
    except OSError as exc:
        raise LaunchdRefusedError("plist_unwritable") from exc
    finally:
        os.close(dir_fd)


def _run(runner: Runner, argv: list[str]) -> subprocess.CompletedProcess[str]:
    # Errors name the verb only: launchctl argv carries paths and the label.
    verb = argv[1]
    try:
        return runner(argv)
    except subprocess.TimeoutExpired as exc:
        raise LaunchdBootstrapError("launchctl_timeout", verb) from exc
    except OSError as exc:
        raise LaunchdBootstrapError("launchctl_unavailable", verb) from exc


def job_state(label: str, *, runner: Runner) -> JobState:
    completed = _run(runner, [LAUNCHCTL_PATH, "list", label])
    if completed.returncode == LAUNCHCTL_NOT_FOUND_EXIT:
        return JobState(loaded=False, pid=None, last_exit_status=None)
    if completed.returncode != 0:
        raise LaunchdBootstrapError("list_failed", f"exit {completed.returncode}")
    out = completed.stdout or ""
    # Fail closed: a listing that does not name this label is never read as
    # "not loaded" or "no host".
    label_match = _LISTING_LABEL.search(out)
    if label_match is None or label_match.group(1) != label:
        raise LaunchdBootstrapError("unreadable_listing")
    return JobState(
        loaded=True,
        pid=_listing_int(out, _LISTING_PID, _PID_VALUE, _PID_RANGE),
        last_exit_status=_listing_int(out, _LISTING_STATUS, _STATUS_VALUE, _STATUS_RANGE),
    )


def _listing_int(
    listing: str, line: re.Pattern[str], value: re.Pattern[str], bounds: range
) -> int | None:
    # An absent key is None. A present key whose value is unreadable or out of
    # the u32/i32 range launchd uses is an error, never "no PID" (fail closed).
    found = line.search(listing)
    if found is None:
        return None
    parsed = value.fullmatch(found.group(1).strip())
    if parsed is None:
        raise LaunchdBootstrapError("unreadable_listing")
    try:
        # int() refuses a digit run past the interpreter's conversion limit.
        number = int(parsed.group(1))
    except ValueError as exc:
        raise LaunchdBootstrapError("unreadable_listing") from exc
    if number not in bounds:
        raise LaunchdBootstrapError("unreadable_listing")
    return number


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
        try:
            state = job_state(self.label, runner=self._runner)
        except LaunchdError:
            # An unreadable record keeps the host counted as running, so the
            # caller never rotates the token under a live host.
            return None
        if state.pid is not None:
            return None
        if not state.loaded:
            return _NOT_LOADED_STATUS
        return state.last_exit_status if state.last_exit_status is not None else 0


def _bootout(label: str, *, runner: Runner, uid: int) -> subprocess.CompletedProcess[str]:
    return _run(runner, [LAUNCHCTL_PATH, "bootout", f"gui/{uid}/{label}"])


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
    label = job_label(socket_dir)
    data = plist_bytes(label=label, argv=argv, env=env, log_path=log_path, cwd=cwd)
    directory = prepare_launchd_dir(socket_dir, uid=uid)
    state = job_state(label, runner=runner)
    if state.pid is not None:
        raise LaunchdHostLiveError("host_running")
    if state.loaded:
        # A loaded label with no process is a finished host; bootstrap refuses
        # a label that is still loaded.
        _bootout(label, runner=runner, uid=uid)
    sweep_plist(directory, label)
    path = write_plist(directory, label, data)
    try:
        completed = _run(runner, [LAUNCHCTL_PATH, "bootstrap", f"gui/{uid}", str(path)])
    finally:
        sweep_plist(directory, label)
    if completed.returncode != 0:
        # The exit status only: launchctl stderr may echo the plist's env or argv.
        raise LaunchdBootstrapError("bootstrap_failed", f"exit {completed.returncode}")
    return LaunchdHostJob(label, runner=runner)


def launch_or_none(
    *,
    socket_dir: Path,
    argv: Sequence[str],
    env: Mapping[str, str],
    log_path: Path,
    cwd: Path,
    runner: Runner,
) -> LaunchdHostJob | None:
    """Launch the job, or return None after one warning so the caller spawns plainly.

    A host launchd reports running is never bypassed: that error propagates.
    The plain spawn that follows a refusal keeps its own single-owner guard
    (pidfile, socket and ping), so a host launchd could not report is not doubled.
    """
    try:
        return launch_host_job(
            socket_dir=socket_dir,
            argv=argv,
            env=env,
            log_path=log_path,
            cwd=cwd,
            runner=runner,
            uid=os.getuid(),
        )
    except LaunchdHostLiveError:
        raise
    except LaunchdError as exc:
        logger.warning(
            "gterm host launchd job %s unavailable (%s); using the plain spawn",
            job_label(socket_dir),
            exc.kind,
        )
        return None


def host_job_running(socket_dir: Path, runner: Runner | None) -> bool:
    """Whether launchd reports a host running under this socket dir's label.

    The spawn path asks before rotating the control token, so a live job's
    host keeps the token it read. An unreadable record answers False: the
    launch that follows reads it again and takes the plain spawn, whose
    single-owner guard (pidfile, socket and ping) still applies.
    """
    if runner is None:
        return False
    try:
        return job_state(job_label(socket_dir), runner=runner).pid is not None
    except LaunchdError:
        return False


def bootout_exited_job(label: str, *, runner: Runner, uid: int) -> bool:
    """Remove launchd's record of a finished host; never touch a running one."""
    try:
        state = job_state(label, runner=runner)
        if not state.loaded or state.pid is not None:
            return False
        return _bootout(label, runner=runner, uid=uid).returncode == 0
    except LaunchdError as exc:
        logger.warning("gterm host launchd job %s not booted out (%s)", label, exc.kind)
        return False


def system_runner(argv: Sequence[str]) -> subprocess.CompletedProcess[str]:
    # Explicit argv, no shell; on timeout the child is killed and reaped.
    return spawn.run(
        list(argv),
        capture_output=True,
        text=True,
        timeout=LAUNCHCTL_TIMEOUT_SECONDS,
        check=False,
    )


def platform_runner() -> Runner | None:
    return system_runner if sys.platform == "darwin" else None


def runner_for(config: TerminalHostConfig) -> Runner | None:
    """The launchctl runner for this config: None unless the key enables the job."""
    return platform_runner() if config.launchd_job else None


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
    "host_job_running",
    "job_label",
    "job_state",
    "launch_host_job",
    "launch_or_none",
    "platform_runner",
    "plist_bytes",
    "prepare_launchd_dir",
    "runner_for",
    "sweep_plist",
    "system_runner",
    "write_plist",
]
