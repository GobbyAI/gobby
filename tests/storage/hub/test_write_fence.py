"""The predecessor write fence on the real runner pool, under the daemon runtime role.

An armed runner pool opens every transaction with a shared lock on the deployment terminal
fence and a fresh read of the deployment epoch, and refuses once the epoch moved past the
one it was launched with. These tests drive the production ``PostgresHubDatabase`` against
the isolated test hub.
"""

from __future__ import annotations

import json
import threading
import time
import uuid
from collections.abc import AsyncIterator, Callable, Iterator
from contextlib import asynccontextmanager
from pathlib import Path
from types import SimpleNamespace
from typing import Any, cast

import httpx2
import psycopg
import pytest
from mcp.shared.auth import OAuthClientInformationFull, OAuthToken
from psycopg.conninfo import conninfo_to_dict, make_conninfo
from pydantic import AnyUrl

from gobby.code_index import bm25_health
from gobby.config.postgres_pool import PostgresPoolConfig
from gobby.deployment import deployment_token
from gobby.llm.model_registry import ModelInfo
from gobby.mcp_proxy import oauth_keepalive
from gobby.mcp_proxy.models import MCPServerConfig
from gobby.mcp_proxy.oauth import MCPOAuthStorage
from gobby.mcp_proxy.oauth_keepalive import conninfo_for_store
from gobby.memory.services import secondary_reconciliation as recon
from gobby.memory.services.secondary_reconciliation import _run_sql_slice, memory_row_session
from gobby.runner_model_metadata_refresh import replace_model_metadata_async
from gobby.storage.agents._lifecycle import terminal_fence_key
from gobby.storage.config_repository import ConfigRepository
from gobby.storage.hub import write_fence
from gobby.storage.hub.async_ops import run_bounded_db
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.hub.postgres_pool import READ_ONLY_SNAPSHOT_SQL, is_pool_unavailable
from gobby.storage.hub.write_fence import (
    EPOCH_SQL,
    LOCK_SQL,
    StaleDeploymentAuthority,
    WriteFence,
)
from gobby.storage.memories import LocalMemoryManager
from gobby.storage.memories_models import Memory
from gobby.storage.projects import GLOBAL_PROJECT_ID
from gobby.storage.secrets import SecretStore
from gobby.storage.tasks import LocalTaskManager
from gobby.storage.tasks._queries import task_read_snapshot
from gobby.tasks import land_commit
from tests.fixtures.landing_case import make_landing_case

pytestmark = pytest.mark.integration

REPO_ROOT = Path(__file__).resolve().parents[3]
CONTRACT = REPO_ROOT / "crates" / "gcore" / "assets" / "write_fence.json"
RUNTIME_ROLE = "gobby_daemon_runtime"
LAUNCH_EPOCH = 41
# Bounds the wait for the pool's lock request to queue behind the test's barrier.
QUEUE_WAIT_SECONDS = 30.0
PRELUDE = ("SET TRANSACTION ISOLATION LEVEL READ COMMITTED", LOCK_SQL, EPOCH_SQL)
# Bounds each dedicated-connection operation these tests run.
RAW_DEADLINE_SECONDS = 10.0

type Write = Callable[[PostgresHubDatabase, str], object]


def _create_task(db: PostgresHubDatabase, project_id: str) -> object:
    return LocalTaskManager(db).create_task(
        project_id, "fenced task write", validation_criteria="The write is observable."
    )


def _create_memory(db: PostgresHubDatabase, project_id: str) -> object:
    return LocalMemoryManager(db).create_memory("fenced memory write", project_id)


WRITES: dict[str, Write] = {"task": _create_task, "memory": _create_memory}


def _written(owner: PostgresHubDatabase, kind: str) -> int:
    sql = {
        "task": "SELECT count(*) AS n FROM tasks WHERE title = 'fenced task write'",
        "memory": "SELECT count(*) AS n FROM memories WHERE content = 'fenced memory write'",
    }[kind]
    row = owner.fetchone(sql)
    assert row is not None
    return int(row["n"])


def _bump(owner: PostgresHubDatabase) -> None:
    owner.execute(
        "UPDATE deployment_runtime SET fencing_epoch = fencing_epoch + 1 "
        "WHERE deployment_token = %s",
        (deployment_token(),),
    )


