"""Remove agent Cargo build folders that no registered checkout owns."""

from __future__ import annotations

import fcntl
import json
import os
import re
import shutil
import stat
import subprocess
import time
from collections.abc import Callable, Collection, Iterable, Iterator, Mapping
from contextlib import ExitStack, contextmanager
from dataclasses import dataclass
from enum import StrEnum
from functools import partial
from pathlib import Path

import psutil

from gobby.agents.cargo_target import checkout_component
from gobby.agents.constants import agent_home_cache_root

QUIET_SECONDS = 24 * 60 * 60
WORKSPACE_QUIET_SECONDS = 12 * 60 * 60
# Test executables one live tree keeps before its oldest unrecent copies go. Cargo relinks a
# removed test executable on its next run, so a trim costs a relink, never a wrong build.
TEST_EXECUTABLE_BUDGET_BYTES = 8 * 1024**3
_AGENT_SUFFIX = "-agent"
_PROFILES = ("debug", "release")
# Cargo's hashed executables: ``<stem>-<16 hex digits>``, the digits being the unit's metadata hash.
_HASHED_EXECUTABLE = re.compile(r"^(?P<stem>.+)-(?P<meta>[0-9a-f]{16})$")
# A unit's fingerprint directory: ``<package>-<metadata hash>``.
_FINGERPRINT_UNIT = re.compile(r"^.+-(?P<meta>[0-9a-f]{16})$")


class SweepAction(StrEnum):
    WOULD_REMOVE = "would-remove"
    REMOVED = "removed"
    KEEP_LIVE = "keep-live"
    KEEP_RECENT = "keep-recent"
    REFUSED = "refused"
    LEGACY_EMPTY = "legacy-empty"


@dataclass(frozen=True)
class SweepFinding:
    path: Path
    action: SweepAction
    size_bytes: int = 0
    detail: str = ""
    session: int | None = None
    age_seconds: int | None = None
    profile_files: tuple[str, ...] = ()


def sweep_build_root(
    root: Path,
    checkouts: Iterable[Path],
    *,
    apply: bool = False,
    now: float | None = None,
    quiet_seconds: float = QUIET_SECONDS,
    executable_budget_bytes: int = TEST_EXECUTABLE_BUDGET_BYTES,
) -> list[SweepFinding]:
    """Classify every build folder under ``root``; remove the stale unowned ones when ``apply``.

    A folder is owned when its checkout component matches a registered checkout, in any
    project and either trust domain. Folders touched within ``quiet_seconds`` are kept
    because a build may still be writing them. Links and non-directories are reported
    as refused and never followed. Owned folders also get their test executables trimmed
    to ``executable_budget_bytes``, oldest first; unowned folders are removed whole instead.
    """
    if root.is_symlink():
        return [SweepFinding(root, SweepAction.REFUSED, detail="symbolic link, not followed")]
    live = {checkout_component(checkout) for checkout in checkouts}
    clock = time.time() if now is None else now
    findings: list[SweepFinding] = []
    for folder in _build_folders(root):
        finding = _classify(root, folder, live, clock, quiet_seconds, apply=apply)
        findings.append(finding)
        if finding.action is SweepAction.KEEP_LIVE:
            findings.extend(
                _trim_test_executables(
                    root, folder, clock, quiet_seconds, executable_budget_bytes, apply=apply
                )
            )
    return findings


def legacy_empty_cache_target() -> SweepFinding | None:
    """Report the pre-#25825 shared cargo target when it is an empty real directory.

    Never removed here: the sweep reports it so the operator removes it by hand.
    """
    legacy = agent_home_cache_root() / "cargo-target"
    if legacy.is_symlink() or not legacy.is_dir():
        return None
    if next(legacy.iterdir(), None) is not None:
        return None
    return SweepFinding(
        legacy, SweepAction.LEGACY_EMPTY, detail="empty legacy shared target; remove by hand"
    )


