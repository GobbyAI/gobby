"""Capture listeners of the v3 recorder: every listener opens before the request, drains after it.

``pg_notify_capture`` LISTENs on the run database; ``ws_publish_capture`` subscribes a WebSocket
client to the declared event types. Both drain once the stream has been quiet for the capture
quiet period, or at the cap. A ``files_home_write`` capture snapshots one root under the run
home: ``files`` by default, or ``backups``, where ``backup_tasks`` writes
``<project-uuid>/tasks.jsonl``; a backup capture keeps path and presence only, and each path must
hold the case's project id. The ``runtime`` root holds the files the daemon writes for managed
executions, such as ``grant.json``; it is captured as path and presence, never content, with each
minted execution id in a path replaced by an ordinal token.
"""

from __future__ import annotations

import hashlib
import json
import re
import subprocess
import threading
import time
from collections.abc import Iterator, Mapping, Sequence
from contextlib import contextmanager
from pathlib import Path
from typing import TYPE_CHECKING, Any

import psycopg
from psycopg import sql
from websockets.exceptions import ConnectionClosed
from websockets.sync.client import ClientConnection, connect

from tests.contracts.corpus_v3 import HOME_CAPTURE_ROOTS
from tests.contracts.recorder_v3_delta import files_captures
from tests.contracts.recorder_v3_support import (
    CAPTURE_CAP_SECONDS,
    CAPTURE_QUIET_SECONDS,
    RecorderError,
)

if TYPE_CHECKING:
    from tests.contracts.recorder_v3 import RunDatabase

# The loader's root list is the one definition; unpacking fails loudly when it changes.
FILES_ROOT, BACKUP_ROOT, RUNTIME_ROOT = HOME_CAPTURE_ROOTS
HOME_ROOTS = frozenset(HOME_CAPTURE_ROOTS)
_UUID_SEGMENT = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
_SEGMENT_MASK = "@uuid@"


def home_files_root(home: Path, match: Mapping[str, Any]) -> Path:
    """The directory a ``files_home_write`` capture snapshots; it must lie under the run home.

    A missing root is allowed and snapshots as empty, since the daemon creates it on its first
    write. A root that is a symbolic link or not a directory is refused, never followed.
    """
    root: str = match.get("root", FILES_ROOT)
    if root not in HOME_ROOTS:
        raise RecorderError(f"a files_home_write capture names an unknown root {root!r}")
    named = home / root
    target = named.resolve()
    if not target.is_relative_to(home.resolve()):
        raise RecorderError(f"the {root} capture root lies outside the run home")
    if named.is_symlink() or (named.exists() and not named.is_dir()):
        raise RecorderError(f"the {root} capture root is not a directory of its own")
    return target


def home_captures(delta: Mapping[str, list[str]], match: Mapping[str, Any]) -> list[dict[str, Any]]:
    """The captures of one ``files_home_write`` effect, from the delta of its root.

    A ``files`` or ``backups`` root keeps each changed path with its change. The ``runtime`` root
    holds files with minted material, so each changed path is kept with its presence only, and
    each path segment that is a whole UUID (the daemon mints a managed execution's directory name)
    becomes ``@uuid:N@``. Captures sort by masked path, presence, then raw path. N numbers the
    minted ids by first appearance in that order.
    """
    if match.get("root", FILES_ROOT) != RUNTIME_ROOT:
        return files_captures(delta)
    removed = set(delta["removed"])
    changed = sorted(
        ((path, path not in removed) for path in {p for paths in delta.values() for p in paths}),
        key=lambda item: (_masked(item[0]), item[1], item[0]),
    )
    ordinals: dict[str, int] = {}

    def canonical(path: str) -> str:
        segments = path.split("/")
        for index, segment in enumerate(segments):
            if _UUID_SEGMENT.fullmatch(segment):
                number = ordinals.setdefault(segment, len(ordinals) + 1)
                segments[index] = f"@uuid:{number}@"
        return "/".join(segments)

    return [{"path": canonical(path), "present": present} for path, present in changed]


