"""Replay builders for the catalog_src in-process cases: the status route on scripted doubles.

Each builder makes the source-control router over a minimal server, replaces the route's git
runner or node command client with a double, and calls the status handler. The doubles answer
through the module-level collaborators below, which a case captures, so the call log holds every
git command and node command the handler made, with the values a native port must send:

- ``git_run`` answers each git command with the case's next scripted reply (``ok``, ``failed``
  with an exit code or with none for git that cannot start, or ``timeout``), turned into the
  runner's own result types, so the route's real conversion to ``TimeoutExpired`` and ``OSError``
  runs;
- ``node_connected``, ``node_send``, ``checkout_root`` and ``remote_rows`` answer the remote
  machine path: channel availability, the ``checkout.status`` command (its reply, or a
  ``NodeCommandError`` with the scripted code), the node's checkout root and its worktree and
  clone rows.

Every builder clears the route's process-global cache first, so no case answers from another's.
"""

from __future__ import annotations

from collections.abc import Callable, Iterator, Mapping, Sequence
from contextlib import ExitStack, contextmanager
from dataclasses import dataclass, field
from types import SimpleNamespace
from typing import TYPE_CHECKING, Any, cast
from unittest import mock

from fastapi import APIRouter
from fastapi.routing import APIRoute

from gobby.hub.node_client import NodeCommandError
from gobby.servers.routes import source_control, source_control_git
from gobby.utils.daemon_git import GitFailed, GitOk, GitResult, GitTimeout

if TYPE_CHECKING:
    from gobby.servers.http import HTTPServer

REPO_PATH = "/synthetic/repo"
STATUS_PATH = "/api/source-control/status"

_GIT_REPLIES: list[dict[str, Any]] = []
_NODE: dict[str, Any] = {}


class ScriptExhausted(AssertionError):
    """The handler made a call the case scripted no answer for."""


def git_run(args: list[str], *, cwd: str, timeout: float) -> dict[str, Any]:
    """The case's next scripted git reply for one git command."""
    if not _GIT_REPLIES:
        raise ScriptExhausted(f"no scripted git reply is left for {args}")
    return _GIT_REPLIES.pop(0)


def node_connected(machine_id: str) -> bool:
    """Whether the scripted node channel reports the machine connected."""
    return bool(_NODE.get("connected"))


def node_send(
    machine_id: str, command: str, payload: dict[str, Any], *, timeout_ms: int
) -> dict[str, Any]:
    """The scripted node reply, or the scripted ``NodeCommandError``."""
    outcome: Mapping[str, Any] = _NODE.get("send") or {}
    error = outcome.get("error")
    if isinstance(error, Mapping):
        raise NodeCommandError(str(error["code"]), str(error["message"]), error.get("stage"))
    if "reply" not in outcome:
        raise ScriptExhausted(f"no scripted node reply for {command}")
    return dict(outcome["reply"])


def checkout_root(machine_id: str, project_id: str) -> str | None:
    """The scripted root of the node's checkout of the project, or None."""
    root = _NODE.get("root")
    return None if root is None else str(root)


def remote_rows(kind: str, machine_id: str, project_id: str | None) -> list[dict[str, Any]]:
    """The scripted rows of one kind (``worktree`` or ``clone``) on the node."""
    rows: Mapping[str, Any] = _NODE.get("rows") or {}
    return [dict(row) for row in rows.get(kind, [])]


def _git_result(argv: tuple[str, ...], reply: Mapping[str, Any]) -> GitResult:
    status = reply.get("status")
    stdout = str(reply.get("stdout", ""))
    stderr = str(reply.get("stderr", ""))
    if status == "ok":
        return GitOk(status="ok", argv=argv, stdout=stdout, stderr=stderr)
    if status == "timeout":
        return GitTimeout(status="timeout", argv=argv, timeout=float(reply["timeout"]))
    if status == "failed":
        code = reply.get("returncode")
        returncode = None if code is None else int(code)
        return GitFailed(
            status="failed", argv=argv, returncode=returncode, stdout=stdout, stderr=stderr
        )
    raise ValueError(f"unknown scripted git status {status!r}")


class _ScriptedGit:
    """The route's git runner, answering from ``git_run``."""

    async def run(
        self, args: Sequence[str], *, cwd: str, timeout: float = 10.0, **_: Any
    ) -> GitResult:
        argv = ("git", *args)
        return _git_result(argv, git_run(list(args), cwd=str(cwd), timeout=timeout))