def _build_folders(root: Path) -> list[Path]:
    """List entries one level below each trust-domain root, without following links."""
    folders: list[Path] = []
    for project in _children(root, root / "cargo-target-v2"):
        if project.is_symlink() or not project.is_dir():
            folders.append(project)
            continue
        folders.extend(_children(root, project))
    folders.extend(_children(root, root / "sandbox" / "cargo-target"))
    return folders


def _path_has_link(anchor: Path, path: Path) -> bool:
    """True when a component of ``path`` below ``anchor`` is a symbolic link."""
    current = anchor
    for part in path.relative_to(anchor).parts:
        current = current / part
        if current.is_symlink():
            return True
    return False


def _children(anchor: Path, directory: Path) -> list[Path]:
    if _path_has_link(anchor, directory) or not directory.is_dir():
        return []
    return sorted(directory.iterdir())


def _remove_tree_nofollow(anchor: Path, folder: Path) -> None:
    """Remove ``folder`` through its parent's descriptor, opened without following links.

    ``shutil.rmtree`` with ``dir_fd`` refuses a link at ``folder`` itself and walks the
    subtree by descriptor, so a link swapped in anywhere on the way never redirects it.
    """
    parent_fd = _open_dir_nofollow(anchor, folder.parent)
    try:
        shutil.rmtree(folder.name, dir_fd=parent_fd)
    finally:
        os.close(parent_fd)


def _classify(
    anchor: Path,
    folder: Path,
    live: set[str],
    clock: float,
    quiet_seconds: float,
    *,
    apply: bool,
) -> SweepFinding:
    if folder.is_symlink():
        return SweepFinding(folder, SweepAction.REFUSED, detail="symbolic link, not followed")
    if not folder.is_dir():
        return SweepFinding(folder, SweepAction.REFUSED, detail="not a directory")
    if folder.name.removesuffix(_AGENT_SUFFIX) in live:
        return SweepFinding(folder, SweepAction.KEEP_LIVE)
    try:
        newest, size = _scan(folder)
    except OSError as exc:
        return SweepFinding(folder, SweepAction.REFUSED, detail=str(exc))
    if clock - newest < quiet_seconds:
        return SweepFinding(folder, SweepAction.KEEP_RECENT, size_bytes=size)
    if not apply:
        return SweepFinding(folder, SweepAction.WOULD_REMOVE, size_bytes=size)
    try:
        _remove_tree_nofollow(anchor, folder)
    except OSError as exc:
        return SweepFinding(folder, SweepAction.REFUSED, size_bytes=size, detail=str(exc))
    return SweepFinding(folder, SweepAction.REMOVED, size_bytes=size)


def _test_metas(profile_fd: int) -> set[str]:
    """Metadata hashes of the profile's units whose fingerprint names a test target."""
    try:
        fingerprints_fd = os.open(".fingerprint", _DIR_FLAGS, dir_fd=profile_fd)
    except OSError:
        return set()
    metas: set[str] = set()
    try:
        units: list[tuple[str, str]] = []
        with os.scandir(fingerprints_fd) as entries:
            for entry in entries:
                match = _FINGERPRINT_UNIT.match(entry.name)
                if match is not None and entry.is_dir(follow_symlinks=False):
                    units.append((entry.name, match["meta"]))
        for name, meta in units:
            try:
                unit_fd = os.open(name, _DIR_FLAGS, dir_fd=fingerprints_fd)
            except OSError:
                continue
            try:
                if any(child.startswith("test-") for child in os.listdir(unit_fd)):
                    metas.add(meta)
            finally:
                os.close(unit_fd)
    finally:
        os.close(fingerprints_fd)
    return metas


