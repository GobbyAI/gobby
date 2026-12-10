"""Record the Python checkout oracle using the isolated contract harness.

Run from the checkout root with the isolated test-hub URL and GOBBY_TEST_PROTECT=1:
    uv run --no-sync python -m scripts.port.record_ag4_checkouts
"""

from __future__ import annotations

import asyncio
import hashlib
import json
import os
import re
import secrets
import subprocess
from collections.abc import Iterator, Mapping
from contextlib import contextmanager
from dataclasses import dataclass, field
from pathlib import Path
from types import SimpleNamespace
from typing import Any, cast
from unittest import mock
from uuid import uuid4

import httpx
from fastapi import FastAPI
from fastapi.routing import APIRoute

from gobby.agents import cargo_target
from gobby.clones import git as clone_git
from gobby.clones.git import CloneGitManager
from gobby.mcp_proxy.manager import MCPClientManager
from gobby.mcp_proxy.services.tool_proxy import ToolProxyService
from gobby.mcp_proxy.tools.clones import create_clones_registry
from gobby.mcp_proxy.tools.internal import InternalRegistryManager, InternalToolRegistry
from gobby.mcp_proxy.tools.worktrees import create_worktrees_registry
from gobby.servers.auth_service import AuthService
from gobby.servers.http import HTTPServer
from gobby.servers.middleware.auth import AuthMiddleware
from gobby.servers.routes.source_control import _validate_git_ref
from gobby.servers.routes.source_control_worktrees import create_source_control_worktrees_router
from gobby.storage.agents import LocalAgentRunManager
from gobby.storage.auth import AuthStore
from gobby.storage.clones import LocalCloneManager
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.sessions import SessionManager
from gobby.storage.tasks import LocalTaskManager
from gobby.storage.worktrees import LocalWorktreeManager
from gobby.utils.break_glass import (
    BREAK_GLASS_HEADER,
    break_glass_path,
    ensure_break_glass_credential,
)
from gobby.utils.local_token import SESSION_TOKEN_KIND, AgentApiTokenClaims, issue_agent_api_token
from gobby.utils.session_context import session_context_for_test
from gobby.worktrees import creation
from gobby.worktrees.executor import run_worktree_delete
from gobby.worktrees.git import WorktreeGitManager
from tests.contracts import agents_launch_recorder as capture
from tests.contracts.agents_launch_cases import LOCAL_MACHINE_ID, Seeded, seed_case
from tests.contracts.checkouts_remote_corpus import CORPUS_DIR, load_corpus, write_document
from tests.contracts.checkouts_remote_world import Workspaces
from tests.contracts.node_double import NodeDouble
from tests.contracts.recorder_v3_captures import git_state, git_state_delta
from tests.contracts.vector_clock import frozen_clock
from tests.fixtures.agent_sessions import AgentSessions
from tests.fixtures.postgres import TEST_USER_ID

OUTPUT = capture.REPO_ROOT / "tests/fixtures/port/ag4-checkouts"
WIRE_TIMESTAMP = re.compile(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d+)?(?:Z|[+-]\d\d:\d\d)")
TEST_HUB = "postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test"
GIT_DATE = "2026-01-02T03:04:05+00:00"
HTTP_PREFIX = "/api/source-control"
CALLERS = ("api_key", "break_glass", "ordinary_cookie", "managed_cookie", "agent_token", "missing")
WORKTREE = "@worktree@"
CLONE = "@clone@"
PROJECT = "@project@"
TASK = "@task:checkout@"
REFUSED = "00000000-0000-4000-8000-000000000000"


@dataclass(frozen=True)
class Vector:
    identity: str
    arguments: dict[str, Any] = field(default_factory=dict)
    caller: str | None = None
    variant: str = "default"