def _masked(path: str) -> str:
    segments = path.split("/")
    return "/".join(_SEGMENT_MASK if _UUID_SEGMENT.fullmatch(s) else s for s in segments)


def check_home_captures(
    items: Sequence[Mapping[str, Any]], match: Mapping[str, Any], *, project_id: str | None
) -> int:
    """Refuse a backup capture whose path does not start with the case's project id.

    Returns how many capture paths were checked against the project: none for a ``files`` root.
    """
    if match.get("root", FILES_ROOT) != BACKUP_ROOT:
        return 0
    for item in items:
        if not project_id or str(item["path"]).split("/", 1)[0] != project_id:
            raise RecorderError("a backup capture path does not hold the case project id")
    return len(items)


class _Drainer:
    """Collects items from a background reader until the stream has been quiet for a while."""

    def __init__(self) -> None:
        self.items: list[Any] = []
        self._lock = threading.Lock()
        self._last = time.monotonic()

    def add(self, item: Any) -> None:
        with self._lock:
            self.items.append(item)
            self._last = time.monotonic()

    def touch(self) -> None:
        """Restart the quiet period: a drain begins only after the request has returned."""
        with self._lock:
            self._last = time.monotonic()

    def settled(self, started: float) -> bool:
        now = time.monotonic()
        with self._lock:
            quiet = now - self._last >= CAPTURE_QUIET_SECONDS
        return quiet or now - started >= CAPTURE_CAP_SECONDS

    def snapshot(self) -> list[Any]:
        with self._lock:
            return list(self.items)


class PgNotifyCapture:
    """LISTEN on the run database before the request, so every notification is captured."""

    def __init__(self, run: RunDatabase, channels: Sequence[str]) -> None:
        self._run = run
        self._channels = list(channels)
        self._connection: psycopg.Connection[Any] | None = None
        self._drainer = _Drainer()
        self._stop = threading.Event()
        self._thread: threading.Thread | None = None

    def __enter__(self) -> PgNotifyCapture:
        self._connection = psycopg.connect(self._run.url, autocommit=True)
        for channel in self._channels:
            self._connection.execute(sql.SQL("LISTEN {}").format(sql.Identifier(channel)))
        self._thread = threading.Thread(target=self._read, daemon=True)
        self._thread.start()
        return self

    def _read(self) -> None:
        assert self._connection is not None
        while not self._stop.is_set():
            for notice in self._connection.notifies(timeout=0.1, stop_after=1):
                self._drainer.add({"channel": notice.channel, "payload": notice.payload})

    def drain(self) -> list[dict[str, Any]]:
        self._drainer.touch()
        started = time.monotonic()
        while not self._drainer.settled(started):
            time.sleep(0.05)
        return list(self._drainer.snapshot())

    def __exit__(self, *exc: object) -> None:
        self._stop.set()
        if self._thread is not None:
            self._thread.join(timeout=5)
        if self._connection is not None:
            self._connection.close()


@contextmanager
def pg_notify_capture(run: RunDatabase, channels: Sequence[str]) -> Iterator[PgNotifyCapture]:
    capture = PgNotifyCapture(run, channels)
    with capture:
        yield capture


def _decode_frame(frame: Any) -> Any:
    """Decode one text frame as JSON; a frame that is not JSON decodes to None and is skipped."""
    try:
        return json.loads(frame)
    except ValueError:
        return None