def _trim_test_executables(
    anchor: Path,
    tree: Path,
    clock: float,
    quiet_seconds: float,
    budget_bytes: int,
    *,
    apply: bool,
) -> list[SweepFinding]:
    """Report or remove the oldest test executables above ``budget_bytes`` in a live tree.

    Only hashed executables whose unit is a test target are candidates, so bins, data
    files and unhashed names are never touched. A tree at or under the budget keeps all of
    them. Above it, the oldest copies go first and the trim stops once the tree is back
    under budget. A copy written inside the quiet window is never trimmed, so a feature or
    RUSTFLAGS variant that a build just linked survives.
    """
    findings: list[SweepFinding] = []
    for profile in _PROFILES:
        deps = tree / profile / "deps"
        # A sandboxed build owns this tree and can swap any directory in it for a link at any
        # moment, so every step from the anchor down is fd-relative and refuses links: the
        # unlink below lands in the directory that was opened, never in a re-resolved path.
        try:
            profile_fd = _open_dir_nofollow(anchor, tree / profile)
        except OSError:
            if _path_has_link(anchor, deps):
                findings.append(
                    SweepFinding(deps, SweepAction.REFUSED, detail="symbolic link, not followed")
                )
            continue
        try:
            findings.extend(
                _trim_profile(profile_fd, deps, clock, quiet_seconds, budget_bytes, apply=apply)
            )
        finally:
            os.close(profile_fd)
    return findings


def _trim_profile(
    profile_fd: int,
    deps: Path,
    clock: float,
    quiet_seconds: float,
    budget_bytes: int,
    *,
    apply: bool,
) -> list[SweepFinding]:
    try:
        deps_fd = os.open("deps", _DIR_FLAGS, dir_fd=profile_fd)
    except OSError:
        if os.path.islink(deps):
            return [SweepFinding(deps, SweepAction.REFUSED, detail="symbolic link, not followed")]
        return []
    findings: list[SweepFinding] = []
    try:
        metas = _test_metas(profile_fd)
        candidates: list[tuple[float, int, str]] = []
        with os.scandir(deps_fd) as entries:
            for entry in entries:
                match = _HASHED_EXECUTABLE.match(entry.name)
                if match is None or match["meta"] not in metas:
                    continue
                info = entry.stat(follow_symlinks=False)
                if not _is_executable_file(info):
                    continue
                candidates.append((info.st_mtime, info.st_size, entry.name))
        excess = sum(size for _, size, _ in candidates) - budget_bytes
        for mtime, size, name in sorted(candidates):
            if excess <= 0:
                break
            path = deps / name
            if clock - mtime < quiet_seconds:
                findings.append(SweepFinding(path, SweepAction.KEEP_RECENT, size_bytes=size))
                continue
            if not apply:
                findings.append(SweepFinding(path, SweepAction.WOULD_REMOVE, size_bytes=size))
                excess -= size
                continue
            try:
                os.unlink(name, dir_fd=deps_fd)
            except OSError as exc:
                findings.append(
                    SweepFinding(path, SweepAction.REFUSED, size_bytes=size, detail=str(exc))
                )
                continue
            findings.append(SweepFinding(path, SweepAction.REMOVED, size_bytes=size))
            excess -= size
    finally:
        os.close(deps_fd)
    return findings


_DIR_FLAGS = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW


def _open_dir_nofollow(anchor: Path, path: Path) -> int:
    """Open ``path`` as a directory, walking from ``anchor`` one component at a time.

    Each component is opened relative to its parent's descriptor with ``O_NOFOLLOW``, so a
    link anywhere below ``anchor`` fails the open instead of redirecting it.
    """
    fd = os.open(anchor, _DIR_FLAGS)
    try:
        for part in path.relative_to(anchor).parts:
            child = os.open(part, _DIR_FLAGS, dir_fd=fd)
            os.close(fd)
            fd = child
    except BaseException:
        os.close(fd)
        raise
    return fd


def _is_executable_file(info: os.stat_result) -> bool:
    return stat.S_ISREG(info.st_mode) and bool(info.st_mode & _ANY_EXECUTE)


_ANY_EXECUTE = stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH


def _propagate(error: OSError) -> None:
    raise error


def _scan(folder: Path) -> tuple[float, int]:
    """Return the newest mtime and file bytes under ``folder``.

    Links are read, never followed. An unreadable subtree raises so the caller keeps it.
    """
    newest = folder.lstat().st_mtime
    size = 0
    for dirpath, dirnames, filenames in os.walk(folder, onerror=_propagate):
        for name in (*dirnames, *filenames):
            info = os.lstat(os.path.join(dirpath, name))
            newest = max(newest, info.st_mtime)
            if not stat.S_ISDIR(info.st_mode):
                size += info.st_size
    return newest, size


