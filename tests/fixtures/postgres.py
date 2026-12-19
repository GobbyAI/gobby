"""Database-per-worker pytest fixtures for PostgresHubDatabase tests.

Per-worker isolation without per-session container churn: each xdist worker
gets its own Postgres database inside the shared test container; per-test
isolation is achieved by resetting mutable rows back to the canonical seed
captured once when the worker's schema was first migrated.

The reset-based approach is intentional. A single outer savepoint is not
sufficient once the runtime uses pooled connections — work can commit on a
different connection and bypass that savepoint entirely. Resetting the worker
schema gives real isolation without constraining production code to a
single-connection model.
"""

from __future__ import annotations

import contextlib
import getpass
import inspect
import logging
import os
import re
import time
import uuid
from collections.abc import Iterator, Mapping
from pathlib import Path
from typing import Any
from urllib.parse import urlsplit, urlunsplit

import psycopg
import pytest
from psycopg import sql
from psycopg.conninfo import conninfo_to_dict, make_conninfo
from psycopg.types.json import Jsonb

from gobby.runner_maintenance.storage_hygiene import sweep_orphaned_test_schemas
from gobby.storage import schema_contract
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.managed_credential_types import auth_schema_for
from gobby.storage.schema_contract import apply_schema, gdaemon_available
from gobby.utils.env import is_test_protect_enabled
from gobby.utils.machine_id import get_machine_id
from tests.fixtures.hub_guard import reap_orphaned_principal_roles
from tests.fixtures.shared_hub import shared_hub_lock_waits

_POSTGRES_IDENTIFIER_MAX_BYTES = 63
_DEFAULT_POSTGRES_PORT = "5432"
_TEST_SCHEMA_PREFIX = "gobby_test_"
_WORKER_SCHEMA = "gobby_test_worker"
_TEMPLATE_ACL_SQL = (
    Path(__file__).resolve().parents[2] / "crates/gtest-support/src/template_database_acl.sql"
).read_text(encoding="utf-8")
# Per-process test databases: isolated_test_database's gobby_test_<pid>_<12 hex> and
# test_postgres_safety's gobby_sweep_test_<pid>_<8 hex>. Exactly one PID group matches.
# PID 0 names a process group, and seven digits cover Linux's 4194304 pid_max without
# overflowing os.kill.
_PROCESS_DATABASE_NAME = re.compile(
    r"gobby_test_([1-9][0-9]{0,6})_[0-9a-f]{12}|gobby_sweep_test_([1-9][0-9]{0,6})_[0-9a-f]{8}"
)


def _test_schema_created_epoch(schema_name: str) -> int | None:
    parts = schema_name.split("_")
    if len(parts) != 6 or parts[:2] != ["gobby", "test"]:
        return None
    created_epoch, process_id, worker_label, nonce = parts[2:]
    if not created_epoch.isascii() or not created_epoch.isdigit():
        return None
    if not process_id.isascii() or not process_id.isdigit():
        return None
    if not worker_label or not nonce:
        return None
    return int(created_epoch)


# Reserved machine-id namespaces seeded into every worker schema's canonical
# snapshot; fixtures attribute sessions to these ids to satisfy the
# sessions.machine_id -> machines(id) FK. Tests asserting machines-table
# contents must exclude both prefixes. The legacy 20-prefix predates the
# identity cutover and is still what most session tests pin.
TEST_MACHINE_ID_PREFIX = "21000000-0000-4000-8000-"
LEGACY_TEST_MACHINE_ID_PREFIX = "20000000-0000-4000-8000-"
TEST_USER_ID = "20000000-0000-4000-8000-000000000001"
TEST_USER_NAME = "Gobby Test User"
TEST_USER_EMAIL = "test-user@gobby.local"
TEST_USER_PASSWORD = "test-password"
TEST_USER_PASSWORD_HASH = (
    "$argon2id$v=19$m=65536,t=3,p=4$Z29iYnktdGVzdC1zYWx0IQ$"
    "a0t+5elAO+H9L/acbECK+32i6gZTZeKfT221qJhLLjM"
)
_LOOPBACK_HOSTS = frozenset({"", "localhost", "127.0.0.1", "::1"})
_TEST_DSN_REQUIRED = (
    "DATABASE_URL must point at an isolated PostgreSQL test database; start one with "
    "`docker compose -f docker-compose.test.yml up -d postgres-test`."
)
# The managed hub's install defaults (DEFAULT_POSTGRES_PORT and DEFAULT_POSTGRES_DB in
# gobby.cli.installers.postgres), refused even on a machine with no bootstrap.
_LIVE_HUB_DEFAULT_IDENTITY = ("localhost", "60891", "gobby")
# Plugin import precedes pytest_configure's HOME/GOBBY_HOME isolation. The harness
# supplies identity-only conninfo here; never discover it from operator files.
_OPERATOR_HUB_DATABASE_URL = os.environ.get("GOBBY_TEST_OPERATOR_DATABASE_URL", "")
# psycopg connect() options that are not libpq connection parameters.
_CONNECT_OPTIONS = frozenset(
    {"autocommit", "prepare_threshold", "context", "row_factory", "cursor_factory"}
)
_refused_hub_identities: set[tuple[str, str, str]] = set()