class WsPublishCapture:
    """A WS client connected before the request; keeps the frames whose type is declared."""

    def __init__(self, url: str, types: Sequence[str], *, headers: Mapping[str, str] | None = None):
        self._url = url
        self._types = frozenset(types)
        self._headers = dict(headers or {})
        self._drainer = _Drainer()
        self._socket: ClientConnection | None = None
        self._thread: threading.Thread | None = None

    def __enter__(self) -> WsPublishCapture:
        # No frame size limit: an event that echoes a large-body case's text exceeds the client's
        # default of 1 MiB, and a capped client would close and drop it.
        self._socket = connect(
            self._url, additional_headers=self._headers, proxy=None, max_size=None
        )
        try:
            self._subscribe()
        except BaseException:
            # __exit__ does not run when __enter__ raises, so the socket is closed here.
            self._socket.close()
            raise
        self._thread = threading.Thread(target=self._read, daemon=True)
        self._thread.start()
        return self

    def _subscribe(self) -> None:
        """Subscribe to the declared types, then wait for the daemon's acknowledgement.

        The daemon delivers an event type only to a connection that subscribed to it (the
        broadcast filter), so the capture must subscribe before the request. Frames that arrive
        before the acknowledgement are kept when their type is declared.
        """
        assert self._socket is not None
        self._socket.send(json.dumps({"type": "subscribe", "events": sorted(self._types)}))
        deadline = time.monotonic() + CAPTURE_CAP_SECONDS
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise RecorderError("the daemon did not acknowledge the ws_publish subscription")
            try:
                frame = self._socket.recv(timeout=remaining)
            except TimeoutError as error:
                raise RecorderError(
                    "the daemon did not acknowledge the ws_publish subscription"
                ) from error
            decoded = _decode_frame(frame)
            if not isinstance(decoded, dict):
                continue
            if decoded.get("type") == "subscribe_success":
                return
            if decoded.get("type") == "error":
                raise RecorderError(f"the daemon rejected the ws_publish subscription: {decoded}")
            self._keep(decoded)

    def _keep(self, decoded: dict[str, Any]) -> None:
        if decoded.get("type") in self._types:
            self._drainer.add(decoded)

    def _read(self) -> None:
        assert self._socket is not None
        try:
            while True:
                decoded = _decode_frame(self._socket.recv())
                if isinstance(decoded, dict):
                    self._keep(decoded)
        except ConnectionClosed:
            return

    def drain(self) -> list[dict[str, Any]]:
        self._drainer.touch()
        started = time.monotonic()
        while not self._drainer.settled(started):
            time.sleep(0.05)
        return list(self._drainer.snapshot())

    def __exit__(self, *exc: object) -> None:
        if self._socket is not None:
            self._socket.close()
        if self._thread is not None:
            self._thread.join(timeout=5)


@contextmanager
def ws_publish_capture(
    url: str, types: Sequence[str], *, headers: Mapping[str, str] | None = None
) -> Iterator[WsPublishCapture]:
    capture = WsPublishCapture(url, types, headers=headers)
    with capture:
        yield capture


GIT_SYSTEM_PATH = "/usr/bin:/bin:/usr/sbin:/sbin"

# The in-progress operation markers a git state reports when present in a repository's git dir.
GIT_MARKERS = (
    "CHERRY_PICK_HEAD",
    "MERGE_HEAD",
    "ORIG_HEAD",
    "REVERT_HEAD",
    "rebase-apply",
    "rebase-merge",
)