@contextmanager
def isolated_git(root: Path) -> Iterator[None]:
    """Confine Git protocols and every managed path before any checkout operation."""
    env = {
        "PATH": os.defpath,
        "LC_ALL": "C",
        "HOME": str(root / "home"),
        "GOBBY_HOME": str(root / "gobby"),
        "XDG_CONFIG_HOME": str(root / "config"),
        "XDG_CACHE_HOME": str(root / "cache"),
        "TMPDIR": str(root),
        "DATABASE_URL": TEST_HUB,
        "GOBBY_TEST_PROTECT": "1",
        "GIT_ALLOW_PROTOCOL": "file",
        "GIT_CONFIG_GLOBAL": os.devnull,
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_TERMINAL_PROMPT": "0",
        "GIT_AUTHOR_NAME": "Synthetic Checkout",
        "GIT_AUTHOR_EMAIL": "checkout@example.test",
        "GIT_AUTHOR_DATE": GIT_DATE,
        "GIT_COMMITTER_NAME": "Synthetic Checkout",
        "GIT_COMMITTER_EMAIL": "checkout@example.test",
        "GIT_COMMITTER_DATE": GIT_DATE,
    }
    with (
        mock.patch.dict(os.environ, env, clear=True),
        mock.patch.object(creation, "WORKTREES_ROOT", root / "gobby/worktrees"),
        mock.patch.object(clone_git, "CLONES_ROOT", root / "gobby/clones"),
        mock.patch.object(cargo_target, "agent_build_root", return_value=root / "cargo"),
        mock.patch("gobby.code_index.gcode_gateway.GcodeGateway.pin_project", new=mock.AsyncMock()),
    ):
        yield


def git(repo: Path, *args: str) -> str:
    return subprocess.run(
        ["git", "-C", str(repo), *args],
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        check=True,
        timeout=30,
    ).stdout.strip()


def init_git(repo: Path, bare: Path, *, track_sync_file: bool) -> None:
    git(repo, "init", "--initial-branch=main")
    git(repo, "init", "--bare", "--initial-branch=main", str(bare))
    (repo / ".git/info/exclude").write_text(".gobby/\n", encoding="utf-8")
    (repo / "tracked.txt").write_bytes(b"synthetic checkout\n")
    git(repo, "add", "tracked.txt")
    if track_sync_file:
        sync_file = repo / ".gobby/synthetic-sync.txt"
        sync_file.parent.mkdir(exist_ok=True)
        sync_file.write_bytes(b"synthetic sync file\n")
        git(repo, "add", "--force", sync_file.relative_to(repo).as_posix())
    git(repo, "commit", "-m", "Synthetic base")
    git(repo, "remote", "add", "origin", bare.as_uri())
    git(repo, "push", "--set-upstream", "origin", "main")


def registries(db: HubDatabase, seeded: Seeded) -> dict[str, InternalToolRegistry]:
    return {
        "worktree": create_worktrees_registry(
            LocalWorktreeManager(db),
            WorktreeGitManager(seeded.checkout),
            seeded.project_id,
            session_manager=SessionManager(db),
            task_manager=LocalTaskManager(db),
        ),
        "clone": create_clones_registry(
            LocalCloneManager(db),
            CloneGitManager(seeded.checkout),
            seeded.project_id,
            task_manager=LocalTaskManager(db),
        ),
    }


async def run_db(function: Any, *args: Any, **kwargs: Any) -> Any:
    return await asyncio.to_thread(function, *args, **kwargs)