_CACHE_TAG = "CACHEDIR.TAG"
_CACHE_SIGNATURE = b"Signature: 8a477f597d28d172789f06886806bc55\n"
_RUSTC_INFO = ".rustc_info.json"
_WORKSPACE_SESSION = re.compile(r"session-([1-9][0-9]*)")
_TARGET_TRIPLE = re.compile(r"[a-zA-Z0-9_]+(?:-[a-zA-Z0-9_]+){2,4}")
_PROFILE_LOCKS = frozenset({".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"})
_TEST_SRT_HOME = "gobby-test-srt-home"
_FOREIGN_WORKSPACE_ENTRIES = frozenset({".git", ".gobby-checkout"})


def has_workspace_receipt(project: Path, project_id: str) -> bool:
    """Check the existing local ownership receipt without creating or adopting a workspace."""
    try:
        git_dir = project.with_name(f"{project.name}.git")
        git_fd = _open_dir_nofollow(Path(project.anchor), git_dir)
        try:
            receipt: object = json.loads(_read_small_file(git_fd, "workspace-project.json", 4096))
            return receipt == {"project_id": project_id, "name": project.name}
        finally:
            os.close(git_fd)
    except (OSError, ValueError):
        return False


def _read_small_file(fd: int, name: str, limit: int) -> bytes:
    file_fd = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=fd)
    try:
        if not stat.S_ISREG(os.fstat(file_fd).st_mode):
            raise ValueError(f"{name} is not a regular file")
        return os.read(file_fd, limit)
    finally:
        os.close(file_fd)


def _workspace_children(path: Path) -> list[Path]:
    try:
        fd = _open_dir_nofollow(Path(path.anchor), path)
        try:
            return [path / name for name in sorted(os.listdir(fd))]
        finally:
            os.close(fd)
    except OSError:
        return []


def _workspace_targets(project: Path) -> Iterator[tuple[int, Path]]:
    """Find marked trees below numbered sessions, including archived persistent sessions."""
    anchor = Path(project.anchor)
    for definition in _workspace_children(project):
        for container in (definition, definition / "history"):
            for session in _workspace_children(container):
                match = _WORKSPACE_SESSION.fullmatch(session.name)
                if not match:
                    continue
                try:
                    fd = _open_dir_nofollow(anchor, session)
                except OSError:
                    continue
                try:
                    device = os.fstat(fd).st_dev
                    for relative, directories, files, child_fd in os.fwalk(".", dir_fd=fd):
                        if os.fstat(child_fd).st_dev != device:
                            directories.clear()
                            continue
                        directories[:] = sorted(
                            directory for directory in directories if not directory.startswith(".")
                        )
                        if relative != "." and (_CACHE_TAG in files or _RUSTC_INFO in files):
                            directories.clear()
                            yield int(match[1]), session / relative
                finally:
                    os.close(fd)


def _workspace_mounts() -> tuple[Path, ...]:
    partitions = psutil.disk_partitions(all=True)
    if not partitions:
        raise ValueError("Cargo target mount points could not be checked")
    mounts = (Path(partition.mountpoint) for partition in partitions)
    return tuple(mount for mount in mounts if mount != mount.parent)


def _check_workspace_mounts(folder: Path, mounts: Iterable[Path]) -> None:
    for mount in mounts:
        if folder.is_relative_to(mount) or mount.is_relative_to(folder):
            raise ValueError(f"Cargo target crosses a mount point: {mount}")