class _NodeClient:
    """The node command client, answering from ``node_connected`` and ``node_send``."""

    async def is_connected(self, machine_id: str) -> bool:
        return node_connected(machine_id)

    async def send(
        self, machine_id: str, command: str, payload: dict[str, Any], timeout_ms: int = 30000
    ) -> dict[str, Any]:
        return node_send(machine_id, command, payload, timeout_ms=timeout_ms)


class _Checkouts:
    """The checkout manager, answering ``get`` from ``checkout_root``."""

    def __init__(self, db: object) -> None:
        self.db = db

    def get(self, machine_id: str, project_id: str) -> SimpleNamespace | None:
        root = checkout_root(machine_id, project_id)
        return None if root is None else SimpleNamespace(root_path=root)


def _list_remote(
    db: object, kind: str, machine_id: str, *, project_id: str | None = None
) -> list[dict[str, Any]]:
    return remote_rows(kind, machine_id, project_id)


@dataclass
class _Services:
    worktree_storage: None = None
    clone_storage: None = None


@dataclass
class _Server:
    services: _Services = field(default_factory=_Services)
    session_manager: None = None

    async def run_db(self, function: Callable[..., Any], *args: Any, **kwargs: Any) -> Any:
        return function(*args, **kwargs)


def _clear_cache() -> None:
    with source_control_git._cache_lock:
        source_control_git._cache.clear()


@contextmanager
def _doubles(*, remote: bool) -> Iterator[Callable[..., Any]]:
    """The status handler with every collaborator outside the route replaced by its double."""
    _clear_cache()
    with ExitStack() as stack:
        patch = stack.enter_context
        patch(mock.patch.object(source_control_git, "daemon_git", _ScriptedGit()))
        patch(mock.patch.object(source_control, "machine_refusal", lambda machine_id: None))
        patch(mock.patch.object(source_control, "is_local_machine", lambda machine_id: not remote))
        patch(mock.patch.object(source_control, "_resolve_project", lambda *_: REPO_PATH))
        patch(mock.patch.object(source_control, "node_command_client", _NodeClient))
        patch(mock.patch.object(source_control, "LocalProjectCheckoutManager", _Checkouts))
        patch(mock.patch.object(source_control, "list_remote", _list_remote))
        patch(
            mock.patch.object(
                source_control, "_get_project_manager", lambda server: SimpleNamespace(db=None)
            )
        )
        router: APIRouter = source_control.create_source_control_router(
            cast("HTTPServer", _Server())
        )
        endpoint = next(
            route.endpoint
            for route in router.routes
            if isinstance(route, APIRoute) and route.path == STATUS_PATH
        )
        try:
            yield endpoint
        finally:
            _clear_cache()


def _script(
    *, git: Sequence[Mapping[str, Any]] = (), node: Mapping[str, Any] | None = None
) -> None:
    _GIT_REPLIES[:] = [dict(reply) for reply in git]
    _NODE.clear()
    _NODE.update(dict(node or {}))


async def status_local(git: list[dict[str, Any]], project_id: str) -> dict[str, Any]:
    """One local status call whose git commands answer the scripted replies."""
    _script(git=git)
    with _doubles(remote=False) as endpoint:
        answer: dict[str, Any] = await endpoint(project_id=project_id, machine_id=None)
    return answer


async def status_remote(node: dict[str, Any], machine_id: str, project_id: str) -> dict[str, Any]:
    """One status call for a node's checkout, answered by the scripted node."""
    _script(node=node)
    with _doubles(remote=True) as endpoint:
        answer: dict[str, Any] = await endpoint(project_id=project_id, machine_id=machine_id)
    return answer


async def status_debounced(git: list[dict[str, Any]], project_id: str) -> dict[str, Any]:
    """Two local status calls inside the status window, the git state changed between them.

    ``unused_git_replies`` counts the scripted replies no git command asked for.
    """
    _script(git=git)
    with _doubles(remote=False) as endpoint:
        first = await endpoint(project_id=project_id, machine_id=None)
        second = await endpoint(project_id=project_id, machine_id=None)
    return {"first": first, "second": second, "unused_git_replies": len(_GIT_REPLIES)}


def status_targets() -> dict[str, Callable[..., Any]]:
    """The family's replay builders, keyed by the target names its cases use."""
    return {
        "status_local": status_local,
        "status_remote": status_remote,
        "status_debounced": status_debounced,
    }