def http_app(
    db: HubDatabase,
    seeded: Seeded,
    root: Path,
    now: int,
) -> tuple[FastAPI, dict[str, dict[str, str]]]:
    """Use production Python auth and routes without starting a listening daemon."""
    ensure_break_glass_credential(root / "gobby")
    credential_file = break_glass_path(root / "gobby")
    auth = AuthService(
        lambda: db,
        local_machine_id=LOCAL_MACHINE_ID,
        break_glass_file=credential_file,
        bootstrap_file=root / "gobby/bootstrap.yaml",
    )
    front_door_proof = secrets.token_urlsafe(32)
    auth.bind_runtime(
        grant_service=None,
        local_machine_id=LOCAL_MACHINE_ID,
        clock=lambda: now,
        front_door_secret=front_door_proof,
    )
    # This is the identity the Python worker receives from a verified API-key caller.
    api_key = {
        "X-Gobby-Front-Door": front_door_proof,
        "X-Gobby-User-Id": TEST_USER_ID,
        "X-Gobby-Machine-Id": LOCAL_MACHINE_ID,
        "X-Gobby-Key-Id": str(uuid4()),
    }
    ordinary, _ = AuthStore(db).create_session(TEST_USER_ID)
    managed = auth.browser_sessions.create(
        TEST_USER_ID,
        AgentApiTokenClaims(
            session_id=seeded.parent_session_id,
            project_id=seeded.project_id,
            machine_id=LOCAL_MACHINE_ID,
            iat=now,
            exp=now + 3600,
            kind=SESSION_TOKEN_KIND,
        ),
    )
    signing_key = secrets.token_bytes(32)
    agent_session = seeded.sessions["agent"]
    run = LocalAgentRunManager(db).create(
        parent_session_id=seeded.parent_session_id,
        child_session_id=agent_session,
        provider="claude",
        prompt="Synthetic checkout authorization",
        machine_id=LOCAL_MACHINE_ID,
    )
    agent = issue_agent_api_token(
        signing_key,
        agent_run_id=run.id,
        session_id=agent_session,
        project_id=seeded.project_id,
        machine_id=LOCAL_MACHINE_ID,
    )
    services = SimpleNamespace(
        database=db,
        git_manager=WorktreeGitManager(seeded.checkout),
        worktree_storage=LocalWorktreeManager(db),
        clone_storage=LocalCloneManager(db),
        task_manager=LocalTaskManager(db),
        run_worktree_delete=lambda action: run_worktree_delete(None, action),
    )
    server = cast(
        HTTPServer,
        SimpleNamespace(
            services=services, auth_service=auth, run_db=run_db, session_manager=SessionManager(db)
        ),
    )
    app = FastAPI()
    app.add_middleware(AuthMiddleware, server=server)
    app.include_router(
        create_source_control_worktrees_router(server, validate_git_ref=_validate_git_ref),
        prefix=HTTP_PREFIX,
    )
    app.state.signing_key = signing_key
    app.state.auth = auth
    return app, {
        "api_key": api_key,
        "break_glass": {BREAK_GLASS_HEADER: credential_file.read_text(encoding="ascii").strip()},
        "ordinary_cookie": {"Cookie": f"gobby_session={ordinary}"},
        "managed_cookie": {"Cookie": f"gobby_session={managed}"},
        "agent_token": {"Authorization": f"Bearer {agent}"},
        "missing": {},
    }


def schema_inventory(regs: Mapping[str, InternalToolRegistry]) -> dict[str, dict[str, str]]:
    schemas = {}
    for registry in regs.values():
        for tool in registry.list_tools():
            name = tool["name"]
            schema = registry.get_schema(name)
            if schema is None:
                raise RuntimeError(f"No Python schema for {name}")
            encoded = json.dumps(schema, ensure_ascii=False, separators=(",", ":"))
            schemas[f"MCP {registry.name}:{name}"] = {
                "json": encoded,
                "sha256": hashlib.sha256(encoded.encode("utf-8")).hexdigest(),
            }
    return schemas