@pytest.fixture
def owner(postgres_db: PostgresHubDatabase) -> PostgresHubDatabase:
    """The hub as its owner sees it, holding the deployment row at the launch epoch."""
    postgres_db.execute(
        "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret) "
        "VALUES (%s, %s, 'fence-test-secret')",
        (deployment_token(), LAUNCH_EPOCH),
    )
    return postgres_db


def _runner_pool(owner: PostgresHubDatabase) -> PostgresHubDatabase:
    return PostgresHubDatabase(owner.conninfo, runtime_role=RUNTIME_ROLE, lifecycle="runner")


@pytest.fixture
def armed(
    owner: PostgresHubDatabase, monkeypatch: pytest.MonkeyPatch
) -> Iterator[PostgresHubDatabase]:
    monkeypatch.setattr(write_fence, "_armed_epoch", None)
    write_fence.arm(LAUNCH_EPOCH)
    db = _runner_pool(owner)
    try:
        yield db
    finally:
        db.close()


@pytest.fixture
def dormant(owner: PostgresHubDatabase) -> Iterator[PostgresHubDatabase]:
    assert write_fence.armed_epoch() is None
    db = _runner_pool(owner)
    try:
        yield db
    finally:
        db.close()


@pytest.fixture
def statements(monkeypatch: pytest.MonkeyPatch) -> list[str]:
    """Every statement text this test's own thread sends through a psycopg cursor."""
    sent: list[str] = []
    caller = threading.get_ident()
    execute = psycopg.Cursor.execute

    def recording(self: psycopg.Cursor[Any], query: Any, *args: Any, **kwargs: Any) -> Any:
        if threading.get_ident() == caller:
            sent.append(query if isinstance(query, str) else repr(query))
        return execute(self, query, *args, **kwargs)

    monkeypatch.setattr(psycopg.Cursor, "execute", recording)
    return sent


def _business(sent: list[str]) -> list[str]:
    """Drop the runtime-role checkout check, which every checkout of the pool runs."""
    return [text for text in sent if text != "SELECT current_user"]


def _barrier(owner: PostgresHubDatabase) -> psycopg.Connection[tuple[Any, ...]]:
    """A gate stand-in: a transaction holding the fence key exclusively."""
    gate: psycopg.Connection[tuple[Any, ...]] = psycopg.connect(owner.conninfo)
    gate.execute("SELECT pg_advisory_xact_lock(%s)", (terminal_fence_key(),))
    return gate


def _wait_until_queued(gate: psycopg.Connection[tuple[Any, ...]]) -> None:
    """Return once another backend waits on the fence key behind the gate."""
    key = terminal_fence_key() & 0xFFFFFFFFFFFFFFFF
    deadline = time.monotonic() + QUEUE_WAIT_SECONDS
    while time.monotonic() < deadline:
        row = gate.execute(
            "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND NOT granted "
            "AND database = (SELECT oid FROM pg_database WHERE datname = current_database()) "
            "AND classid = %s AND objid = %s AND objsubid = 1",
            (key >> 32, key & 0xFFFFFFFF),
        ).fetchone()
        if row is not None and row[0] > 0:
            return
        time.sleep(0.01)
    raise AssertionError("the runner pool never queued on the fence key")


def _in_thread(work: Callable[[], object]) -> tuple[threading.Thread, list[BaseException]]:
    errors: list[BaseException] = []

    def run() -> None:
        try:
            work()
        except BaseException as exc:
            errors.append(exc)

    thread = threading.Thread(target=run)
    thread.start()
    return thread, errors


def test_the_prelude_text_is_the_shared_contract() -> None:
    contract = json.loads(CONTRACT.read_text(encoding="utf-8"))

    assert contract == {
        "purpose": write_fence.FENCE_PURPOSE,
        "lock": LOCK_SQL,
        "epoch": EPOCH_SQL,
    }
    assert WriteFence(LAUNCH_EPOCH, deployment_token()).key == terminal_fence_key()


@pytest.mark.parametrize("text", ["0", "7", str(2**63 - 1)])
def test_a_launch_epoch_is_plain_decimal_bigint(text: str) -> None:
    assert write_fence.parse_epoch(text) == int(text)


@pytest.mark.parametrize(
    "text", [None, "", " 7", "7 ", "+7", "-1", "1_0", "7a", "0x7", "٧", str(2**63)]
)
def test_any_other_launch_epoch_is_refused(text: str | None) -> None:
    with pytest.raises(ValueError, match=write_fence.EPOCH_ENV):
        write_fence.parse_epoch(text)