def _check_workspace_git_index(folder: Path) -> None:
    """Fail closed for tracked paths, selecting each enclosing repository by location."""
    for ancestor in folder.parents:
        try:
            (ancestor / ".git").lstat()
        except FileNotFoundError:
            continue
        try:
            result = subprocess.run(
                [
                    "git",
                    "--no-pager",
                    "--no-optional-locks",
                    "-C",
                    str(ancestor),
                    "--git-dir=.git",
                    "--work-tree=.",
                    "-c",
                    "core.fsmonitor=false",
                    "-c",
                    "core.hooksPath=/dev/null",
                    "ls-files",
                    "--cached",
                    "-z",
                    "--",
                    f":(icase,literal){folder.relative_to(ancestor)}",
                ],
                env={key: value for key, value in os.environ.items() if not key.startswith("GIT_")},
                capture_output=True,
                timeout=10,
                check=False,
            )
        except (OSError, subprocess.TimeoutExpired) as exc:
            raise ValueError("Cargo target Git index could not be checked") from exc
        if result.returncode or result.stderr:
            raise ValueError("Cargo target Git index could not be checked")
        if result.stdout:
            raise ValueError("Git tracks files in the Cargo target")


def _entry_identity(info: os.stat_result) -> tuple[int, ...]:
    return (
        info.st_dev,
        info.st_ino,
        info.st_mode,
        info.st_size,
        info.st_mtime_ns,
        info.st_ctime_ns,
    )


@dataclass
class _WorkspaceInventory:
    size: int
    newest: float
    entries: dict[tuple[str, ...], tuple[int, ...]]
    locks: list[tuple[str, ...]]
    profile_files: list[str]
    problem: str = ""


def _workspace_inventory(fd: int) -> _WorkspaceInventory:
    root = os.fstat(fd)
    inventory = _WorkspaceInventory(0, root.st_mtime, {(): _entry_identity(root)}, [], [])
    try:
        if _read_small_file(fd, _CACHE_TAG, len(_CACHE_SIGNATURE)) != _CACHE_SIGNATURE:
            inventory.problem = "unrecognized Cargo cache tag"
            return inventory
    except FileNotFoundError:
        inventory.problem = "missing Cargo cache tag"
    if not inventory.problem:
        try:
            if not _read_small_file(fd, _RUSTC_INFO, 1):
                inventory.problem = "empty Cargo rustc metadata"
        except FileNotFoundError:
            inventory.problem = "missing Cargo rustc metadata"
    counted_links: set[tuple[int, int]] = set()
    profiles: set[tuple[str, ...]] = set()
    triples_with_tmp: set[str] = set()

    def refuse_output(path: tuple[str, ...]) -> None:
        if not inventory.problem:
            inventory.problem = f"unrecognized Cargo output: {'/'.join(path)}"

    def scan(
        parent: int, prefix: tuple[str, ...], profile: tuple[str, ...] = (), auxiliary: bool = False
    ) -> None:
        names = set(os.listdir(parent))
        triple_root = len(prefix) == 1 and bool(_TARGET_TRIPLE.fullmatch(prefix[0]))
        if not profile and not auxiliary and prefix:
            under_triple = len(prefix) == 2 and bool(_TARGET_TRIPLE.fullmatch(prefix[0]))
            could_be_profile = len(prefix) == 1 or under_triple
            if prefix == (_TEST_SRT_HOME,):
                auxiliary = True
            elif under_triple and prefix[1] == "tmp":
                auxiliary = True
                triples_with_tmp.add(prefix[0])
            elif could_be_profile and (prefix[-1] in _PROFILES or names & _PROFILE_LOCKS):
                profile = prefix
                profiles.add(profile)
            elif not (triple_root or prefix == ("tmp",)):
                refuse_output(prefix)
        for name in sorted(names):
            path = (*prefix, name)
            info = os.stat(name, dir_fd=parent, follow_symlinks=False)
            inventory.entries[path] = _entry_identity(info)
            inventory.newest = max(inventory.newest, info.st_mtime)
            local = info.st_dev == root.st_dev
            directory = stat.S_ISDIR(info.st_mode)
            regular = stat.S_ISREG(info.st_mode)
            link = stat.S_ISLNK(info.st_mode)
            is_lock = bool(profile) and prefix == profile and name in _PROFILE_LOCKS
            foreign = name.casefold() in _FOREIGN_WORKSPACE_ENTRIES or (
                name.casefold() == _TEST_SRT_HOME and not (directory and path == (_TEST_SRT_HOME,))
            )
            if not local or foreign:
                refuse_output(path)
            elif is_lock:
                if regular and info.st_size == 0:
                    inventory.locks.append(path)
                else:
                    refuse_output(path)
            elif (profile or auxiliary) and (directory or regular or link):
                if prefix == profile and not directory:
                    inventory.profile_files.append("/".join(path))
            elif not (
                (directory or regular and name in (_CACHE_TAG, _RUSTC_INFO))
                and (not prefix or triple_root)
            ):
                refuse_output(path)
            if directory:
                if not local:
                    continue
                child = os.open(name, _DIR_FLAGS, dir_fd=parent)
                try:
                    if _entry_identity(os.fstat(child)) != _entry_identity(info):
                        raise ValueError("Cargo output changed during discovery")
                    scan(child, path, profile, auxiliary)
                finally:
                    os.close(child)
            else:
                inode = (info.st_dev, info.st_ino)
                if inode not in counted_links:
                    inventory.size += info.st_size
                if info.st_nlink > 1:
                    counted_links.add(inode)

    scan(fd, ())
    if not inventory.problem and (
        not profiles
        or not profiles <= {entry[:-1] for entry in inventory.locks}
        or not triples_with_tmp <= {path[0] for path in profiles if len(path) == 2}
    ):
        inventory.problem = "Cargo profile lock could not be verified"
    return inventory