def vectors() -> Iterator[Vector]:
    http: dict[str, dict[str, Any]] = {
        "DELETE /worktrees/{worktree_id}": {},
        "DELETE /clones/{clone_id}": {},
        "GET /worktrees": {},
        "GET /clones": {},
        "GET /worktrees/stats": {"params": {"project_id": PROJECT}},
        "POST /worktrees": {
            "json": {
                "project_id": PROJECT,
                "branch_name": "http-created",
                "workspace_role": "client",
            }
        },
        "POST /worktrees/cleanup": {"params": {"project_id": PROJECT}},
        "POST /worktrees/{worktree_id}/sync": {},
        "POST /clones/{clone_id}/sync": {},
    }
    for action, request in http.items():
        method, path = action.split()
        for caller in CALLERS:
            yield Vector(f"HTTP {method} {HTTP_PREFIX}{path}", request, caller)
    yield Vector(
        f"HTTP GET {HTTP_PREFIX}/worktrees/stats", caller="managed_cookie", variant="omitted"
    )
    yield Vector(
        f"HTTP GET {HTTP_PREFIX}/worktrees/stats",
        {"params": {"project_id": REFUSED}},
        "managed_cookie",
        "foreign-project",
    )
    yield Vector(
        f"HTTP POST {HTTP_PREFIX}/worktrees",
        {"json": {"project_id": PROJECT}},
        "api_key",
        "invalid-body",
    )
    yield Vector(
        f"HTTP POST {HTTP_PREFIX}/worktrees/cleanup",
        {"params": {"project_id": PROJECT, "dry_run": "false", "hours": 0}},
        "api_key",
        "cleanup",
    )

    shared: dict[str, dict[str, Any]] = {
        "create": {"branch_name": "created", "task_id": TASK},
        "claim": {},
        "release": {},
        "link_task_to": {"task_id": TASK},
        "sync": {},
        "get": {},
        "get_by_task": {"task_id": TASK},
        "get_stats": {},
        "merge": {},
        "delete": {},
        "list": {},
        "cleanup_stale": {},
        "detect_stale": {},
    }
    for kind, ref in (("worktree", WORKTREE), ("clone", CLONE)):
        for name, args in shared.items():
            stem, _, suffix = (
                name.partition("_") if name in {"get_by_task", "get_stats"} else (name, "", "")
            )
            plural = name in {"list", "cleanup_stale", "detect_stale"}
            tool = f"{stem}_{kind}{'s' if plural else ''}{f'_{suffix}' if suffix else ''}"
            arguments = dict(args)
            if name in {"claim", "release", "link_task_to", "sync", "get", "merge", "delete"}:
                arguments[f"{kind}_id"] = ref
            if name == "claim" and kind == "worktree":
                arguments["session_id"] = "@parent@"
            yield Vector(f"MCP gobby-{kind}s:{tool}", arguments)
        for value, label in (
            (None, "null"),
            ("main", "explicit"),
            ("missing-base", "missing-base"),
        ):
            yield Vector(
                f"MCP gobby-{kind}s:create_{kind}",
                {"branch_name": "created", "base_branch": value},
                variant=label,
            )
        for force, label in ((None, "null"), (True, "explicit")):
            yield Vector(
                f"MCP gobby-{kind}s:delete_{kind}",
                {f"{kind}_id": ref, "force": force},
                variant=label,
            )
        for limit, label in ((None, "null"), (1, "explicit"), (0, "zero")):
            yield Vector(f"MCP gobby-{kind}s:list_{kind}s", {"limit": limit}, variant=label)
        for value, label in (
            (None, "null"),
            ("main", "explicit"),
            ("missing-target", "missing-target"),
        ):
            yield Vector(
                f"MCP gobby-{kind}s:merge_{kind}",
                {f"{kind}_id": ref, "target_branch": value},
                variant=label,
            )
        for variant in ("no-tracked-gobby", "untracked-gobby"):
            yield Vector(
                f"MCP gobby-{kind}s:merge_{kind}",
                {f"{kind}_id": ref, "target_branch": "main"},
                variant=variant,
            )
        yield Vector(
            f"MCP gobby-{kind}s:delete_{kind}", {f"{kind}_id": REFUSED}, variant="unknown-id"
        )

    for name in ("abandon_worktree", "mark_worktree_merged", "reactivate_worktree", "push_branch"):
        yield Vector(f"MCP gobby-worktrees:{name}", {"worktree_id": WORKTREE})
    note = {
        "worktree_id": WORKTREE,
        "owner": "synthetic-owner",
        "next_action": "review",
        "blocker": "",
    }
    yield Vector("MCP gobby-worktrees:set_worktree_note", note)
    for eta, label in ((None, "null"), ("after review", "explicit")):
        yield Vector("MCP gobby-worktrees:set_worktree_note", {**note, "eta": eta}, variant=label)
    yield Vector("MCP gobby-worktrees:set_worktree_note", note, variant="without-capability")
    yield Vector(
        "MCP gobby-worktrees:set_worktree_note",
        {**note, "eta": "two\nlines"},
        variant="invalid-eta",
    )
    yield Vector(
        "MCP gobby-worktrees:sync_worktree",
        {"worktree_id": WORKTREE, "strategy": "wrong"},
        variant="invalid-strategy",
    )
    yield Vector(
        "MCP gobby-clones:create_clone",
        {"branch_name": "main", "remote_url": "@remote@"},
        variant="shallow-default",
    )


