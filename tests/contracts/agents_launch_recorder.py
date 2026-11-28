"""In-process replay and recording for the agents launch vector family.

Each case runs inside ``agents_launcher.fake_launcher`` (the no-subprocess guard, a
``FakeRuntime`` bound to every ``SpawnRequest``, the SRT preflight as a logged no-op and a
scripted ``shutil.which``), with ``node_double.NodeDouble`` installed for node commands, a
frozen clock, a migrated isolated test-hub schema and the process globals reset (including the
reported-pane store, the node report inbox and the capture locks). Spawn kinds run here; the
termination, output, result, node-verdict and pane kinds run in ``agents_launch_terminate``,
``agents_launch_output``, ``agents_launch_results``, ``agents_launch_node`` and
``agents_launch_panes``. The observed output is the call's result, the node frames sent, the
collaborator call log, the fake runtime's launch record and the row deltas, with UUIDs written as
ordinals.

The schema is migrated once per ``hub_schema`` block, because migrating runs the schema tool as
a process, and every replay resets it to its migrated state before seeding. Each replay also
gets its own temporary ``HOME`` and ``GOBBY_HOME``. Paths under the case's temporary root and
the repository are written as ``<case>`` and ``<repo>``, and the checkout's folder name and path
hash (which name its agent cargo target) as ``<checkout>``; environment values are never
recorded, only their keys.
"""

from __future__ import annotations

import asyncio
import contextlib
import dataclasses
import enum
import json
import os
import re
import tempfile
from collections.abc import Callable, Iterator, Mapping
from datetime import datetime
from pathlib import Path
from typing import Any
from unittest import mock

import psycopg
from psycopg import sql
from pydantic import BaseModel

from gobby.agents import capture
from gobby.agents.cargo_target import checkout_component
from gobby.hub import node_reports, remote_pane, remote_spawn
from gobby.mcp_proxy.tools.spawn_agent import _implementation as spawn_impl
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.schema_contract import apply_schema
from gobby.utils import machine_id as machine_id_module
from gobby.utils.local_token import account_home
from tests.contracts.agents_launch_cases import CaseContext, Seeded, seed_case
from tests.contracts.agents_launcher import LaunchGuardViolation, fake_launcher
from tests.contracts.node_double import NodeDouble
from tests.contracts.vector_clock import frozen_clock
from tests.contracts.vector_support import CallLog, IdNormalizer, reset_process_globals
from tests.fixtures.hub_guard import hub_database_url
from tests.fixtures.postgres import (
    _CANONICAL_TABLES_BY_SCHEMA,
    _capture_canonical_seed,
    _reset_schema,
    isolated_test_schema,
)

RECORD_ENV = "GOBBY_CORPUS_RECORD"
REPO_ROOT = Path(__file__).resolve().parents[2]
CASE_PLACEHOLDER = "<case>"
REPO_PLACEHOLDER = "<repo>"
CHECKOUT_PLACEHOLDER = "<checkout>"
DATETIME_PLACEHOLDER = "<datetime>"
TEMP_PLACEHOLDER = "<tmp>"
ACCOUNT_PLACEHOLDER = "<account-home>"
DIGEST_PLACEHOLDER = "<digest>"
_ID_DIGEST = re.compile(r"(@[a-z:0-9-]+@)-[0-9a-f]{16}\b")
CLOCK_MODULES = (
    "gobby.agents.spawn_executor",
    "gobby.storage.agents._lifecycle",
)

Writer = Callable[[Path, dict[str, Any]], None]
Runner = Callable[[CaseContext, Mapping[str, Any]], Any]


@dataclasses.dataclass(frozen=True)
class _Schema:
    url: str
    name: str
    seed: dict[str, list[tuple[Any, ...]]]


_BOUND: list[_Schema] = []


@contextlib.contextmanager
def hub_schema() -> Iterator[None]:
    """Migrate one isolated test-hub schema for the block; nested blocks reuse it."""
    if _BOUND:
        yield
        return
    base = hub_database_url()
    with isolated_test_schema(base, "agentslaunch") as name:
        apply_schema(base, schema=name)
        with psycopg.connect(base, autocommit=True) as conn:
            conn.execute(sql.SQL("SET search_path TO {}").format(sql.Identifier(name)))
            seed = _capture_canonical_seed(conn)
            tables = conn.execute(
                "SELECT tablename FROM pg_tables WHERE schemaname = current_schema()"
            ).fetchall()
        _CANONICAL_TABLES_BY_SCHEMA[name] = frozenset(str(row[0]) for row in tables)
        _BOUND.append(_Schema(base, name, seed))
        try:
            yield
        finally:
            _BOUND.pop()
            _CANONICAL_TABLES_BY_SCHEMA.pop(name, None)