def git_state(repo: Path, *, run_root: Path, paths: Sequence[str] = ()) -> dict[str, Any]:
    """One repository's git state, for a ``git_delta`` capture before and after a request.

    The keys are ``head`` (``{ref, sha}``, ``ref`` null when detached), ``refs`` (every ref name to
    its SHA, stash included), ``status`` (porcelain v1 lines, untracked files listed one by one),
    ``unmerged`` (``ls-files -u`` lines), ``markers`` (the ``GIT_MARKERS`` present, sorted),
    ``worktrees`` (linked worktrees as ``{path, branch}``, paths relative to the run root) and
    ``files`` (each named path to the sha256 of its bytes, null when absent).

    The snapshot takes no optional git locks, so reading a state never rewrites the index.
    """
    head_ref = _git_lines(repo, "symbolic-ref", "-q", "HEAD", run_root=run_root, strict=False)
    head_sha = _git_lines(
        repo, "rev-parse", "-q", "--verify", "HEAD", run_root=run_root, strict=False
    )
    listed = _git_lines(
        repo, "for-each-ref", "--format=%(refname) %(objectname)", run_root=run_root
    )
    git_dir = Path(_git_lines(repo, "rev-parse", "--absolute-git-dir", run_root=run_root)[0])
    status = _git_lines(
        repo, "status", "--porcelain=v1", "--untracked-files=all", run_root=run_root
    )
    files: dict[str, str | None] = {}
    for relative in paths:
        target = repo / relative
        found = target.is_file()
        files[relative] = hashlib.sha256(target.read_bytes()).hexdigest() if found else None
    refs: dict[str, str] = {}
    for line in listed:
        name, _, sha = line.partition(" ")
        refs[name] = sha
    return {
        "head": {
            "ref": head_ref[0] if head_ref else None,
            "sha": head_sha[0] if head_sha else None,
        },
        "refs": refs,
        "status": status,
        "unmerged": _git_lines(repo, "ls-files", "-u", run_root=run_root),
        "markers": sorted(marker for marker in GIT_MARKERS if (git_dir / marker).exists()),
        "worktrees": _linked_worktrees(repo, run_root=run_root),
        "files": files,
    }


def _git_lines(repo: Path, *args: str, run_root: Path, strict: bool = True) -> list[str]:
    """The non-empty stdout lines of one git command, unstripped, run with no user config."""
    env = {
        "PATH": GIT_SYSTEM_PATH,
        "HOME": str(run_root),
        "LANG": "C",
        "GIT_CONFIG_GLOBAL": "/dev/null",
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_TERMINAL_PROMPT": "0",
        "GIT_OPTIONAL_LOCKS": "0",
    }
    result = subprocess.run(
        ["git", *args], cwd=repo, env=env, capture_output=True, text=True, timeout=60, check=False
    )
    if result.returncode != 0:
        if not strict:
            return []
        raise RecorderError(f"git {args[0]} failed in {repo.name}: {result.stderr.strip()}")
    return [line for line in result.stdout.splitlines() if line]


def _linked_worktrees(repo: Path, *, run_root: Path) -> list[dict[str, Any]]:
    """The repository's linked worktrees, the main one left out, paths relative to the run root."""
    blocks: list[dict[str, str]] = []
    for line in _git_lines(repo, "worktree", "list", "--porcelain", run_root=run_root):
        key, _, value = line.partition(" ")
        if key == "worktree":
            blocks.append({"path": value})
        elif blocks:
            blocks[-1][key] = value
    root = run_root.resolve()
    linked: list[dict[str, Any]] = []
    for block in blocks[1:]:
        path = Path(block["path"]).resolve()
        shown = str(path.relative_to(root)) if path.is_relative_to(root) else str(path)
        linked.append({"path": shown, "branch": block.get("branch")})
    return linked


def git_state_delta(before: Mapping[str, Any], after: Mapping[str, Any]) -> dict[str, Any]:
    """What changed between two git states: empty when nothing did.

    ``refs`` changes are ``{added, removed, changed}`` (``changed`` maps a ref to
    ``{before, after}``), each present only when non-empty; any other changed key maps to
    ``{before, after}``.
    """
    delta: dict[str, Any] = {}
    for key in sorted(set(before) | set(after)):
        old, new = before.get(key), after.get(key)
        if old == new:
            continue
        if key == "refs" and isinstance(old, Mapping) and isinstance(new, Mapping):
            parts = {
                "added": {ref: new[ref] for ref in new if ref not in old},
                "removed": {ref: old[ref] for ref in old if ref not in new},
                "changed": {
                    ref: {"before": old[ref], "after": new[ref]}
                    for ref in old
                    if ref in new and old[ref] != new[ref]
                },
            }
            delta[key] = {part: found for part, found in parts.items() if found}
        else:
            delta[key] = {"before": old, "after": new}
    return delta