def seed_checkouts(
    vector: Vector,
    db: HubDatabase,
    seeded: Seeded,
    repo: Path,
    bare: Path,
    root: Path,
) -> Workspaces:
    """Create real Git checkouts and then seed their isolated storage records."""
    task_id = (
        seeded.tasks["checkout"]
        if "get_" in vector.identity and "_by_task" in vector.identity
        else None
    )
    worktree = root / "gobby/worktrees/synthetic-launch-project/existing-worktree"
    clone = root / "gobby/clones/synthetic-launch-project/existing-clone"
    worktree.parent.mkdir(parents=True)
    clone.parent.mkdir(parents=True)
    git(repo, "worktree", "add", "-b", "existing-worktree", str(worktree), "main")
    git(repo, "push", "origin", "main:refs/heads/existing-clone")
    git(repo, "clone", "--branch", "existing-clone", bare.as_uri(), str(clone))
    seeded.alias(bare.as_uri(), "remote")
    row = LocalWorktreeManager(db).create(
        project_id=seeded.project_id,
        branch_name="existing-worktree",
        worktree_path=str(worktree),
        base_branch="main",
        task_id=task_id,
    )
    seeded.alias(row.id, "worktree")
    clone_row = LocalCloneManager(db).create(
        project_id=seeded.project_id,
        branch_name="existing-clone",
        clone_path=str(clone),
        base_branch="main",
        task_id=task_id,
        remote_url=bare.as_uri(),
    )
    seeded.alias(clone_row.id, "clone")
    if "reactivate_worktree" in vector.identity:
        db.execute("UPDATE worktrees SET status = 'abandoned' WHERE id = %s", (row.id,))
    if "release_" in vector.identity:
        db.execute(
            "UPDATE worktrees SET agent_session_id = %s WHERE id = %s",
            (seeded.parent_session_id, row.id),
        )
        db.execute(
            "UPDATE clones SET agent_session_id = %s WHERE id = %s",
            (seeded.parent_session_id, clone_row.id),
        )
    if "stale" in vector.identity or "/cleanup" in vector.identity:
        db.execute(
            "UPDATE worktrees SET last_activity_at = %s WHERE id = %s",
            ("2025-12-01T00:00:00Z", row.id),
        )
        db.execute(
            "UPDATE clones SET updated_at = %s WHERE id = %s",
            ("2025-12-01T00:00:00Z", clone_row.id),
        )
    if "delete_worktree" in vector.identity or vector.identity.startswith("HTTP DELETE"):
        db.execute(
            "UPDATE sessions SET workspace_path = %s WHERE id = %s",
            (str(worktree), seeded.sessions["ended"]),
        )
        db.execute(
            "INSERT INTO task_artifacts (task_id, worktree_id, worktree_path) VALUES (%s, %s, %s)",
            (seeded.tasks["checkout"], row.id, str(worktree)),
        )
    if "sync" in vector.identity and vector.variant == "default":
        (repo / "tracked.txt").write_bytes(b"updated base\n")
        git(repo, "commit", "-am", "Advance synthetic base")
        git(repo, "push", "origin", "main", "main:refs/heads/existing-clone")
    if "merge_worktree" in vector.identity or "push_branch" in vector.identity:
        (worktree / "tracked.txt").write_bytes(b"worktree edit\n")
        git(worktree, "commit", "-am", "Synthetic worktree change")
    if "merge_clone" in vector.identity:
        (clone / "tracked.txt").write_bytes(b"clone edit\n")
        git(clone, "commit", "-am", "Synthetic clone change")
        git(clone, "push", "origin", "existing-clone")
    if "create" in vector.identity or vector.identity == f"HTTP POST {HTTP_PREFIX}/worktrees":
        git(repo, "switch", "-c", "caller")
        (repo / "tracked.txt").write_bytes(b"caller base\n")
        git(repo, "commit", "-am", "Advance caller branch")
    return Workspaces(
        db, seeded, ids={"worktree": row.id, "clone": clone_row.id, "remote": bare.as_uri()}
    )