@contextlib.contextmanager
def _case_database() -> Iterator[PostgresHubDatabase]:
    """The bound schema, reset to its migrated state, as one case's database."""
    with hub_schema():
        schema = _BOUND[-1]
        _reset_schema(schema.url, schema.name, schema.seed)
        db = PostgresHubDatabase(schema.url + f"?options=-csearch_path%3D{schema.name}")
        try:
            yield db
        finally:
            db.close()


@contextlib.contextmanager
def _case_root() -> Iterator[Path]:
    """A temporary root holding the case's ``HOME``, ``GOBBY_HOME`` and checkouts."""
    with tempfile.TemporaryDirectory(prefix="agents-launch-") as raw:
        root = Path(raw).resolve()
        (root / "home").mkdir()
        (root / "gobby").mkdir()
        env = {"HOME": str(root / "home"), "GOBBY_HOME": str(root / "gobby")}
        with mock.patch.dict(os.environ, env):
            yield root


@contextlib.contextmanager
def _machine_identity_restored() -> Iterator[None]:
    """Restore the process's cached machine id, which seeding pins to the local machine."""
    cached = machine_id_module._cached_machine_id
    try:
        yield
    finally:
        machine_id_module._cached_machine_id = cached


def _runner(kind: str) -> Runner:
    from tests.contracts import (
        agents_launch_local,
        agents_launch_node,
        agents_launch_output,
        agents_launch_panes,
        agents_launch_remote,
        agents_launch_results,
        agents_launch_terminate,
        agents_launch_tool,
    )

    runners: dict[str, Runner] = {
        "local_spawn": agents_launch_local.run_local_spawn,
        "local_spawn_tool": agents_launch_tool.run_local_spawn_tool,
        "remote_spawn": agents_launch_remote.run_remote_spawn,
        "remote_spawn_tool": agents_launch_tool.run_remote_spawn_tool,
        "remote_cancel": agents_launch_remote.run_remote_cancel,
        "local_terminate": agents_launch_terminate.run_local_terminate,
        "capture_barrier": agents_launch_terminate.run_capture_barrier,
        "kill_capture_refusal": agents_launch_terminate.run_kill_capture_refusal,
        "remote_stop": agents_launch_node.run_remote_stop,
        "remote_terminate": agents_launch_node.run_remote_terminate,
        "live_output": agents_launch_output.run_live_output,
        "agent_capture": agents_launch_output.run_agent_capture,
        "wait_for_output": agents_launch_output.run_wait_for_output,
        "remote_idle": agents_launch_node.run_remote_idle,
        "health_pass": agents_launch_node.run_health_pass,
        "agent_result": agents_launch_results.run_agent_result,
        "local_idle": agents_launch_panes.run_local_idle,
        "reported_pane": agents_launch_panes.run_reported_pane,
    }
    return runners[kind]


def jsonable(value: Any, where: str = "$") -> Any:
    """``value`` as JSON-shaped data: dataclasses and models as mappings, times as one token."""
    if isinstance(value, BaseModel):
        return jsonable(value.model_dump(mode="json"), where)
    if dataclasses.is_dataclass(value) and not isinstance(value, type):
        return {
            item.name: jsonable(getattr(value, item.name), f"{where}.{item.name}")
            for item in dataclasses.fields(value)
        }
    if isinstance(value, datetime):
        return DATETIME_PLACEHOLDER
    if isinstance(value, enum.Enum):
        return jsonable(value.value, where)
    if isinstance(value, Path):
        return str(value)
    if isinstance(value, Mapping):
        return {str(key): jsonable(item, f"{where}.{key}") for key, item in value.items()}
    if isinstance(value, list | tuple):
        return [jsonable(item, f"{where}[{index}]") for index, item in enumerate(value)]
    if isinstance(value, set | frozenset):
        return sorted(jsonable(item, where) for item in value)
    if value is None or isinstance(value, str | bool | int | float):
        return value
    raise TypeError(f"the recorded value at {where} is not JSON-shaped: {type(value).__name__}")