def _workspace_folder_in_use(folder: Path, lock_fds: Collection[int] = ()) -> bool:
    try:
        result = subprocess.run(
            ["lsof", "-nP", "-F0pf", "+D", str(folder)],
            capture_output=True,
            timeout=30,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired):
        return True
    if result.stderr or result.returncode not in (0, 1):
        return True
    if not result.stdout:
        return result.returncode != 1
    # Only the specific Cargo locks held by this sweep may be open. Other files
    # or working directories held by the sweeper itself still count as in use.
    fields = set(result.stdout.replace(b"\n", b"").split(b"\0")) - {b""}
    owner = f"p{os.getpid()}".encode()
    expected_fds = {f"f{fd}".encode() for fd in lock_fds}
    return owner not in fields or not fields & expected_fds or not fields <= {owner, *expected_fds}


@contextmanager
def _lock_workspace_build(folder: Path, inventory: _WorkspaceInventory) -> Iterator[set[int]]:
    """Keep Cargo's existing exclusive profile locks through the process probe and removal."""
    anchor = Path(folder.anchor)
    lock_fds = set()
    with ExitStack() as stack:
        for entry in inventory.locks:
            parent_fd = _open_dir_nofollow(anchor, folder.joinpath(*entry[:-1]))
            try:
                lock = os.open(
                    entry[-1], os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=parent_fd
                )
            finally:
                os.close(parent_fd)
            stack.callback(os.close, lock)
            if _entry_identity(os.fstat(lock)) != inventory.entries[entry]:
                raise ValueError("Cargo profile lock changed")
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            lock_fds.add(lock)
        yield lock_fds


