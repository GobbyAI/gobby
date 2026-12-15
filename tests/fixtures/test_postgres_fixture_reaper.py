"""Dead-process database reaping in the PostgreSQL test fixtures."""

from __future__ import annotations

import contextlib
import os
import subprocess
import sys
import uuid
from collections.abc import Callable, Iterator
from urllib.parse import urlsplit

import psycopg
import pytest
from psycopg import sql
from psycopg.conninfo import make_conninfo

from tests.fixtures.hub_guard import (
    HARNESS_DATABASE_PATTERN,
    harness_database_name,
    hub_database_url,
    sweep_dead_pid,
)
from tests.fixtures.hub_guard import maintenance_url as hub_maintenance_url
from tests.fixtures.postgres import _reap_dead_process_databases, isolated_test_database

pytestmark = pytest.mark.unit


def _dead_pid() -> int:
    process = subprocess.Popen([sys.executable, "-c", "pass"])
    assert process.wait() == 0
    with pytest.raises(ProcessLookupError):
        os.kill(process.pid, 0)
    return process.pid


def _database_names(maintenance_url: str) -> set[str]:
    with psycopg.connect(maintenance_url, autocommit=True) as connection:
        rows = connection.execute("SELECT datname FROM pg_database").fetchall()
    return {name for (name,) in rows}


@pytest.mark.integration
def test_isolated_test_database_reaps_only_dead_pid_databases(postgres_database_url: str) -> None:
    maintenance_url = make_conninfo(postgres_database_url, dbname="postgres")
    dead_pid = _dead_pid()
    dead = f"gobby_test_{dead_pid}_{uuid.uuid4().hex[:12]}"
    live = f"gobby_test_{os.getpid()}_{uuid.uuid4().hex[:12]}"
    near_misses = [
        f"gobby_test_{dead_pid}_{uuid.uuid4().hex[:10]}",
        f"gobby_test_{dead_pid}_{uuid.uuid4().hex[:12]}_x",
        f"gobby_test_0_{uuid.uuid4().hex[:12]}",
    ]
    created = [dead, live, *near_misses]
    with psycopg.connect(maintenance_url, autocommit=True) as connection:
        for name in created:
            connection.execute(sql.SQL("CREATE DATABASE {}").format(sql.Identifier(name)))
    try:
        with isolated_test_database(postgres_database_url):
            names = _database_names(maintenance_url)
        assert dead not in names
        assert {live, *near_misses, "gobby_test"} <= names
    finally:
        with psycopg.connect(maintenance_url, autocommit=True) as connection:
            for name in created:
                connection.execute(
                    sql.SQL("DROP DATABASE IF EXISTS {} WITH (FORCE)").format(sql.Identifier(name))
                )


@pytest.mark.integration
def test_reaper_leaves_a_non_loopback_hub_alone(
    postgres_database_url: str, monkeypatch: pytest.MonkeyPatch
) -> None:
    # A remote hub's clients do not share this machine's PID space. The database
    # carries this live PID so concurrent runs keep it, and the patched liveness
    # check calls it dead here, so only the loopback guard can keep it.
    monkeypatch.setattr("tests.fixtures.postgres._process_alive", lambda pid: False)
    maintenance_url = make_conninfo(postgres_database_url, dbname="postgres")
    orphan = f"gobby_test_{os.getpid()}_{uuid.uuid4().hex[:12]}"
    with psycopg.connect(maintenance_url, autocommit=True) as connection:
        connection.execute(sql.SQL("CREATE DATABASE {}").format(sql.Identifier(orphan)))
        try:
            _reap_dead_process_databases(
                connection, "postgresql://u:p@db.example.com:5432/gobby_test"
            )
            assert orphan in _database_names(maintenance_url)
        finally:
            connection.execute(
                sql.SQL("DROP DATABASE IF EXISTS {} WITH (FORCE)").format(sql.Identifier(orphan))
            )