def _placeholders(value: Any, roots: list[tuple[str, str]]) -> Any:
    if isinstance(value, str):
        for root, token in roots:
            value = value.replace(root, token)
        return value
    if isinstance(value, Mapping):
        return {key: _placeholders(item, roots) for key, item in value.items()}
    if isinstance(value, list):
        return [_placeholders(item, roots) for item in value]
    return value


def _digests(value: Any) -> Any:
    """Write a digest that follows an id ordinal (a per-seat cache name) as one token."""
    if isinstance(value, str):
        return _ID_DIGEST.sub(r"\1-" + DIGEST_PLACEHOLDER, value)
    if isinstance(value, Mapping):
        return {key: _digests(item) for key, item in value.items()}
    if isinstance(value, list):
        return [_digests(item) for item in value]
    return value


def _normalize(observed: dict[str, Any], root: Path, seeded: Seeded) -> dict[str, Any]:
    temp = tempfile.gettempdir()
    pairs = {
        (str(root), CASE_PLACEHOLDER),
        (os.path.realpath(root), CASE_PLACEHOLDER),
        (str(REPO_ROOT), REPO_PLACEHOLDER),
        # The agent cargo target folder is named for the checkout the case runs in.
        (checkout_component(REPO_ROOT), CHECKOUT_PLACEHOLDER),
        (temp, TEMP_PLACEHOLDER),
        (os.path.realpath(temp), TEMP_PLACEHOLDER),
    }
    # The operator credential paths derive from the account's passwd home, not from HOME.
    account = account_home()
    if account is not None and len(account.parts) > 1:
        pairs |= {
            (str(account), ACCOUNT_PLACEHOLDER),
            (os.path.realpath(account), ACCOUNT_PLACEHOLDER),
        }
    roots = sorted(pairs, key=lambda pair: -len(pair[0]))
    normalizer = IdNormalizer()
    for value, name in seeded.aliases.items():
        normalizer.alias(value, name)
    shaped = _placeholders(jsonable(observed), roots)
    normalized: dict[str, Any] = _digests(normalizer.normalize(shaped))
    # A round trip through JSON makes a replay compare equal to a recording read from disk.
    loaded: dict[str, Any] = json.loads(json.dumps(normalized))
    return loaded


def replay_case(case: dict[str, Any]) -> dict[str, Any]:
    """Run one case through the Python launch path and return its observed output."""
    case_input: Mapping[str, Any] = case.get("input", {})
    runner = _runner(str(case["kind"]))
    reset_process_globals()
    remote_spawn._MACHINE_LOCKS.clear()
    spawn_impl._spawn_background_tasks.clear()
    # The reported-pane store, the node report inbox and the capture locks are process-wide.
    remote_pane.remote_pane_store.cache_clear()
    node_reports.node_report_inbox.cache_clear()
    capture._capture_locks.clear()
    calls = CallLog()
    node = NodeDouble()
    with (
        _machine_identity_restored(),
        _case_database() as db,
        _case_root() as root,
        frozen_clock(utc_now_modules=CLOCK_MODULES),
        fake_launcher(which=case_input.get("which"), calls=calls) as launcher,
        node.installed(),
    ):
        seeded = seed_case(db, root, case_input.get("seed", {}))
        context = CaseContext(
            db=db, root=root, seeded=seeded, launcher=launcher, node=node, calls=calls
        )
        observed = asyncio.run(_observe(runner, context, case_input))
    return _normalize(observed, root, seeded)


async def _observe(
    runner: Runner, context: CaseContext, case_input: Mapping[str, Any]
) -> dict[str, Any]:
    result = await runner(context, case_input)
    # A guarded launch the path swallowed is reported before any state is read.
    reached = context.launcher.guard.reached
    if reached:
        raise LaunchGuardViolation("the case reached process launches: " + ", ".join(reached))
    return {
        "result": result,
        "frames": context.node.frame_log(),
        "launches": context.launches(),
        "calls": context.calls.entries(),
        "rows": context.rows(),
    }


def record_corpus(corpus_dir: Path, write: Writer) -> None:
    """Fill each case's ``expect`` block from a replay when ``GOBBY_CORPUS_RECORD`` is 1."""
    if os.environ.get(RECORD_ENV) != "1":
        return
    with hub_schema():
        for path in sorted((corpus_dir / "cases").glob("*.json")):
            document = json.loads(path.read_text())
            for case in document["cases"]:
                case.pop("expect", None)
                case["expect"] = replay_case(case)
            write(path, document)