class LiveHubConnectionRefused(RuntimeError):
    """A test tried to reach the live hub's coordinates."""


# Teardown deletes rows and drops schemas. A transaction a test leaves open
# would block that teardown forever at 0% CPU (#25645).
TEARDOWN_LOCK_TIMEOUT = "30s"


class TeardownLockWait(RuntimeError):
    """Teardown gave up waiting for a lock another backend holds."""


def _lock_holders(conn: psycopg.Connection[Any], schema: str) -> str:
    rows = conn.execute(
        """
        SELECT DISTINCT activity.pid, activity.application_name, activity.state,
               lock.mode, relation.relname, left(activity.query, 200)
        FROM pg_locks AS lock
        JOIN pg_stat_activity AS activity ON activity.pid = lock.pid
        JOIN pg_class AS relation ON relation.oid = lock.relation
        JOIN pg_namespace AS namespace ON namespace.oid = relation.relnamespace
        WHERE lock.granted AND namespace.nspname = %s AND lock.pid <> pg_backend_pid()
        ORDER BY activity.pid, relation.relname
        """,
        (schema,),
    ).fetchall()
    return "; ".join(
        f"pid {pid} ({application or 'no application_name'}, {state}) holds {mode} "
        f"on {relation}, last query: {query}"
        for pid, application, state, mode, relation, query in rows
    )


@contextlib.contextmanager
def _bounded_lock_waits(conn: psycopg.Connection[Any], schema: str) -> Iterator[None]:
    """Fail a teardown lock wait after TEARDOWN_LOCK_TIMEOUT, naming the holders."""
    conn.execute("SELECT set_config('lock_timeout', %s, false)", (TEARDOWN_LOCK_TIMEOUT,))
    try:
        yield
    except psycopg.errors.LockNotAvailable as exc:
        holders = _lock_holders(conn, schema) or "none still visible"
        raise TeardownLockWait(
            f"Teardown of test schema {schema} waited {TEARDOWN_LOCK_TIMEOUT} for a lock. "
            f"Holders: {holders}"
        ) from exc


_ISOLATED_SCHEMA_APPLICATION_PREFIX = "gobby-isolated-schema-"
_SCHEMA_BOOKKEEPING_TABLES = frozenset({"schema_migrations"})
_CANONICAL_TABLES_BY_SCHEMA: dict[str, frozenset[str]] = {}
_PROBE_TABLE_NAMES = (
    "ambient_items",
    "manager_surface_items",
)


def _schema_looks_test_only(schema: str) -> bool:
    return schema.startswith(_TEST_SCHEMA_PREFIX)


def _enforce_safe_test_schema(schema: str) -> None:
    if os.environ.get("GOBBY_TEST_PROTECT") != "1":
        return
    if _schema_looks_test_only(schema):
        return
    pytest.fail(
        "Refusing to run PostgreSQL tests outside a gobby_test_* schema while GOBBY_TEST_PROTECT=1."
    )


def _adapt_seed_value(value: Any) -> Any:
    if isinstance(value, dict | list):
        return Jsonb(value)
    return value


def _adapt_seed_rows(rows: list[tuple[Any, ...]]) -> list[tuple[Any, ...]]:
    return [tuple(_adapt_seed_value(value) for value in row) for row in rows]


logger = logging.getLogger(__name__)


def _dsn_identity(url: str) -> tuple[str, str, str] | None:
    """Return the (host, port, dbname) a DSN resolves to, or None if unparseable.

    Missing fields fall back the way libpq fills them: PG* environment, then defaults.
    """
    try:
        fields = conninfo_to_dict(url)
    except psycopg.Error:
        return None
    env = os.environ
    host = str(
        fields.get("hostaddr")
        or env.get("PGHOSTADDR")
        or fields.get("host")
        or env.get("PGHOST")
        or ""
    )
    port = str(fields.get("port") or env.get("PGPORT") or "") or _DEFAULT_POSTGRES_PORT
    user = fields.get("user") or env.get("PGUSER") or getpass.getuser()
    return (
        "localhost" if host in _LOOPBACK_HOSTS else host,
        port,
        str(fields.get("dbname") or env.get("PGDATABASE") or user),
    )