def _remove_workspace_build(
    folder: Path, inventory: _WorkspaceInventory, confirm: Callable[[], None]
) -> None:
    """Unlink only inventoried entries, through pinned directory descriptors."""
    confirm()
    _check_workspace_mounts(folder, _workspace_mounts())
    anchor = Path(folder.anchor)
    parent = _open_dir_nofollow(anchor, folder.parent)
    try:
        fd = os.open(folder.name, _DIR_FLAGS, dir_fd=parent)
        try:
            current = _workspace_inventory(fd)
            if current.problem or current.entries != inventory.entries:
                raise ValueError("Cargo output changed after the process check")
            _check_workspace_git_index(folder)
            unlinked: set[tuple[int, int]] = set()

            def verify_root() -> None:
                current_parent = _open_dir_nofollow(anchor, folder.parent)
                try:
                    if not os.path.samestat(os.fstat(parent), os.fstat(current_parent)):
                        raise ValueError("Cargo output parent directory was replaced")
                    _verify_workspace_directory(current_parent, folder.name, fd)
                finally:
                    os.close(current_parent)

            def remove(owner: int, name: str, directory: int, prefix: tuple[str, ...]) -> None:
                verify_root()
                _verify_workspace_directory(owner, name, directory)
                # Keep held locks and the identifying cache tag until their payload is gone.
                markers = _PROFILE_LOCKS | {_CACHE_TAG, _RUSTC_INFO}
                for name in sorted(os.listdir(directory), key=markers.__contains__):
                    path = (*prefix, name)
                    info = os.stat(name, dir_fd=directory, follow_symlinks=False)
                    expected = inventory.entries.get(path)
                    actual = _entry_identity(info)
                    inode = (info.st_dev, info.st_ino)
                    # An earlier unlink of another name for this inode changed only its ctime.
                    if (
                        expected is None
                        or actual[:-1] != expected[:-1]
                        or (actual[-1] != expected[-1] and inode not in unlinked)
                    ):
                        raise ValueError("Cargo output changed during removal")
                    if stat.S_ISDIR(info.st_mode):
                        child = os.open(name, _DIR_FLAGS, dir_fd=directory)
                        try:
                            if _entry_identity(os.fstat(child)) != _entry_identity(info):
                                raise ValueError("Cargo output directory changed during removal")
                            remove(directory, name, child, path)
                            _remove_workspace_directory(directory, name, child)
                        finally:
                            os.close(child)
                    else:
                        os.unlink(name, dir_fd=directory)
                        if info.st_nlink > 1:
                            unlinked.add(inode)

            remove(parent, folder.name, fd, ())
            verify_root()
            _remove_workspace_directory(parent, folder.name, fd)
        finally:
            os.close(fd)
    finally:
        os.close(parent)


def _verify_workspace_directory(parent: int, name: str, fd: int) -> None:
    info = os.stat(name, dir_fd=parent, follow_symlinks=False)
    if not os.path.samestat(info, os.fstat(fd)):
        raise ValueError("Cargo output directory was replaced")


def _remove_workspace_directory(parent: int, name: str, fd: int) -> None:
    _verify_workspace_directory(parent, name, fd)
    os.rmdir(name, dir_fd=parent)


def sweep_workspace_builds(
    project: Path,
    sessions: Mapping[int, bool],
    *,
    session_status: Callable[[int], bool | None],
    apply: bool = False,
) -> list[SweepFinding]:
    """Sweep only recognized Cargo targets belonging to known local project sessions."""

    def confirm(session: int) -> None:
        current = session_status(session)
        if current is None or (sessions[session] and not current):
            raise ValueError("workspace ownership or session status changed")

    clock = time.time()
    findings = []
    try:
        mounts = _workspace_mounts()
    except (OSError, ValueError, psutil.Error):
        mounts = None
    # Close the discovery descriptors before checking whether anything is open.
    for session, folder in list(_workspace_targets(project)):
        size = 0
        age = None
        detail = ""
        profile_files: tuple[str, ...] = ()
        try:
            if mounts is None:
                raise ValueError("Cargo target mount points could not be checked")
            _check_workspace_mounts(folder, mounts)
            fd = _open_dir_nofollow(Path(project.anchor), folder)
            try:
                inventory = _workspace_inventory(fd)
            finally:
                os.close(fd)
            size = inventory.size
            age = max(0, int(clock - inventory.newest))
            if inventory.problem:
                raise ValueError(inventory.problem)
            if session not in sessions:
                raise ValueError("no local session record")
            _check_workspace_git_index(folder)
            if not sessions[session] and age < WORKSPACE_QUIET_SECONDS:
                action = SweepAction.KEEP_RECENT
            else:
                with _lock_workspace_build(folder, inventory) as lock_fds:
                    if _workspace_folder_in_use(folder, lock_fds):
                        raise ValueError("folder is in use or open files could not be checked")
                    if apply:
                        _remove_workspace_build(folder, inventory, partial(confirm, session))
                action = SweepAction.REMOVED if apply else SweepAction.WOULD_REMOVE
                profile_files = tuple(inventory.profile_files)
        except (OSError, ValueError, psutil.Error) as exc:
            action = SweepAction.REFUSED
            detail = str(exc)
        findings.append(SweepFinding(folder, action, size, detail, session, age, profile_files))
    return findings