def git_snapshot(
    root: Path, repo: Path, bare: Path, *, source_paths: tuple[str, ...] = ("tracked.txt",)
) -> dict[str, Any]:
    state: dict[str, Any] = {"source": git_state(repo, run_root=root, paths=source_paths)}
    for kind in ("worktrees", "clones"):
        for checkout in sorted((root / "gobby" / kind).glob("*/*")):
            if checkout.is_dir() and (checkout / ".git").exists():
                if not checkout.resolve().is_relative_to(root):
                    raise RuntimeError("Fixture checkout escaped the isolated root")
                snapshot = git_state(checkout, run_root=root, paths=("tracked.txt",))
                marker = checkout / ".gobby/project.json"
                snapshot["project_metadata"] = (
                    json.loads(marker.read_text(encoding="utf-8")) if marker.exists() else None
                )
                state[checkout.relative_to(root).as_posix()] = snapshot
    state["bare_refs"] = git(bare, "for-each-ref", "--format=%(refname) %(objectname)").splitlines()
    return state


def db_snapshot(world: Workspaces) -> dict[str, list[dict[str, Any]]]:
    snapshot = {
        "worktrees": [
            dict(row)
            for row in world.db.fetchall(
                "SELECT * FROM worktrees WHERE project_id = %s ORDER BY worktree_path",
                (world.seeded.project_id,),
            )
        ],
        "clones": [
            dict(row)
            for row in world.db.fetchall(
                "SELECT * FROM clones WHERE project_id = %s ORDER BY clone_path",
                (world.seeded.project_id,),
            )
        ],
        "sessions": [
            dict(row)
            for row in world.db.fetchall(
                "SELECT id, machine_id, workspace_path, workspace_generation, status "
                "FROM sessions WHERE project_id = %s ORDER BY external_id",
                (world.seeded.project_id,),
            )
        ],
    }
    snapshot["worktree_notes"] = [
        dict(row)
        for row in world.db.fetchall(
            "SELECT worktree_id, owner, next_action, blocker, eta, updated_at "
            "FROM worktree_notes ORDER BY worktree_id",
            (),
        )
    ]
    snapshot["tasks"] = [
        dict(row)
        for row in world.db.fetchall(
            "SELECT t.id, t.state_bucket, a.worktree_id, a.worktree_path, a.clone_id, "
            "a.clone_path, a.base_commit_sha, a.target_branch FROM tasks t LEFT JOIN task_artifacts a "
            "ON a.task_id = t.id WHERE t.project_id = %s ORDER BY t.id",
            (world.seeded.project_id,),
        )
    ]
    return snapshot


def db_delta(
    before: dict[str, list[dict[str, Any]]],
    after: dict[str, list[dict[str, Any]]],
) -> dict[str, Any]:
    changes: dict[str, Any] = {}
    for table, rows in before.items():
        key = "worktree_id" if table == "worktree_notes" else "id"
        previous = {row[key]: row for row in rows}
        current = {row[key]: row for row in after[table]}
        if previous != current:
            changes[table] = {
                "added": [row for ident, row in current.items() if ident not in previous],
                "removed": [row for ident, row in previous.items() if ident not in current],
                "changed": [
                    {"before": row, "after": current[ident]}
                    for ident, row in previous.items()
                    if ident in current and row != current[ident]
                ],
            }
    return changes


