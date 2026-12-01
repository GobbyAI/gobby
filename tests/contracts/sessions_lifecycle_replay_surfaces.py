"""Lineage, dropped-surface and remote-owner replays for the sessions lifecycle corpus.

- ``lineage``/``is_ancestor``: ``SessionManager.is_ancestor`` for each ``queries`` entry over
  the seeded parent chain; ``expect`` holds each query's answer.
- ``drop``/``cli``: the dropped verb run through the ``gobby sessions`` click group on the
  case's seeded database (``invocations`` lists each argument vector; ``--project`` takes the
  seeded project's id from ``@project@``), recording exit codes, output and the session
  columns named in ``observe``. The CLI runtime serves the isolated database and a default
  config with the case's ``context_window_overrides``.
- ``drop``/``http``: the sessions router built on a server double, with the request the
  dropped route would have answered; ``expect`` holds the status, the body and the router
  paths that end in the dropped segment.
- ``drop``/``mcp``: the sessions registry built on a session manager double; ``expect`` holds
  whether the dropped tool is registered and the call's error before its tool list.
- ``remote_owner``/``cli_summarize``: ``gobby sessions summarize`` for a seeded session another
  machine owns, recording the refusal.
"""

from __future__ import annotations

import contextlib
from collections.abc import Iterator, Mapping, Sequence
from typing import Any
from unittest import mock
from unittest.mock import MagicMock

from click.testing import CliRunner
from fastapi import FastAPI
from fastapi.testclient import TestClient

import gobby.cli.runtime as cli_runtime_module
import gobby.cli.sessions as cli_sessions_module
import gobby.mcp_proxy.tools.sessions._factory as registry_factory_module
import gobby.servers.routes.sessions as sessions_routes_module
from gobby.config.app import DaemonConfig
from gobby.storage.hub.protocol import HubDatabase
from tests.contracts.sessions_lifecycle_seed import World
from tests.contracts.sessions_lifecycle_support import CaseContext, Replay, seeded_world

PROJECT_TOKEN = "@project@"
SESSION_TOKEN = "@session:"
# Session columns a CLI drop case may read back after its invocations.
OBSERVABLE_COLUMNS = ("seq_num", "context_window", "context_usage_ratio")


def replay_lineage(case: Mapping[str, Any], context: CaseContext) -> dict[str, Any]:
    with seeded_world(case, context) as seeded:
        ids = seeded.world.sessions
        answers = [
            {
                "ancestor": query["ancestor"],
                "descendant": query["descendant"],
                "is_ancestor": seeded.manager.is_ancestor(
                    ids[str(query["ancestor"])], ids[str(query["descendant"])]
                ),
            }
            for query in case.get("queries", [])
        ]
        return {"answers": answers}


class _CliRuntimeDouble:
    """The CLI runtime a verb borrows: the case database and a default config."""

    def __init__(self, db: HubDatabase, config: DaemonConfig) -> None:
        self._db = db
        self._config = config

    def require_database(self, apply_migrations: bool = True) -> HubDatabase:
        return self._db

    def require_config(self) -> DaemonConfig:
        return self._config


@contextlib.contextmanager
def _cli_runtime(world: World, case: Mapping[str, Any]) -> Iterator[None]:
    config = DaemonConfig(context_window_overrides=dict(case.get("context_window_overrides", {})))
    runtime = _CliRuntimeDouble(world.db, config)
    with mock.patch.object(cli_runtime_module, "get_cli_runtime", lambda ctx=None: runtime):
        yield


def _arguments(world: World, arguments: Sequence[str]) -> list[str]:
    resolved: list[str] = []
    for argument in arguments:
        if argument == PROJECT_TOKEN:
            resolved.append(world.project_id)
        elif argument.startswith(SESSION_TOKEN):
            resolved.append(world.sessions[argument.removeprefix(SESSION_TOKEN).rstrip("@")])
        else:
            resolved.append(argument)
    return resolved


def _invoke(world: World, case: Mapping[str, Any]) -> list[dict[str, Any]]:
    runner = CliRunner()
    results: list[dict[str, Any]] = []
    with _cli_runtime(world, case):
        for arguments in case.get("invocations", []):
            result = runner.invoke(
                cli_sessions_module.sessions,
                _arguments(world, arguments),
                catch_exceptions=False,
            )
            results.append(
                {
                    "arguments": list(arguments),
                    "exit_code": result.exit_code,
                    "stdout": result.stdout,
                    "stderr": result.stderr,
                }
            )
    return results


def _observed(world: World, columns: Sequence[str]) -> dict[str, dict[str, Any]]:
    unknown = sorted(set(columns) - set(OBSERVABLE_COLUMNS))
    if unknown:
        raise ValueError(f"cannot observe session columns {unknown}")
    if not columns:
        return {}
    rows = world.db.fetchall(
        f"SELECT id, {', '.join(columns)} FROM sessions"  # nosec B608 # fixed column names
    )
    by_id = {str(row["id"]): row for row in rows}
    return {
        name: {column: by_id[session_id][column] for column in columns}
        for name, session_id in sorted(world.sessions.items())
        if session_id in by_id
    }


def replay_drop_cli(case: Mapping[str, Any], context: CaseContext) -> dict[str, Any]:
    with seeded_world(case, context) as seeded:
        answer = {
            "invocations": _invoke(seeded.world, case),
            "sessions": _observed(seeded.world, case.get("observe", [])),
        }
        return dict(seeded.world.normalizer.normalize(answer))


def replay_drop_http(case: Mapping[str, Any], context: CaseContext) -> dict[str, Any]:
    request = case["request"]
    app = FastAPI()
    app.include_router(sessions_routes_module.create_sessions_router(MagicMock()))
    segment = str(request["path"]).rsplit("/", 1)[-1]
    with TestClient(app) as client:
        response = client.request(
            str(request["method"]), str(request["path"]), json=request.get("json")
        )
    route_paths = [str(getattr(route, "path", "")) for route in app.routes]
    paths = sorted(path for path in route_paths if path.endswith(f"/{segment}"))
    return {"status": response.status_code, "body": response.json(), "routes": paths}


def replay_drop_mcp(case: Mapping[str, Any], context: CaseContext) -> dict[str, Any]:
    tool = str(case["tool"])
    registry = registry_factory_module.create_session_messages_registry(session_manager=MagicMock())
    try:
        registry.call_sync(tool, dict(case.get("arguments", {})))
    except ValueError as error:
        message = str(error).split(" Available:", 1)[0]
    else:
        message = ""
    return {"registered": tool in registry, "error": message}


def replay_remote_owner(case: Mapping[str, Any], context: CaseContext) -> dict[str, Any]:
    with seeded_world(case, context) as seeded:
        answer = {"invocations": _invoke(seeded.world, case)}
        return dict(seeded.world.normalizer.normalize(answer))


SURFACE_REPLAYS: dict[tuple[str, str], Replay] = {
    ("lineage", "is_ancestor"): replay_lineage,
    ("drop", "cli"): replay_drop_cli,
    ("drop", "http"): replay_drop_http,
    ("drop", "mcp"): replay_drop_mcp,
    ("remote_owner", "cli_summarize"): replay_remote_owner,
}