def test_an_armed_epoch_is_never_replaced(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(write_fence, "_armed_epoch", None)
    write_fence.arm(LAUNCH_EPOCH)
    write_fence.arm(LAUNCH_EPOCH)

    with pytest.raises(RuntimeError, match="already armed"):
        write_fence.arm(LAUNCH_EPOCH + 1)
    assert write_fence.armed_epoch() == LAUNCH_EPOCH


def _stale_over_an_outage() -> StaleDeploymentAuthority:
    try:
        raise psycopg.OperationalError("terminating connection due to administrator command")
    except psycopg.OperationalError:
        try:
            raise StaleDeploymentAuthority("launched at 41, found 42")
        except StaleDeploymentAuthority as stale:
            return stale


def _chain(stale: StaleDeploymentAuthority) -> RuntimeError:
    wrapped = RuntimeError("task write failed")
    wrapped.__cause__ = stale
    return wrapped


@pytest.mark.parametrize(
    "error",
    [
        StaleDeploymentAuthority("launched at 41, found 42"),
        _chain(StaleDeploymentAuthority("launched at 41, found 42")),
        _stale_over_an_outage(),
    ],
    ids=["bare", "wrapped", "over-an-outage"],
)
def test_stale_authority_is_never_a_pool_outage(error: BaseException) -> None:
    assert is_pool_unavailable(error) is False


@pytest.mark.parametrize("kind", sorted(WRITES))
def test_an_armed_pool_writes_at_its_epoch_and_refuses_after_a_bump(
    armed: PostgresHubDatabase,
    owner: PostgresHubDatabase,
    sample_project: dict[str, Any],
    kind: str,
) -> None:
    WRITES[kind](armed, sample_project["id"])
    assert _written(owner, kind) == 1

    _bump(owner)

    with pytest.raises(StaleDeploymentAuthority, match=f"launched at epoch {LAUNCH_EPOCH}"):
        WRITES[kind](armed, sample_project["id"])
    assert _written(owner, kind) == 1


@pytest.mark.parametrize("kind", sorted(WRITES))
def test_a_write_queued_behind_the_gate_reads_the_epoch_after_the_grant(
    armed: PostgresHubDatabase,
    owner: PostgresHubDatabase,
    sample_project: dict[str, Any],
    kind: str,
) -> None:
    # Warm the pool so the queued write is a checkout, not a connection open.
    armed.fetchone("SELECT 1 AS one")
    gate = _barrier(owner)
    try:
        thread, errors = _in_thread(lambda: WRITES[kind](armed, sample_project["id"]))
        _wait_until_queued(gate)
        gate.execute(
            "UPDATE deployment_runtime SET fencing_epoch = fencing_epoch + 1 "
            "WHERE deployment_token = %s",
            (deployment_token(),),
        )
        gate.commit()
        thread.join(QUEUE_WAIT_SECONDS)
    finally:
        gate.close()

    assert not thread.is_alive()
    assert len(errors) == 1 and isinstance(errors[0], StaleDeploymentAuthority), errors
    assert _written(owner, kind) == 0


def test_a_transaction_past_its_epoch_read_holds_the_gate_until_it_ends(
    armed: PostgresHubDatabase, owner: PostgresHubDatabase
) -> None:
    with psycopg.connect(owner.conninfo) as gate:
        gate.execute("SET lock_timeout = '100ms'")
        with armed.transaction() as txn:
            txn.execute("SELECT 1 AS one")
            with pytest.raises(psycopg.errors.LockNotAvailable):
                gate.execute("SELECT pg_advisory_xact_lock(%s)", (terminal_fence_key(),))
            gate.rollback()
        gate.execute("SELECT pg_advisory_xact_lock(%s)", (terminal_fence_key(),))
        gate.rollback()


def test_a_pool_armed_before_ready_refuses_its_first_mutation_after_a_bump(
    owner: PostgresHubDatabase,
    sample_project: dict[str, Any],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr(write_fence, "_armed_epoch", None)
    write_fence.arm(LAUNCH_EPOCH)
    db = _runner_pool(owner)
    try:
        _bump(owner)
        with pytest.raises(StaleDeploymentAuthority):
            _create_task(db, sample_project["id"])
    finally:
        db.close()
    assert _written(owner, "task") == 0


def test_an_idle_connection_opened_before_the_bump_is_refused(
    owner: PostgresHubDatabase,
    sample_project: dict[str, Any],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr(write_fence, "_armed_epoch", None)
    write_fence.arm(LAUNCH_EPOCH)
    db = PostgresHubDatabase(
        owner.conninfo,
        pool_config=PostgresPoolConfig(min_size=1, max_size=1),
        runtime_role=RUNTIME_ROLE,
        lifecycle="runner",
    )
    try:
        before = db.fetchone("SELECT pg_backend_pid() AS pid")
        _bump(owner)
        with pytest.raises(StaleDeploymentAuthority):
            _create_task(db, sample_project["id"])
        with db._pool.connection() as conn:
            after = conn.execute("SELECT pg_backend_pid() AS pid").fetchone()
    finally:
        db.close()

    assert before is not None and after is not None and before["pid"] == after["pid"]
    assert _written(owner, "task") == 0


def test_an_armed_transaction_opens_with_the_prelude_and_nests_without_it(
    armed: PostgresHubDatabase, statements: list[str]
) -> None:
    with armed.transaction() as outer:
        outer.execute("SELECT 1 AS outer_one")
        with armed.transaction() as inner:
            inner.execute("SELECT 2 AS inner_two")

    assert _business(statements) == [*PRELUDE, "SELECT 1 AS outer_one", "SELECT 2 AS inner_two"]


def test_an_armed_lone_statement_takes_the_guarded_transaction(
    armed: PostgresHubDatabase, statements: list[str]
) -> None:
    armed.fetchone("SELECT 1 AS one")

    assert _business(statements) == [*PRELUDE, "SELECT 1 AS one"]


def test_a_dormant_pool_sends_no_extra_statement(
    dormant: PostgresHubDatabase, statements: list[str]
) -> None:
    dormant.fetchone("SELECT 1 AS one")
    with dormant.transaction() as txn:
        txn.execute("SELECT 2 AS two")
    with dormant.bounded_transaction(repeatable_read_read_only=True) as txn:
        txn.execute("SELECT 3 AS three")

    sent = _business(statements)
    assert not set(PRELUDE) & set(sent)
    assert "SELECT 1 AS one" in sent and "SELECT 2 AS two" in sent


def test_an_independent_pool_is_never_armed(
    owner: PostgresHubDatabase, monkeypatch: pytest.MonkeyPatch, statements: list[str]
) -> None:
    monkeypatch.setattr(write_fence, "_armed_epoch", None)
    write_fence.arm(LAUNCH_EPOCH)
    db = PostgresHubDatabase(owner.conninfo, runtime_role=RUNTIME_ROLE)
    try:
        with db.transaction() as txn:
            txn.execute("SELECT 1 AS one")
    finally:
        db.close()

    assert _business(statements) == ["SELECT 1 AS one"]


def test_the_read_only_snapshot_sets_its_isolation_first_and_skips_the_prelude(
    armed: PostgresHubDatabase, statements: list[str]
) -> None:
    with pytest.raises(psycopg.errors.ReadOnlySqlTransaction):
        with armed.bounded_transaction(repeatable_read_read_only=True) as txn:
            row = txn.execute("SELECT current_setting('transaction_isolation') AS iso").fetchone()
            assert row is not None and row["iso"] == "repeatable read"
            txn.execute("UPDATE deployment_runtime SET fencing_epoch = fencing_epoch")

    sent = _business(statements)
    assert sent[0] == "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY"
    assert not set(PRELUDE) & set(sent)


def _isolation(row: Any) -> tuple[str, str]:
    assert row is not None
    return str(row["iso"]), str(row["ro"])


ISOLATION_PROBE = (
    "SELECT current_setting('transaction_isolation') AS iso, "
    "current_setting('transaction_read_only') AS ro"
)


def test_an_armed_pool_reads_a_configuration_snapshot(
    armed: PostgresHubDatabase, statements: list[str]
) -> None:
    ConfigRepository(armed).read(resolve_secrets=False)

    sent = _business(statements)
    assert sent[0] == READ_ONLY_SNAPSHOT_SQL
    assert not set(PRELUDE) & set(sent)
    assert not any("timeout" in text for text in sent), "the read gains no bound"


def test_an_armed_pool_holds_a_task_read_snapshot(
    armed: PostgresHubDatabase, sample_project: dict[str, Any]
) -> None:
    with task_read_snapshot(armed) as txn:
        assert _isolation(txn.execute(ISOLATION_PROBE).fetchone()) == ("repeatable read", "on")
        assert LocalTaskManager(armed).list_tasks(project_id=sample_project["id"]) == []


@pytest.mark.parametrize("fixture", ["armed", "dormant"])
def test_a_snapshot_never_joins_an_open_transaction(
    request: pytest.FixtureRequest, fixture: str
) -> None:
    db: PostgresHubDatabase = request.getfixturevalue(fixture)
    with db.transaction() as txn:
        with pytest.raises(RuntimeError, match="open transaction"):
            with db.bounded_transaction(repeatable_read_read_only=True):
                pass
        assert _isolation(txn.execute(ISOLATION_PROBE).fetchone()) == ("read committed", "off")


# The epoch read is fresh only under READ COMMITTED, whatever the connection defaults to.


@pytest.fixture
def repeatable_read(owner: PostgresHubDatabase) -> str:
    """The hub's conninfo with a session default of REPEATABLE READ."""
    options = conninfo_to_dict(owner.conninfo).get("options") or ""
    return make_conninfo(
        owner.conninfo,
        options=f"{options} -c default_transaction_isolation=repeatable\\ read".strip(),
    )


@pytest.fixture
def armed_repeatable_read(
    repeatable_read: str, monkeypatch: pytest.MonkeyPatch
) -> Iterator[PostgresHubDatabase]:
    monkeypatch.setattr(write_fence, "_armed_epoch", None)
    write_fence.arm(LAUNCH_EPOCH)
    db = PostgresHubDatabase(repeatable_read, runtime_role=RUNTIME_ROLE, lifecycle="runner")
    try:
        yield db
    finally:
        db.close()


def test_a_queued_write_refuses_under_a_repeatable_read_default(
    armed_repeatable_read: PostgresHubDatabase,
    owner: PostgresHubDatabase,
    sample_project: dict[str, Any],
) -> None:
    db = armed_repeatable_read
    db.fetchone("SELECT 1 AS one")
    gate = _barrier(owner)
    try:
        thread, errors = _in_thread(lambda: _create_task(db, sample_project["id"]))
        _wait_until_queued(gate)
        gate.execute(
            "UPDATE deployment_runtime SET fencing_epoch = fencing_epoch + 1 "
            "WHERE deployment_token = %s",
            (deployment_token(),),
        )
        gate.commit()
        thread.join(QUEUE_WAIT_SECONDS)
    finally:
        gate.close()

    assert not thread.is_alive()
    assert len(errors) == 1 and isinstance(errors[0], StaleDeploymentAuthority), errors
    assert _written(owner, "task") == 0


def test_every_pool_transaction_is_read_committed_once_armed(
    armed_repeatable_read: PostgresHubDatabase,
) -> None:
    with armed_repeatable_read.transaction() as txn:
        plain = _isolation(txn.execute(ISOLATION_PROBE).fetchone())
    with armed_repeatable_read.bounded_transaction() as txn:
        bounded = _isolation(txn.execute(ISOLATION_PROBE).fetchone())
    with armed_repeatable_read.bounded_transaction(repeatable_read_read_only=True) as txn:
        snapshot = _isolation(txn.execute(ISOLATION_PROBE).fetchone())

    assert plain == bounded == ("read committed", "off")
    assert snapshot == ("repeatable read", "on")


async def test_every_dedicated_guarded_transaction_is_read_committed(
    armed_repeatable_read: PostgresHubDatabase, repeatable_read: str
) -> None:
    route = _route(armed_repeatable_read, "isolation")
    probe = "SELECT current_setting('transaction_isolation') AS iso"

    async def observe(connection: psycopg.AsyncConnection[Any], _remaining: float = 0) -> str:
        row = await (await connection.execute(probe)).fetchone()
        assert row is not None
        return str(row["iso"] if isinstance(row, dict) else row[0])

    bounded = await run_bounded_db(
        observe, conninfo=repeatable_read, deadline_seconds=RAW_DEADLINE_SECONDS, route=route
    )
    async with memory_row_session(
        repeatable_read, str(uuid.uuid4()), timeout_seconds=RAW_DEADLINE_SECONDS, route=route
    ) as connection:
        memory = await _run_sql_slice(connection, RAW_DEADLINE_SECONDS, observe, route.fence)
    with psycopg.connect(repeatable_read, autocommit=True) as conn:
        assert conn.execute(probe).fetchone() == ("repeatable read",)
        with write_fence.guarded(conn, route.fence):
            guarded = conn.execute(probe).fetchone()

    assert (bounded, memory, guarded) == ("read committed", "read committed", ("read committed",))


def test_a_bounded_transaction_bounds_its_prelude(
    armed: PostgresHubDatabase, owner: PostgresHubDatabase, statements: list[str]
) -> None:
    gate = _barrier(owner)
    try:
        started = time.monotonic()
        with pytest.raises(psycopg.errors.LockNotAvailable):
            with armed.bounded_transaction(statement_timeout_ms=5_000, lock_timeout_ms=200):
                pass
        assert time.monotonic() - started < 5.0
    finally:
        gate.close()

    sent = _business(statements)
    lock_at = sent.index(LOCK_SQL)
    assert any("SET LOCAL lock_timeout" in text for text in sent[:lock_at])


def test_a_refused_write_is_not_classified_as_an_outage(
    armed: PostgresHubDatabase, owner: PostgresHubDatabase
) -> None:
    _bump(owner)

    with pytest.raises(StaleDeploymentAuthority) as refused:
        armed.execute("UPDATE deployment_runtime SET fencing_epoch = fencing_epoch")

    assert is_pool_unavailable(refused.value) is False


# Dedicated worker connections outside the pool.


def _route(db: PostgresHubDatabase, purpose: str) -> write_fence.RawRoute:
    route = write_fence.raw_route(db, purpose)
    assert route.application_name == f"{db.application_name}-{purpose}"
    assert route.application_name.startswith(f"gobby-hub-{deployment_token()}-")
    return route


async def _bounded_write(owner: PostgresHubDatabase, route: write_fence.RawRoute) -> str:
    async def work(connection: psycopg.AsyncConnection[Any], _remaining: float) -> str:
        await connection.execute(
            "UPDATE deployment_runtime SET grant_signing_secret = 'bounded-write' "
            "WHERE deployment_token = %s",
            (deployment_token(),),
        )
        cursor = await connection.execute("SELECT current_setting('application_name')")
        row = await cursor.fetchone()
        assert row is not None
        return str(row[0])

    return await run_bounded_db(
        work, conninfo=owner.conninfo, deadline_seconds=RAW_DEADLINE_SECONDS, route=route
    )


def _secret(owner: PostgresHubDatabase) -> str:
    row = owner.fetchone(
        "SELECT grant_signing_secret AS s FROM deployment_runtime WHERE deployment_token = %s",
        (deployment_token(),),
    )
    assert row is not None
    return str(row["s"])


async def test_a_bounded_worker_write_is_hub_named_and_fenced(
    armed: PostgresHubDatabase, owner: PostgresHubDatabase
) -> None:
    route = _route(armed, "model-metadata")

    assert await _bounded_write(owner, route) == route.application_name
    assert _secret(owner) == "bounded-write"

    owner.execute(
        "UPDATE deployment_runtime SET grant_signing_secret = 'fence-test-secret', "
        "fencing_epoch = fencing_epoch + 1 WHERE deployment_token = %s",
        (deployment_token(),),
    )
    with pytest.raises(StaleDeploymentAuthority):
        await _bounded_write(owner, route)
    assert _secret(owner) == "fence-test-secret"


async def test_a_read_only_bounded_read_cannot_write(owner: PostgresHubDatabase) -> None:
    async def work(connection: psycopg.AsyncConnection[Any], _remaining: float) -> None:
        await connection.execute("UPDATE deployment_runtime SET fencing_epoch = fencing_epoch")

    with pytest.raises(psycopg.errors.ReadOnlySqlTransaction):
        await run_bounded_db(
            work, conninfo=owner.conninfo, deadline_seconds=RAW_DEADLINE_SECONDS, read_only=True
        )


async def test_a_memory_row_slice_is_hub_named_and_fenced(
    armed: PostgresHubDatabase, owner: PostgresHubDatabase
) -> None:
    route = _route(armed, "memory")

    async def name(connection: psycopg.AsyncConnection[Any]) -> str:
        cursor = await connection.execute("SELECT current_setting('application_name')")
        row = await cursor.fetchone()
        assert row is not None
        return str(row[0])

    async with memory_row_session(
        owner.conninfo, str(uuid.uuid4()), timeout_seconds=RAW_DEADLINE_SECONDS, route=route
    ) as connection:
        named = await _run_sql_slice(connection, RAW_DEADLINE_SECONDS, name, route.fence)
        assert named == route.application_name
        _bump(owner)
        with pytest.raises(StaleDeploymentAuthority):
            await _run_sql_slice(connection, RAW_DEADLINE_SECONDS, name, route.fence)


@pytest.fixture
def probe_index(owner: PostgresHubDatabase) -> str:
    owner.execute("CREATE TABLE fence_probe (id integer)")
    owner.execute("CREATE INDEX fence_probe_idx ON fence_probe (id)")
    row = owner.fetchone("SELECT current_schema() AS s")
    assert row is not None
    return f"{row['s']}.fence_probe_idx"


def _bm25_repair(
    owner: PostgresHubDatabase,
    probe_index: str,
    route: write_fence.RawRoute,
    monkeypatch: pytest.MonkeyPatch,
) -> tuple[dict[str, Any], list[dict[str, Any]]]:
    """Repair one real index the verifier reports damaged, recording each connect."""
    reports = iter(["damaged", "healthy"])
    connects: list[dict[str, Any]] = []
    connect = psycopg.connect

    def verify(_conn: object) -> dict[str, Any]:
        state = next(reports)
        return {"healthy": state == "healthy", "indexes": [{"name": probe_index, "state": state}]}

    def recording(conninfo: str, **kwargs: Any) -> psycopg.Connection[Any]:
        connects.append(kwargs)
        return connect(conninfo, **kwargs)

    monkeypatch.setattr(bm25_health, "verify_bm25_indexes", verify)
    monkeypatch.setattr(bm25_health, "_acquire_repair_lock", lambda *_a, **_kw: True)
    monkeypatch.setattr("gobby.code_index.bm25_health.psycopg.connect", recording)
    status = bm25_health.repair_bm25_indexes(owner.conninfo, timeout_seconds=5, route=route)
    return status, connects


def test_a_bm25_repair_reindexes_in_a_guarded_transaction(
    armed: PostgresHubDatabase,
    owner: PostgresHubDatabase,
    probe_index: str,
    monkeypatch: pytest.MonkeyPatch,
    statements: list[str],
) -> None:
    route = _route(armed, "bm25-repair")

    status, connects = _bm25_repair(owner, probe_index, route, monkeypatch)

    assert status["indexes"][0]["repaired"] is True
    assert [kwargs.get("application_name") for kwargs in connects] == [route.application_name]
    reindex_at = next(i for i, text in enumerate(statements) if "REINDEX" in text)
    assert statements[reindex_at - len(PRELUDE) : reindex_at] == list(PRELUDE)


def test_a_bm25_repair_after_a_bump_refuses(
    armed: PostgresHubDatabase,
    owner: PostgresHubDatabase,
    probe_index: str,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    route = _route(armed, "bm25-repair")
    _bump(owner)

    with pytest.raises(StaleDeploymentAuthority):
        _bm25_repair(owner, probe_index, route, monkeypatch)


def test_the_oauth_lock_connection_is_hub_named(armed: PostgresHubDatabase) -> None:
    store = SimpleNamespace(db=armed)

    conninfo = conninfo_for_store(store)

    assert conninfo is not None
    assert conninfo_to_dict(conninfo)["application_name"] == f"{armed.application_name}-oauth-lock"


# The production entry points that build each dedicated route from the worker's database.


def _model_rows(owner: PostgresHubDatabase) -> list[str]:
    return [str(row["model"]) for row in owner.fetchall("SELECT model FROM model_metadata")]


async def test_model_metadata_replace_refuses_after_a_bump(
    armed: PostgresHubDatabase, owner: PostgresHubDatabase
) -> None:
    def model(model_id: str) -> ModelInfo:
        return ModelInfo(id=model_id, name=model_id, context_length=1000, max_completion_tokens=100)

    assert await replace_model_metadata_async(armed, [model("fence/before")]) == 1
    before = _model_rows(owner)
    _bump(owner)

    with pytest.raises(StaleDeploymentAuthority):
        await replace_model_metadata_async(armed, [model("fence/after")])
    assert _model_rows(owner) == before


class _Crossrefs:
    def __init__(self) -> None:
        self.rebuilt: list[str] = []

    async def rebuild_for_memory(
        self, memory: Memory, _threshold: object, _max_links: object, *, connection: object
    ) -> int:
        self.rebuilt.append(memory.id)
        return 0


def _memory_host(armed: PostgresHubDatabase) -> tuple[recon.ReconciliationHost, _Crossrefs]:
    crossrefs = _Crossrefs()
    host = SimpleNamespace(storage=LocalMemoryManager(armed), _crossref_service=crossrefs)
    return cast(recon.ReconciliationHost, host), crossrefs


def _memory(owner: PostgresHubDatabase, project_id: str, *, hidden: bool = False) -> Memory:
    memory = LocalMemoryManager(owner).create_memory("fenced entry memory", project_id)
    if hidden:
        owner.execute("UPDATE memories SET deleted_at = now() WHERE id = %s", (memory.id,))
    return memory


async def test_a_crossref_rebuild_refuses_after_a_bump(
    armed: PostgresHubDatabase, owner: PostgresHubDatabase, sample_project: dict[str, Any]
) -> None:
    host, crossrefs = _memory_host(armed)
    memory = _memory(owner, sample_project["id"])

    assert await recon.rebuild_crossrefs_for_memory(host, memory) == 0
    assert crossrefs.rebuilt == [memory.id]
    _bump(owner)

    with pytest.raises(StaleDeploymentAuthority):
        await recon.rebuild_crossrefs_for_memory(host, memory)
    assert crossrefs.rebuilt == [memory.id]


async def test_a_hidden_purge_deletes_nothing_after_a_bump(
    armed: PostgresHubDatabase,
    owner: PostgresHubDatabase,
    sample_project: dict[str, Any],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    host, _ = _memory_host(armed)
    deleted: list[str] = []

    async def delete_artifacts(_host: object, memory_id: str, *_args: object) -> None:
        deleted.append(memory_id)

    monkeypatch.setattr(recon, "_delete_artifacts", delete_artifacts)
    first = _memory(owner, sample_project["id"], hidden=True)
    await recon.purge_secondary_indices(host, first.id, require_hidden=True)
    assert deleted == [first.id]

    second = _memory(owner, sample_project["id"], hidden=True)
    _bump(owner)
    # The purge logs and swallows its failure, so the refusal shows as nothing deleted.
    await recon.purge_secondary_indices(host, second.id, require_hidden=True)
    assert deleted == [first.id]


# Effects outside the database. A re-read just before one narrows the window in which a
# replaced worker can still run it. It does not close the window.


async def test_a_landing_moves_no_ref_after_a_bump(
    armed: PostgresHubDatabase,
    owner: PostgresHubDatabase,
    sample_project: dict[str, Any],
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    case = make_landing_case(owner, sample_project, tmp_path)
    sha = case.candidate("lane", {"docs/change.md": "land me"})
    task = case.reviewed(sha)
    lander = case.manager_for(task)
    case.db = armed
    frozen = land_commit._landing_frozen

    def bump_then_read(*args: Any) -> bool:
        # The landing's last step before its git work that can touch the hub.
        _bump(owner)
        return frozen(*args)

    monkeypatch.setattr(land_commit, "_landing_frozen", bump_then_read)

    with pytest.raises(StaleDeploymentAuthority):
        await case.land(task, sha, caller=lander)
    assert case.git("rev-parse", "trunk") == case.base


async def test_an_oauth_refresh_posts_no_token_request_after_a_bump(
    armed: PostgresHubDatabase,
    owner: PostgresHubDatabase,
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    config = MCPServerConfig(
        name="fenced",
        project_id=GLOBAL_PROJECT_ID,
        url="https://fenced.example/mcp",
        transport="http",
    )
    now = time.time()
    store = SecretStore(armed, gobby_home=tmp_path)
    seeded = MCPOAuthStorage(store, config)
    seeded.state.tokens = OAuthToken(
        access_token="old-access", token_type="Bearer", refresh_token="old-refresh"
    )
    seeded.state.client = OAuthClientInformationFull(
        client_id="client", redirect_uris=[AnyUrl("http://127.0.0.1:9/callback")]
    )
    seeded.state.expires_at = now + 300
    await seeded.save()
    lock = oauth_keepalive.oauth_server_lock
    requests: list[str] = []

    @asynccontextmanager
    async def bump_under_lock(name: str, conninfo: str) -> AsyncIterator[None]:
        async with lock(name, conninfo):
            _bump(owner)
            yield

    def respond(request: httpx2.Request) -> httpx2.Response:
        requests.append(str(request.url))
        return httpx2.Response(500)

    monkeypatch.setattr(oauth_keepalive, "oauth_server_lock", bump_under_lock)

    with pytest.raises(StaleDeploymentAuthority):
        await oauth_keepalive.refresh_server_if_due(
            config, store, now=now, transport=httpx2.MockTransport(respond)
        )
    assert requests == []