def _live_hub_identity() -> tuple[str, str, str] | None:
    """Return the operator identity supplied before home isolation, without file I/O."""
    if not _OPERATOR_HUB_DATABASE_URL:
        return None
    identity = _dsn_identity(_OPERATOR_HUB_DATABASE_URL)
    if identity is None:
        raise pytest.UsageError(
            "GOBBY_TEST_OPERATOR_DATABASE_URL must be valid PostgreSQL conninfo"
        )
    return identity


def _refuse_live_hub(conninfo: str, params: Mapping[str, Any]) -> None:
    try:
        url = make_conninfo(
            conninfo, **{key: value for key, value in params.items() if key not in _CONNECT_OPTIONS}
        )
    except psycopg.Error:
        return  # psycopg rejects the same conninfo itself, before any dial.
    if _dsn_identity(url) in _refused_hub_identities:
        raise LiveHubConnectionRefused(
            f"Refusing to connect to the live Gobby hub under test. {_TEST_DSN_REQUIRED}"
        )


def _install_live_hub_guard(hub_identity: tuple[str, str, str] | None) -> None:
    """Refuse the live hub's coordinates at every psycopg and gdaemon entry point.

    A fake fixture URL that reaches a real client otherwise dials the live hub,
    with only its password in the way. Installed once for the process lifetime.
    """
    if _refused_hub_identities:
        return
    _refused_hub_identities.add(_LIVE_HUB_DEFAULT_IDENTITY)
    if hub_identity is not None:
        _refused_hub_identities.add(hub_identity)

    sync_connect = inspect.getattr_static(psycopg.Connection, "connect").__func__
    async_connect = inspect.getattr_static(psycopg.AsyncConnection, "connect").__func__
    run_gdaemon = schema_contract._run_gdaemon

    def guarded_connect(cls: type[Any], /, conninfo: str = "", **kwargs: Any) -> Any:
        _refuse_live_hub(conninfo, kwargs)
        return sync_connect(cls, conninfo, **kwargs)

    async def guarded_async_connect(cls: type[Any], /, conninfo: str = "", **kwargs: Any) -> Any:
        _refuse_live_hub(conninfo, kwargs)
        return await async_connect(cls, conninfo, **kwargs)

    def guarded_run_gdaemon(database_url: str, *args: Any, **kwargs: Any) -> str:
        _refuse_live_hub(database_url, {})
        return run_gdaemon(database_url, *args, **kwargs)

    patcher = pytest.MonkeyPatch()
    patcher.setattr(psycopg.Connection, "connect", classmethod(guarded_connect))
    # The module alias was bound at import, so it does not follow the class.
    patcher.setattr(psycopg, "connect", psycopg.Connection.connect)
    patcher.setattr(psycopg.AsyncConnection, "connect", classmethod(guarded_async_connect))
    patcher.setattr(schema_contract, "_run_gdaemon", guarded_run_gdaemon)


def pytest_configure(config: pytest.Config) -> None:
    """Refuse to run any test against the operator's live hub database.

    The suite creates, resets, and drops schemas, and hub maintenance terminates
    every backend on the database it fences. Neither is survivable on the hub the
    running daemon owns, so abort before collection rather than at first connect,
    and refuse any later connection a fixture URL aims at it.
    """
    del config
    hub_identity = _live_hub_identity()
    _install_live_hub_guard(hub_identity)
    url = os.environ.get("DATABASE_URL")
    if not url:
        return
    if _dsn_identity(url) in _refused_hub_identities:
        raise pytest.UsageError(
            f"DATABASE_URL points at the live Gobby hub database. {_TEST_DSN_REQUIRED}"
        )


def _require_test_database_url() -> str:
    """Return the explicit test DSN, refusing to invent one.

    There is deliberately no bootstrap fallback: that DSN names the hub the
    running daemon owns, and a suite run against it drops schemas out from
    under production. Under `GOBBY_TEST_PROTECT=1` a missing DSN is an error
    rather than a skip, so an agent cannot mistake "nothing ran" for "passed".
    """
    url = os.environ.get("DATABASE_URL")
    if url:
        return url
    if is_test_protect_enabled():
        pytest.fail(_TEST_DSN_REQUIRED)
    pytest.skip(_TEST_DSN_REQUIRED)


