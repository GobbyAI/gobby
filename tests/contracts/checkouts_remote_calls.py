"""Runners for the remote checkout vector family: wrapped tools, checkout status and reads.

A tool case builds the worktree and clone tool registries over the case database, wraps
them as the hub wraps them (``route_node_workspace_tools``) and calls one tool with the
case's ``args`` as a bound caller: the seeded user who owns both machines, ``caller:
"foreign"`` for a user who owns neither, or ``caller: "unbound"`` for hub-internal work. A
status case asks ``_node_status`` for a node checkout's git state through a minimal server,
after connecting the node or priming the status cache (stamped by the replay's frozen cache
clock) as the case says. A read case
binds a node-origin delivery and sends its ``reads`` through ``checkout.read``: a ``files``
read asks ``path_facts`` from a worker thread, a ``git`` read runs ``run_git_async`` on the
daemon loop. Each read's answer is kept in order; the last raised error is the case's error.
"""

from __future__ import annotations

import asyncio
import subprocess
from collections.abc import Mapping
from dataclasses import dataclass
from types import SimpleNamespace
from typing import TYPE_CHECKING, Any, cast

from gobby.hooks import checkout_reads
from gobby.hub.caller_scope import bind_caller, reset_caller
from gobby.hub.remote_workspaces import route_node_workspace_tools
from gobby.mcp_proxy.tools.clones import create_clones_registry
from gobby.mcp_proxy.tools.internal import InternalToolRegistry
from gobby.mcp_proxy.tools.worktrees import create_worktrees_registry
from gobby.servers.routes import source_control, source_control_git
from gobby.storage.clones import LocalCloneManager
from gobby.storage.worktrees import LocalWorktreeManager
from tests.contracts.agents_launch_cases import REMOTE_CHECKOUT
from tests.contracts.agents_launch_remote import FOREIGN_USER_ID
from tests.contracts.checkouts_remote_world import Workspaces
from tests.contracts.node_double import NodeDouble
from tests.fixtures.postgres import TEST_USER_ID

if TYPE_CHECKING:
    from gobby.servers.http import HTTPServer


@dataclass
class CallWorld:
    """One case's seeded workspaces, node double and the status cache's frozen time."""

    workspaces: Workspaces
    node: NodeDouble
    cache_time: float


def script_node(node: NodeDouble, script: Mapping[str, Any] | None) -> None:
    """Queue the case's scripted node answers: ``results`` in order, one ``result``, or a code."""
    if not script:
        return
    command = str(script["command"])
    if "code" in script:
        node.script(command, code=str(script["code"]), stage=script.get("stage"))
        return
    for result in script.get("results", [script.get("result", {})]):
        node.script(command, result)


class _UnreachedGit:
    """The hub's git manager for its own checkout; any use beyond ``repo_path`` is a failure.

    The hub hands its registries a git manager, so a tool body runs past its git-context
    guard as it does in the hub; no case may go on to run git.
    """

    def __init__(self, repo_path: str) -> None:
        self.repo_path = repo_path

    def __getattr__(self, name: str) -> Any:
        raise AssertionError(f"a case used the hub's git manager: {name}")


def _registries(world: CallWorld) -> dict[str, InternalToolRegistry]:
    db = world.workspaces.db
    project_id = world.workspaces.seeded.project_id
    git = cast(Any, _UnreachedGit(world.workspaces.seeded.checkout))
    worktrees = create_worktrees_registry(
        worktree_storage=LocalWorktreeManager(db), git_manager=git, project_id=project_id
    )
    route_node_workspace_tools(worktrees, kind="worktree", db=db)
    clones = create_clones_registry(
        clone_storage=LocalCloneManager(db), git_manager=git, project_id=project_id
    )
    route_node_workspace_tools(clones, kind="clone", db=db)
    return {"worktree": worktrees, "clone": clones}