def normalize_wire_times(value: Any) -> Any:
    """Mask serialized response timestamps like the recorder masks database datetimes."""
    if isinstance(value, dict):
        return {
            key: capture.DATETIME_PLACEHOLDER
            if (key.endswith("_at") or key == "cleanup_after")
            and isinstance(item, str)
            and WIRE_TIMESTAMP.fullmatch(item)
            else normalize_wire_times(item)
            for key, item in value.items()
        }
    if isinstance(value, list):
        return [normalize_wire_times(item) for item in value]
    return value


async def http_envelope(
    vector: Vector,
    world: Workspaces,
    root: Path,
    now: int,
) -> dict[str, Any]:
    app, credentials = http_app(world.db, world.seeded, root, now)
    _, method, path = vector.identity.split()
    route_owned = any(
        isinstance(route, APIRoute) and route.path == path and method in route.methods
        for route in app.routes
    )
    if not route_owned or vector.caller is None:
        raise RuntimeError(f"Missing Python route or caller for {vector.identity}")
    path = path.format(worktree_id=world.ids["worktree"], clone_id=world.ids["clone"])
    transport = httpx.ASGITransport(app=app, client=("127.0.0.1", 0))
    with mock.patch.object(
        app.state.auth, "managed_signing_key", return_value=app.state.signing_key
    ):
        async with httpx.AsyncClient(transport=transport, base_url="http://localhost") as client:
            response = await client.request(
                method, path, headers=credentials[vector.caller], **world.resolve(vector.arguments)
            )
    return {"status": response.status_code, "body": response.json()}


async def mcp_envelope(
    vector: Vector,
    world: Workspaces,
    regs: Mapping[str, InternalToolRegistry],
    caller: str,
) -> dict[str, Any]:
    _, name = vector.identity.split(maxsplit=1)
    server, tool = name.split(":")
    registry = next(reg for reg in regs.values() if reg.name == server)
    if tool not in registry:
        raise RuntimeError(f"No Python tool for {vector.identity}")
    internal = InternalRegistryManager()
    internal.add_registry(registry)
    proxy = ToolProxyService(MCPClientManager(project_id=world.seeded.project_id), internal)
    with session_context_for_test(caller):
        result = await proxy.call_tool(
            server,
            tool,
            world.resolve(vector.arguments),
            session_id=caller,
            offload=False,
        )
    return {"result": result}


async def observe(
    vector: Vector,
    db: HubDatabase,
    root: Path,
    now: int,
    remote_case_ids: list[str],
) -> tuple[dict[str, Any], dict[str, Any]]:
    seeded = seed_case(
        db,
        root,
        {
            "tasks": {"checkout": {}},
            "sessions": {"agent": {"status": "active"}, "ended": {}},
        },
    )
    repo, bare = Path(seeded.checkout), root / "remote.git"
    stash_variant = vector.variant in {"no-tracked-gobby", "untracked-gobby"}
    init_git(repo, bare, track_sync_file=":merge_" in vector.identity and not stash_variant)
    world = seed_checkouts(vector, db, seeded, repo, bare, root)
    if vector.variant == "untracked-gobby":
        (repo / ".git/info/exclude").write_text(".gobby/project.json\n", encoding="utf-8")
        (repo / ".gobby/synthetic-sync.txt").write_bytes(b"synthetic untracked sync file\n")
    source_paths = (
        ("tracked.txt", ".gobby/synthetic-sync.txt") if stash_variant else ("tracked.txt",)
    )
    regs = registries(db, seeded)
    caller = seeded.parent_session_id
    if vector.identity.endswith(":set_worktree_note") and vector.variant != "without-capability":
        caller = AgentSessions(db, seeded.project_id).add(
            "synthetic-checkout-note-writer",
            capabilities=("manage_worktree_notes",),
        )
        seeded.alias(caller, "note-writer")
    node = NodeDouble()
    with node.installed():
        before_git = git_snapshot(root, repo, bare, source_paths=source_paths)
        before_db = db_snapshot(world)
        if vector.caller is None:
            envelope = await mcp_envelope(vector, world, regs, caller)
        else:
            envelope = await http_envelope(vector, world, root, now)
        after_git = git_snapshot(root, repo, bare, source_paths=source_paths)
        after_db = db_snapshot(world)
    observed = {
        "identity": vector.identity,
        "variant": vector.variant,
        "arguments": vector.arguments,
        "envelope": normalize_wire_times(envelope),
        "git": {
            "before": before_git,
            "after": after_git,
            "source_delta": git_state_delta(before_git["source"], after_git["source"]),
        },
        "db": {"before": before_db, "after": after_db, "delta": db_delta(before_db, after_db)},
        "node_frames": node.frame_log(),
    }
    if vector.caller is not None:
        observed["caller"] = vector.caller
    if remote_case_ids:
        observed["remote_case_ids"] = remote_case_ids
    return capture._normalize(observed, root, seeded), schema_inventory(regs)


