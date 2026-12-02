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
from collections.abc import Callable, Iterator
from pathlib import Path
from typing import Any

import psycopg
import pytest

from gobby.config.postgres_pool import PostgresPoolConfig
from gobby.deployment import deployment_token
from gobby.storage.agents._lifecycle import terminal_fence_key
from gobby.storage.hub import write_fence
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.hub.postgres_pool import is_pool_unavailable
from gobby.storage.hub.write_fence import (
    EPOCH_SQL,
    LOCK_SQL,
    StaleDeploymentAuthority,
    WriteFence,
)
from gobby.storage.memories import LocalMemoryManager
from gobby.storage.tasks import LocalTaskManager

pytestmark = pytest.mark.integration

REPO_ROOT = Path(__file__).resolve().parents[3]
CONTRACT = REPO_ROOT / "crates" / "gcore" / "assets" / "write_fence.json"
RUNTIME_ROLE = "gobby_daemon_runtime"
LAUNCH_EPOCH = 41
# Bounds the wait for the pool's lock request to queue behind the test's barrier.
QUEUE_WAIT_SECONDS = 30.0
PRELUDE = (LOCK_SQL, EPOCH_SQL)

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
def armed(owner: PostgresHubDatabase, monkeypatch: pytest.MonkeyPatch) -> Iterator[PostgresHubDatabase]:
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