async def run_tool(world: CallWorld, case_input: Mapping[str, Any]) -> Any:
    """Call one wrapped worktree or clone tool as the case's caller."""
    tool = str(case_input["tool"])
    registry = _registries(world)["clone" if "clone" in tool else "worktree"]
    args = world.workspaces.resolve(dict(case_input.get("args", {})))
    script_node(world.node, case_input.get("script"))
    token = None
    caller = case_input.get("caller", "owner")
    if caller == "owner":
        token = bind_caller(TEST_USER_ID, world.workspaces.db)
    elif caller == "foreign":
        foreign = world.workspaces.seeded.alias(FOREIGN_USER_ID, "foreign-user")
        token = bind_caller(foreign, world.workspaces.db)
    try:
        return await registry.call(tool, args)
    finally:
        reset_caller(token)


async def _run_db(function: Any, *args: Any, **kwargs: Any) -> Any:
    return function(*args, **kwargs)


async def run_status(world: CallWorld, case_input: Mapping[str, Any]) -> Any:
    """Read a node checkout's status through ``_node_status``."""
    machine_id = str(world.workspaces.resolve(case_input.get("machine", "@remote-machine@")))
    project_id = world.workspaces.seeded.project_id
    if case_input.get("connected", True):
        world.node.connect(machine_id)
    cached = case_input.get("cached")
    if cached is not None:
        # Primed in the store itself, so the seam that writes it stays unreached.
        key = f"remote-status:{machine_id}:{project_id}"
        source_control_git._cache[key] = (world.cache_time, dict(cached))
    script_node(world.node, case_input.get("script"))
    server = SimpleNamespace(
        session_manager=SimpleNamespace(db=world.workspaces.db), run_db=_run_db
    )
    return await source_control._node_status(cast("HTTPServer", server), machine_id, project_id)


def _fact(fact: checkout_reads.PathFact) -> dict[str, Any]:
    return {
        "path": fact.path,
        "kind": fact.kind,
        "truncated": fact.truncated,
        "data": None if fact.data is None else fact.data.decode("utf-8"),
    }


def _completed(result: subprocess.CompletedProcess[bytes]) -> dict[str, Any]:
    return {
        "args": list(result.args),
        "returncode": result.returncode,
        "stdout": result.stdout.decode("utf-8"),
        "stderr": result.stderr.decode("utf-8"),
    }


async def _one_read(read: Mapping[str, Any], cwd: str) -> dict[str, Any]:
    if read["kind"] == "files":
        facts = await asyncio.to_thread(
            checkout_reads.path_facts, list(read["paths"]), read_limit=read.get("read_limit")
        )
        return {"root": facts.root, "files": [_fact(fact) for fact in facts.files]}
    result = await checkout_reads.run_git_async(
        list(read["args"]), cwd=cwd, timeout=float(read.get("timeout", 5.0))
    )
    return _completed(result)


async def run_read(world: CallWorld, case_input: Mapping[str, Any]) -> dict[str, Any]:
    """Send the case's reads through one node-origin delivery.

    Answers ``reads`` (each read's answer or its unavailable code, in order), ``latched`` (the
    delivery's latch after the last read) and ``error`` (the last unavailable read's type and
    message, or ``None``).
    """
    machine_id = str(world.workspaces.resolve(case_input.get("machine", "@remote-machine@")))
    script_node(world.node, case_input.get("script"))
    reads = [dict(read) for read in case_input.get("reads", [])]
    if "args" in case_input:
        reads.append({"kind": "git", "args": list(case_input["args"])})
    answers: list[dict[str, Any]] = []
    error: dict[str, str] | None = None
    loop = asyncio.get_running_loop()
    with checkout_reads.delivery_scope(machine_id, loop, REMOTE_CHECKOUT):
        delivery = checkout_reads._DELIVERY.get()
        assert delivery is not None, "a remote machine binds a node-origin delivery"
        if case_input.get("latched"):
            delivery.latched = str(case_input["latched"])
        for read in reads:
            try:
                answers.append({"answer": await _one_read(read, REMOTE_CHECKOUT)})
            except checkout_reads.CheckoutReadUnavailable as unavailable:
                error = {"type": type(unavailable).__name__, "message": str(unavailable)}
                answers.append({"unavailable": unavailable.code})
        latched = delivery.latched
    return {"reads": answers, "latched": latched, "error": error}