def record() -> dict[str, Any]:
    if os.environ.get("DATABASE_URL") != TEST_HUB or os.environ.get("GOBBY_TEST_PROTECT") != "1":
        raise RuntimeError("Set the isolated test hub DATABASE_URL and GOBBY_TEST_PROTECT=1")
    _, remote_cases = load_corpus(CORPUS_DIR)
    remote_by_tool: dict[str, list[str]] = {}
    for case in remote_cases:
        if tool := case["input"].get("tool"):
            remote_by_tool.setdefault(tool, []).append(case["id"])
    cases: list[dict[str, Any]] = []
    schemas: dict[str, Any] = {}
    with capture.hub_schema():
        for vector in vectors():
            with (
                capture._machine_identity_restored(),
                capture._case_database() as db,
                capture._case_root() as root,
                isolated_git(root),
                frozen_clock(
                    utc_now_modules=(
                        "gobby.storage.worktrees",
                        "gobby.storage.clones",
                        "gobby.mcp_proxy.tools.worktrees._notes",
                    )
                ) as clock,
            ):
                refs = remote_by_tool.get(vector.identity.rsplit(":", 1)[-1], [])
                case, schemas = asyncio.run(
                    observe(
                        vector,
                        db,
                        root,
                        int(clock.now().timestamp()),
                        refs if vector.variant == "default" else [],
                    )
                )
                cases.append(case)
    recorded = {case["identity"] for case in cases}
    if len(recorded) != 40 or {name for name in recorded if name.startswith("MCP ")} != set(
        schemas
    ):
        raise RuntimeError("Python checkout routes and tools do not match the recorded inventory")
    return {
        "schema_version": 1,
        "oracle_base": "0eaf280a68e6061152973e45f57b311bbc555035",
        "remote_corpus": "tests/contracts/checkouts_remote/manifest.json",
        "schemas": schemas,
        "cases": cases,
        "platform_expectations": {
            "windows": {
                "paths": "Use native Windows paths for the actual checkout; fixture paths are root-relative or placeholders.",
                "line_endings": "Compare tracked bytes with checkout conversion controlled by core.autocrlf; Git refs and database identities do not depend on checkout line endings.",
                "recorded": False,
            },
        },
    }


def main() -> None:
    document = record()
    by_identity: dict[str, list[dict[str, Any]]] = {}
    for case in document.pop("cases"):
        by_identity.setdefault(case["identity"], []).append(case)

    case_files = {
        "-".join(re.findall(r"[a-z0-9]+", identity.lower())) + ".json": {
            "identity": identity,
            "cases": cases,
        }
        for identity, cases in by_identity.items()
    }
    if len(case_files) != len(by_identity):
        raise RuntimeError("Checkout oracle identities share a file name")

    case_dir = OUTPUT / "cases"
    unexpected = {path.name for path in case_dir.glob("*.json")} - case_files.keys()
    if unexpected:
        raise RuntimeError(f"Unexpected checkout oracle files: {sorted(unexpected)}")
    case_dir.mkdir(parents=True, exist_ok=True)
    for name, case_file in sorted(case_files.items()):
        write_document(case_dir / name, case_file)
    write_document(OUTPUT / "manifest.json", document)


if __name__ == "__main__":
    main()