@pytest.fixture(scope="session")
def postgres_database_url() -> Iterator[str]:
    # The active-daemon advisory lock is database-wide, so schemas alone
    # cannot isolate parallel workers or a test launched by a managed agent.
    with _isolated_template_clone(_require_test_database_url(), _WORKER_SCHEMA) as url:
        yield url


@contextlib.contextmanager
def isolated_test_database(url: str, *, _template: str | None = None) -> Iterator[str]:
    """Own one throwaway database, including its daemon lease and cleanup."""
    database_name = f"gobby_test_{os.getpid()}_{uuid.uuid4().hex[:12]}"
    maintenance_url = make_conninfo(url, dbname="postgres")
    isolated_url = urlunsplit(urlsplit(url)._replace(path=f"/{database_name}"))
    with psycopg.connect(maintenance_url, autocommit=True) as connection:
        with shared_hub_lock_waits(connection, "DROP DATABASE of a dead run"):
            _reap_dead_process_databases(connection, url)
        with shared_hub_lock_waits(connection, "CREATE DATABASE"):
            statement = sql.SQL("CREATE DATABASE {}").format(sql.Identifier(database_name))
            if _template is not None:
                statement += sql.SQL(" TEMPLATE {}").format(sql.Identifier(_template))
            connection.execute(statement)
    try:
        if _template is None:
            with psycopg.connect(isolated_url, autocommit=True) as connection:
                connection.execute("CREATE EXTENSION pg_search")
        else:
            with (
                psycopg.connect(maintenance_url, autocommit=True) as connection,
                psycopg.RawCursor(connection) as cursor,
            ):
                row = cursor.execute(_TEMPLATE_ACL_SQL, (_template, database_name)).fetchone()
                if row is None:
                    raise RuntimeError(f"Missing test database template {_template}")
                if row[0]:
                    connection.execute(row[0])
        yield isolated_url
    finally:
        with (
            psycopg.connect(maintenance_url, autocommit=True) as connection,
            shared_hub_lock_waits(connection, "DROP DATABASE"),
        ):
            connection.execute(
                sql.SQL("DROP DATABASE IF EXISTS {} WITH (FORCE)").format(
                    sql.Identifier(database_name)
                )
            )
            reap_orphaned_principal_roles(connection)


def isolated_migrated_database(url: str) -> contextlib.AbstractContextManager[str]:
    """Clone the checkout's schema head into an isolated database with a public schema."""
    return _isolated_template_clone(url, "public")


@contextlib.contextmanager
def _isolated_template_clone(url: str, schema: str) -> Iterator[str]:
    identity = schema_contract.expected_schema_identity()
    protocol = identity["runner_protocol"]
    root = str(identity["assets_root_hash"])
    if (
        not isinstance(protocol, int)
        or not 0 <= protocol < 2**32
        or not re.fullmatch(r"[0-9a-f]{64}", root)
    ):
        raise ValueError("Invalid checkout schema identity for a test database template")
    # Keep the public template name and advisory lock in sync with gobby-test-support.
    layout = "p" if schema == "public" else "w"
    template = f"gobby_tpl_{layout}{protocol}_{root[:40]}"
    ready = "SELECT 1 FROM pg_database WHERE datname = %s AND NOT datallowconn"
    admin_url = make_conninfo(url, dbname="postgres")
    with psycopg.connect(admin_url, autocommit=True) as admin:
        if not admin.execute(ready, (template,)).fetchone():
            with shared_hub_lock_waits(admin, "acquire test database template lock"):
                admin.execute("SELECT pg_advisory_lock(hashtextextended(%s, 0))", (template,))
            if not admin.execute(ready, (template,)).fetchone():
                _publish_template(admin, url, template, schema)
    with isolated_test_database(url, _template=template) as isolated_url:
        # The template refuses connections, so its schema version is read from the clone.
        held = _schema_version(isolated_url, schema)
        if held != identity["latest_version"]:
            raise RuntimeError(
                f"Test database template {template} holds schema version {held}, but this "
                f"checkout expects {identity['latest_version']}. Drop that template on the "
                "test hub and run again."
            )
        yield isolated_url


def _schema_version(url: str, schema: str) -> int | None:
    """The newest schema version recorded in ``schema``; None when it records none."""
    query = sql.SQL("SELECT max(version) FROM {}").format(
        sql.Identifier(schema, "schema_migrations")
    )
    with psycopg.connect(url) as connection:
        try:
            row = connection.execute(query).fetchone()
        except psycopg.errors.UndefinedTable:
            return None
    return row[0] if row else None