@contextlib.contextmanager
def _planted_roles(maintenance_url: str) -> Iterator[Callable[[str | None], str]]:
    """Plant managed-named NOLOGIN roles, marked as the auth schema marks issued roles.

    The callable takes the `<database>:<schema>` marker, or None for an unmarked role, and
    returns the role name. Every planted role is dropped when the block ends.
    """
    planted: list[str] = []

    def plant(owner: str | None) -> str:
        name = f"gobby_agent_{uuid.uuid4().hex}_1"
        with psycopg.connect(maintenance_url, autocommit=True) as connection:
            connection.execute(sql.SQL("CREATE ROLE {} NOLOGIN").format(sql.Identifier(name)))
            planted.append(name)
            if owner is not None:
                connection.execute(
                    sql.SQL("COMMENT ON ROLE {} IS {}").format(
                        sql.Identifier(name), sql.Literal(owner)
                    )
                )
        return name

    try:
        yield plant
    finally:
        with psycopg.connect(maintenance_url, autocommit=True) as connection:
            for name in planted:
                connection.execute(sql.SQL("DROP ROLE IF EXISTS {}").format(sql.Identifier(name)))


def _role_names(maintenance_url: str) -> set[str]:
    with psycopg.connect(maintenance_url, autocommit=True) as connection:
        rows = connection.execute("SELECT rolname FROM pg_roles").fetchall()
    return {name for (name,) in rows}


@pytest.mark.integration
def test_isolated_test_database_teardown_drops_the_roles_its_database_marked(
    postgres_database_url: str,
) -> None:
    maintenance_url = make_conninfo(postgres_database_url, dbname="postgres")
    live = f"gobby_test_{os.getpid()}_{uuid.uuid4().hex[:12]}"
    with psycopg.connect(maintenance_url, autocommit=True) as connection:
        connection.execute(sql.SQL("CREATE DATABASE {}").format(sql.Identifier(live)))
    try:
        with _planted_roles(maintenance_url) as plant:
            live_role = plant(f"{live}:gobby_agent_auth")
            unmarked = plant(None)
            with isolated_test_database(postgres_database_url) as isolated_url:
                database = urlsplit(isolated_url).path.lstrip("/")
                issued = plant(f"{database}:gobby_agent_auth")
            roles = _role_names(maintenance_url)
            assert issued not in roles, "a role the dropped database issued outlived it"
            assert {live_role, unmarked} <= roles
    finally:
        with psycopg.connect(maintenance_url, autocommit=True) as connection:
            connection.execute(
                sql.SQL("DROP DATABASE IF EXISTS {} WITH (FORCE)").format(sql.Identifier(live))
            )


@pytest.mark.integration
def test_reaper_drops_roles_marked_by_a_test_database_that_is_gone(
    postgres_database_url: str,
) -> None:
    maintenance_url = make_conninfo(postgres_database_url, dbname="postgres")
    gone = f"gobby_test_{_dead_pid()}_{uuid.uuid4().hex[:12]}"
    with _planted_roles(maintenance_url) as plant:
        orphan = plant(f"{gone}:gobby_agent_auth")
        live = plant("gobby_test:gobby_agent_auth")
        foreign = plant("gobby_elsewhere_db:gobby_agent_auth")
        unmarked = plant(None)
        with psycopg.connect(maintenance_url, autocommit=True) as connection:
            _reap_dead_process_databases(connection, postgres_database_url)
        roles = _role_names(maintenance_url)
        # Concurrent runs reap the same hub, so the orphan may already be gone; the
        # postconditions hold either way.
        assert orphan not in roles, "a role marked by a dropped test database survived"
        assert {live, foreign, unmarked} <= roles


@pytest.mark.integration
def test_harness_sweep_drops_roles_marked_by_a_harness_database_that_is_gone() -> None:
    url = hub_database_url()
    admin = hub_maintenance_url(url)
    gone = harness_database_name(_dead_pid(), uuid.uuid4().hex[:12])
    with _planted_roles(admin) as plant:
        orphan = plant(f"{gone}:gobby_agent_auth")
        live = plant("gobby_test:gobby_agent_auth")
        unmarked = plant(None)
        sweep_dead_pid(admin, pattern=HARNESS_DATABASE_PATTERN)
        roles = _role_names(admin)
        assert orphan not in roles, "a role marked by a dropped harness database survived"
        assert {live, unmarked} <= roles