def _publish_template(admin: psycopg.Connection[Any], url: str, template: str, schema: str) -> None:
    installed = schema_contract.installed_schema_identity()
    expected = schema_contract.expected_schema_identity()
    differences = [
        f"{field} {installed.get(field)} instead of {value}"
        for field, value in expected.items()
        if installed.get(field) != value
    ]
    if differences:
        raise RuntimeError(
            f"The resolved gdaemon cannot fill test database template {template}, because its "
            f"schema identity differs from this checkout's: {', '.join(differences)}. Set "
            "GOBBY_NATIVE_BIN_DIR to the directory of this checkout's own gdaemon build."
        )
    # Until publication, failures and crashes use the ordinary run database cleanup.
    with isolated_test_database(url) as staging_url:
        apply_schema(staging_url, schema=schema)
        staging = sql.Identifier(urlsplit(staging_url).path.removeprefix("/"))
        with admin.transaction():
            admin.execute(sql.SQL("ALTER DATABASE {} WITH ALLOW_CONNECTIONS false").format(staging))
            admin.execute(
                sql.SQL("ALTER DATABASE {} RENAME TO {}").format(staging, sql.Identifier(template))
            )


def _process_alive(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


def _reap_dead_process_databases(connection: psycopg.Connection[Any], url: str) -> None:
    """Drop per-process databases whose pytest died before its teardown ran.

    A SIGKILLed or crashed run never reaches `isolated_test_database`'s finally
    block. Only a loopback hub is reaped: its clients share this machine's PID
    space, so a missing PID means that run is gone. The schemas
    `isolated_test_schema` creates live inside these databases and go with them.
    """
    identity = _dsn_identity(url)
    if identity is None or identity[0] != "localhost":
        return
    rows = connection.execute("SELECT datname FROM pg_database").fetchall()
    for (name,) in rows:
        match = _PROCESS_DATABASE_NAME.fullmatch(name)
        if match is None or _process_alive(int(match[1] or match[2])):
            continue
        with contextlib.suppress(psycopg.errors.InvalidCatalogName):
            # A concurrently starting run may have reaped it first.
            connection.execute(
                sql.SQL("DROP DATABASE {} WITH (FORCE)").format(sql.Identifier(name))
            )
    reap_orphaned_principal_roles(connection)


def _cleanup_orphaned_schemas(url: str, age_hours: int = 1) -> None:
    """Sweep old schemas while preserving live runs whose lease backend was terminated.

    The sweep is opportunistic hygiene for schemas earlier runs abandoned, not a
    precondition for the fresh schema this run is about to create. Runners that
    package the wheel never install gdaemon, so skip the sweep there instead of
    failing every Postgres-backed test in setup. Any other sweep failure still
    propagates.
    """
    if not gdaemon_available():
        logger.info("Skipping orphaned test-schema sweep: no gdaemon is installed")
        return
    sweep_orphaned_test_schemas(url, age_hours)


def _capture_canonical_seed(
    conn: psycopg.Connection[Any],
) -> dict[str, list[tuple[Any, ...]]]:
    """Snapshot every non-bookkeeping table that has rows after a fresh
    `apply_migrations()`.

    Captures dynamically rather than hard-coding a fixed set of seed-bearing
    tables: any table that ships seed rows after migrations (`projects`,
    `sessions`, plus any table a future migration adds) is automatically protected.
    Bookkeeping tables (the shared `_BASELINE_BOOKKEEPING_TABLES` set owned
    by `gobby.storage.hub.postgres`) are skipped because their rows survive
    resets verbatim.
    """
    snapshot: dict[str, list[tuple[Any, ...]]] = {}
    all_tables = [
        row[0]
        for row in conn.execute(
            "SELECT tablename FROM pg_tables WHERE schemaname = current_schema() ORDER BY tablename"
        ).fetchall()
    ]
    for table in all_tables:
        if table in _SCHEMA_BOOKKEEPING_TABLES:
            continue
        rows = conn.execute(sql.SQL("SELECT * FROM {}").format(sql.Identifier(table))).fetchall()
        if rows:
            snapshot[table] = [tuple(r) for r in rows]
    return snapshot


def _delete_order(conn: psycopg.Connection[Any], tables: set[str]) -> list[str]:
    """Order children before immediate deletes, including cascades into referenced rows."""
    blockers: dict[str, set[str]] = {table: set() for table in tables}
    parents_by_child: dict[str, set[str]] = {table: set() for table in tables}
    foreign_keys = conn.execute(
        """
        SELECT child.relname, parent.relname
        FROM pg_constraint AS fk
        JOIN pg_class AS child ON child.oid = fk.conrelid
        JOIN pg_namespace AS child_schema ON child_schema.oid = child.relnamespace
        JOIN pg_class AS parent ON parent.oid = fk.confrelid
        JOIN pg_namespace AS parent_schema ON parent_schema.oid = parent.relnamespace
        WHERE fk.contype = 'f'
          AND (fk.confdeltype IN ('r', 'c')
               OR (fk.confdeltype = 'a' AND NOT fk.condeferrable))
          AND child_schema.nspname = current_schema()
          AND parent_schema.nspname = current_schema()
        """
    ).fetchall()
    for child, parent in foreign_keys:
        if child == parent or child not in tables or parent not in tables:
            continue
        blockers[parent].add(child)
        parents_by_child[child].add(parent)

    ready = {table for table, children in blockers.items() if not children}
    ordered: list[str] = []
    while ready:
        table = min(ready)
        ready.remove(table)
        ordered.append(table)
        for parent in parents_by_child[table]:
            blockers[parent].remove(table)
            if not blockers[parent]:
                ready.add(parent)

    if len(ordered) != len(tables):
        blocked = sorted(tables - set(ordered))
        raise RuntimeError(f"Cannot reset schema with cyclic immediate foreign keys: {blocked}")
    return ordered


def _insert_order(conn: psycopg.Connection[Any], tables: set[str]) -> list[str]:
    """Order tables parent-first for every non-deferrable foreign key."""
    remaining_parents: dict[str, set[str]] = {table: set() for table in tables}
    children_by_parent: dict[str, set[str]] = {table: set() for table in tables}
    foreign_keys = conn.execute(
        """
        SELECT child.relname, parent.relname
        FROM pg_constraint AS fk
        JOIN pg_class AS child ON child.oid = fk.conrelid
        JOIN pg_namespace AS child_schema ON child_schema.oid = child.relnamespace
        JOIN pg_class AS parent ON parent.oid = fk.confrelid
        JOIN pg_namespace AS parent_schema ON parent_schema.oid = parent.relnamespace
        WHERE fk.contype = 'f'
          AND NOT fk.condeferrable
          AND child_schema.nspname = current_schema()
          AND parent_schema.nspname = current_schema()
        """
    ).fetchall()
    for child, parent in foreign_keys:
        if child == parent or child not in tables or parent not in tables:
            continue
        remaining_parents[child].add(parent)
        children_by_parent[parent].add(child)

    ready = {table for table, parents in remaining_parents.items() if not parents}
    ordered: list[str] = []
    while ready:
        table = min(ready)
        ready.remove(table)
        ordered.append(table)
        for child in children_by_parent[table]:
            remaining_parents[child].remove(table)
            if not remaining_parents[child]:
                ready.add(child)

    if len(ordered) != len(tables):
        blocked = sorted(tables - set(ordered))
        raise RuntimeError(
            f"Cannot restore canonical seed with cyclic non-deferrable foreign keys: {blocked}"
        )
    return ordered


def _reset_schema(
    url: str,
    schema: str,
    canonical_seed: dict[str, list[tuple[Any, ...]]],
) -> None:
    """Reset the worker schema to its fresh-baseline state.

    Algorithm:
      - Bookkeeping tables (`schema_migrations`) are left untouched; both rows
        and table existence are preserved verbatim.
      - All other application tables are emptied with DELETE, preserving their
        relfilenodes while deferred constraints allow dependency-safe ordering.
      - Sequences owned by reset tables are restarted to their fresh-schema values.
      - Every table present in `canonical_seed` is re-INSERTed parent-first
        inside the same transaction, supporting immediate foreign keys.

    After this call the schema is byte-for-byte equivalent to the state
    `PostgresHubDatabase.apply_migrations()` produces on a fresh schema —
    that is the invariant acceptance 2.2.3 enforces.
    """
    _enforce_safe_test_schema(schema)
    with psycopg.connect(url, autocommit=True) as conn, _bounded_lock_waits(conn, schema):
        conn.execute(sql.SQL("SET search_path TO {}").format(sql.Identifier(schema)))
        all_tables = {
            row[0]
            for row in conn.execute(
                "SELECT tablename FROM pg_tables WHERE schemaname = current_schema()"
            ).fetchall()
        }
        canonical_tables = _CANONICAL_TABLES_BY_SCHEMA.get(schema)
        extra_tables = (
            all_tables - canonical_tables
            if canonical_tables is not None
            else {name for name in _PROBE_TABLE_NAMES if name in all_tables}
        )
        for table in extra_tables:
            conn.execute(sql.SQL("DROP TABLE IF EXISTS {} CASCADE").format(sql.Identifier(table)))
        all_tables -= extra_tables
        reset_tables = _delete_order(conn, all_tables - _SCHEMA_BOOKKEEPING_TABLES)
        sequences = [
            row[0]
            for row in conn.execute(
                """
                SELECT sequence.relname
                FROM pg_class AS sequence
                JOIN pg_namespace AS sequence_schema
                  ON sequence_schema.oid = sequence.relnamespace
                JOIN pg_depend AS dependency
                  ON dependency.objid = sequence.oid
                JOIN pg_class AS owner_table
                  ON owner_table.oid = dependency.refobjid
                JOIN pg_namespace AS owner_schema
                  ON owner_schema.oid = owner_table.relnamespace
                WHERE sequence.relkind = 'S'
                  AND sequence_schema.nspname = current_schema()
                  AND owner_schema.nspname = current_schema()
                  AND dependency.classid = 'pg_class'::regclass
                  AND dependency.refclassid = 'pg_class'::regclass
                  AND dependency.deptype IN ('a', 'i')
                  AND owner_table.relname = ANY(%s)
                ORDER BY sequence.relname
                """,
                (reset_tables,),
            ).fetchall()
        ]

        with conn.transaction():
            conn.execute("SET CONSTRAINTS ALL DEFERRED")
            for table in reset_tables:
                conn.execute(sql.SQL("DELETE FROM {}").format(sql.Identifier(table)))
            for sequence in sequences:
                conn.execute(sql.SQL("ALTER SEQUENCE {} RESTART").format(sql.Identifier(sequence)))
            for table in _insert_order(conn, set(reset_tables)):
                rows = canonical_seed.get(table, [])
                if not rows:
                    continue
                placeholders = sql.SQL(", ").join(sql.Placeholder() for _ in range(len(rows[0])))
                with conn.cursor() as cur:
                    cur.executemany(
                        sql.SQL("INSERT INTO {} VALUES ({})").format(
                            sql.Identifier(table), placeholders
                        ),
                        _adapt_seed_rows(rows),
                    )


@contextlib.contextmanager
def isolated_test_schema(url: str, worker_label: str) -> Iterator[str]:
    """Create a uniquely named `gobby_test_*` schema; drop it on exit.

    Schema name layout: `gobby_test_<epoch>_<pid>_<label>_<nonce>` — six
    underscore-delimited parts so `_cleanup_orphaned_schemas` can recover
    the creation epoch from `parts[2]` regardless of the label. The label
    must not contain underscores.
    """
    created_epoch = int(time.time())
    nonce = uuid.uuid4().hex[:6]
    schema = f"{_TEST_SCHEMA_PREFIX}{created_epoch}_{os.getpid()}_{worker_label}_{nonce}"
    if (
        _test_schema_created_epoch(schema) is None
        or len(schema.encode()) > _POSTGRES_IDENTIFIER_MAX_BYTES
    ):
        raise ValueError(
            "PostgreSQL test worker label must be non-empty, contain no underscores, "
            "and fit the six-part schema name contract"
        )
    _enforce_safe_test_schema(schema)
    _cleanup_orphaned_schemas(url)
    application_name = f"{_ISOLATED_SCHEMA_APPLICATION_PREFIX}{worker_label}-{nonce}"
    with psycopg.connect(
        url,
        autocommit=True,
        application_name=application_name,
    ) as conn:
        backend_pid = conn.info.backend_pid
        logger.info(
            "Isolated test schema %s uses PostgreSQL backend pid %s (application_name=%s)",
            schema,
            backend_pid,
            application_name,
        )
        conn.execute("SELECT pg_advisory_lock(hashtext(%s))", (schema,))
        try:
            conn.execute(sql.SQL("CREATE SCHEMA {}").format(sql.Identifier(schema)))
            try:
                yield schema
            finally:
                try:
                    _drop_test_schema(conn, schema)
                except psycopg.OperationalError as exc:
                    logger.warning(
                        "Isolated test schema %s lost PostgreSQL backend pid %s during "
                        "teardown; reconnecting (application_name=%s): %s",
                        schema,
                        backend_pid,
                        application_name,
                        exc,
                    )
                    with psycopg.connect(
                        url,
                        autocommit=True,
                        application_name=application_name,
                    ) as cleanup_conn:
                        logger.info(
                            "Isolated test schema %s cleanup uses PostgreSQL backend pid %s "
                            "(application_name=%s)",
                            schema,
                            cleanup_conn.info.backend_pid,
                            application_name,
                        )
                        _drop_test_schema(cleanup_conn, schema)
        finally:
            if not conn.closed:
                try:
                    conn.execute("SELECT pg_advisory_unlock(hashtext(%s))", (schema,))
                except psycopg.OperationalError:
                    # PostgreSQL released the session lock when the backend exited.
                    pass


def _drop_test_schema(conn: psycopg.Connection[Any], schema: str) -> None:
    # A non-public hub owns its own `<schema>_agent_auth`; drop both.
    with _bounded_lock_waits(conn, schema):
        for name in (schema, auth_schema_for(schema)):
            exists = conn.execute(
                "SELECT 1 FROM information_schema.schemata WHERE schema_name = %s",
                (name,),
            ).fetchone()
            if exists:
                conn.execute(sql.SQL("DROP SCHEMA {} CASCADE").format(sql.Identifier(name)))


@pytest.fixture(scope="session")
def postgres_schema(postgres_database_url: str) -> str:
    """Return the canonical schema already initialized in this worker's private database."""
    return _WORKER_SCHEMA


@pytest.fixture(scope="session")
def postgres_canonical_seed(
    postgres_database_url: str,
    postgres_schema: str,
) -> dict[str, list[tuple[Any, ...]]]:
    """One-time per-worker capture of fresh-baseline seed rows.

    Opens a connection with the cloned worker schema on `search_path` and
    snapshots every non-bookkeeping table that has rows. The snapshot is
    the source of truth for `_reset_schema`'s re-INSERT step on every
    per-test reset.
    """
    url = postgres_database_url
    with psycopg.connect(url, autocommit=True) as conn:
        conn.execute(sql.SQL("SET search_path TO {}").format(sql.Identifier(postgres_schema)))
        conn.execute(
            """
            INSERT INTO users (id, email, name, password_hash)
            VALUES (%s, %s, %s, %s)
            ON CONFLICT (id) DO NOTHING
            """,
            (TEST_USER_ID, TEST_USER_EMAIL, TEST_USER_NAME, TEST_USER_PASSWORD_HASH),
        )
        conn.execute(
            f"""
                INSERT INTO machines (id, owner_user_id)
                SELECT ('{TEST_MACHINE_ID_PREFIX}' || LPAD(n::TEXT, 12, '0'))::UUID, %s
                FROM GENERATE_SERIES(1, 50) AS n
                ON CONFLICT (id) DO NOTHING
                """,
            (TEST_USER_ID,),
        )
        # Legacy ids mix decimal and hex tails (…0012, …000d), so seed the
        # hex spelling of a range wide enough to cover both readings.
        conn.execute(
            f"""
                INSERT INTO machines (id, owner_user_id)
                SELECT ('{LEGACY_TEST_MACHINE_ID_PREFIX}' || LPAD(TO_HEX(n), 12, '0'))::UUID, %s
                FROM GENERATE_SERIES(1, 80) AS n
                ON CONFLICT (id) DO NOTHING
                """,
            (TEST_USER_ID,),
        )
        local_machine_id = get_machine_id()
        if local_machine_id is not None:
            conn.execute(
                """
                INSERT INTO machines (id, owner_user_id)
                VALUES (%s, %s)
                ON CONFLICT (id) DO NOTHING
                """,
                (local_machine_id, TEST_USER_ID),
            )
        conn.execute(
            f"""
                INSERT INTO machines (id, owner_user_id)
                SELECT ('{TEST_MACHINE_ID_PREFIX}' || LPAD(TO_HEX(n), 12, '0'))::UUID, %s
                FROM GENERATE_SERIES(1, 80) AS n
                ON CONFLICT (id) DO NOTHING
                """,
            (TEST_USER_ID,),
        )
        snapshot = _capture_canonical_seed(conn)
        _CANONICAL_TABLES_BY_SCHEMA[postgres_schema] = frozenset(
            row[0]
            for row in conn.execute(
                "SELECT tablename FROM pg_tables WHERE schemaname = current_schema()"
            ).fetchall()
        )
        return snapshot


@pytest.fixture
def postgres_db(
    postgres_database_url: str,
    postgres_schema: str,
    postgres_canonical_seed: dict[str, list[tuple[Any, ...]]],
) -> Iterator[PostgresHubDatabase]:
    """Per-test `PostgresHubDatabase` over a reset worker schema.

    Both entry and exit resets receive the same canonical seed snapshot
    captured once per worker by `postgres_canonical_seed`.
    """
    base_url = postgres_database_url
    scoped_url = base_url + f"?options=-csearch_path%3D{postgres_schema}"
    db = PostgresHubDatabase(scoped_url)
    try:
        _reset_schema(base_url, postgres_schema, postgres_canonical_seed)
        yield db
    finally:
        try:
            _reset_schema(base_url, postgres_schema, postgres_canonical_seed)
        finally:
            db.close()
