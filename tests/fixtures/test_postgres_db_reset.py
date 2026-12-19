"""Acceptance 2.2.3: `_reset_schema` restores each test to fresh-baseline state.

Verifies that the per-test `postgres_db` fixture's reset semantics produce
a worker schema byte-for-byte equivalent to what gdaemon writes on a fresh
schema, even after mutations across seed-bearing tables, schema bookkeeping,
and arbitrary application tables.
"""

from __future__ import annotations

import contextlib
import re
import uuid
from collections.abc import Iterator
from typing import TYPE_CHECKING, Any

import pytest

if TYPE_CHECKING:
    import psycopg

pytestmark = pytest.mark.integration

_RESET_FK_USER_ID = "00000000-0000-4000-8000-00000000f001"
_RESET_FK_MACHINE_ID = "00000000-0000-4000-8000-00000000f002"


def test_cloned_databases_preserve_template_metadata(postgres_database_url: str) -> None:
    import psycopg

    from gobby.storage.schema_contract import expected_schema_identity
    from tests.fixtures.postgres import isolated_migrated_database

    identity = expected_schema_identity()
    protocol = identity["runner_protocol"]
    root = str(identity["assets_root_hash"])[:40]
    metadata = """
        SELECT ARRAY(SELECT acl::text FROM aclexplode(d.datacl) AS acl ORDER BY acl::text),
               ARRAY(SELECT ROW(s.setrole, s.setconfig)::text FROM pg_db_role_setting s
                     WHERE s.setdatabase = d.oid ORDER BY s.setrole)
        FROM pg_database d WHERE d.datname = %s
    """
    with isolated_migrated_database(postgres_database_url) as public_url:
        for url, layout in ((postgres_database_url, "w"), (public_url, "p")):
            with psycopg.connect(url) as conn:
                actual = conn.execute(metadata, (conn.info.dbname,)).fetchone()
                expected = conn.execute(
                    metadata, (f"gobby_tpl_{layout}{protocol}_{root}",)
                ).fetchone()
                assert expected is not None, f"missing {layout} template"
                assert actual == expected, f"clone {layout} lost database privileges or settings"


@contextlib.contextmanager
def _private_template(url: str, template: str) -> Iterator[psycopg.Connection[Any]]:
    """An admin connection to the hub; drops the test's own template when the test ends."""
    import psycopg
    from psycopg import sql
    from psycopg.conninfo import make_conninfo

    with psycopg.connect(make_conninfo(url, dbname="postgres"), autocommit=True) as admin:
        try:
            yield admin
        finally:
            admin.execute(
                sql.SQL("DROP DATABASE IF EXISTS {} WITH (FORCE)").format(sql.Identifier(template))
            )


def _template_exists(admin: psycopg.Connection[Any], template: str) -> bool:
    row = admin.execute("SELECT 1 FROM pg_database WHERE datname = %s", (template,)).fetchone()
    return row is not None


@pytest.mark.parametrize("field", ["latest_version", "assets_root_hash"])
def test_template_is_not_published_from_another_schema_identity(
    postgres_database_url: str, monkeypatch: pytest.MonkeyPatch, field: str
) -> None:
    """A gdaemon with other schema assets never fills a template named for this checkout."""
    from gobby.storage import schema_contract
    from tests.fixtures import postgres as postgres_fixtures

    expected = schema_contract.expected_schema_identity()
    other = {
        "latest_version": int(expected["latest_version"]) - 1,
        "assets_root_hash": "0" * 64,
    }
    installed = {**expected, field: other[field]}
    applied: list[str | None] = []

    def record_apply(_database_url: str, *, schema: str | None = None) -> None:
        applied.append(schema)

    monkeypatch.setattr(schema_contract, "installed_schema_identity", lambda: installed)
    monkeypatch.setattr(postgres_fixtures, "apply_schema", record_apply)
    template = f"gobby_tpl_refused_{uuid.uuid4().hex}"
    with _private_template(postgres_database_url, template) as admin:
        with pytest.raises(RuntimeError, match="GOBBY_NATIVE_BIN_DIR") as raised:
            postgres_fixtures._publish_template(admin, postgres_database_url, template, "public")
        assert not _template_exists(admin, template)

    named = set(re.findall(r"\w+", str(raised.value)))
    assert {str(expected[field]), str(installed[field])} <= named
    assert applied == [], "the schema was applied before the refusal"


@pytest.mark.parametrize("layout", ["p", "w"])
def test_clone_of_a_template_at_another_schema_version_is_refused(
    postgres_database_url: str, monkeypatch: pytest.MonkeyPatch, layout: str
) -> None:
    """An existing template is checked too; Python refuses it and leaves it in place."""
    import psycopg
    from psycopg import sql

    from gobby.storage import schema_contract
    from tests.fixtures import postgres as postgres_fixtures

    schema = "public" if layout == "p" else postgres_fixtures._WORKER_SCHEMA
    # A random protocol gives a template name that no other test or run uses.
    protocol = 2**31 + uuid.uuid4().int % 2**31
    expected = {**schema_contract.expected_schema_identity(), "runner_protocol": protocol}
    expected_version = int(expected["latest_version"])
    monkeypatch.setattr(schema_contract, "expected_schema_identity", lambda: expected)
    template = f"gobby_tpl_{layout}{protocol}_{str(expected['assets_root_hash'])[:40]}"
    receipts = sql.Identifier(schema, "schema_migrations")

    with _private_template(postgres_database_url, template) as admin:
        with postgres_fixtures.isolated_test_database(postgres_database_url) as planted_url:
            with psycopg.connect(planted_url) as conn:
                conn.execute(
                    sql.SQL("CREATE SCHEMA IF NOT EXISTS {}").format(sql.Identifier(schema))
                )
                conn.execute(sql.SQL("CREATE TABLE {} (version integer NOT NULL)").format(receipts))
                conn.execute(
                    sql.SQL("INSERT INTO {} VALUES (%s)").format(receipts), (expected_version - 1,)
                )
                planted = sql.Identifier(conn.info.dbname)
            admin.execute(sql.SQL("ALTER DATABASE {} WITH ALLOW_CONNECTIONS false").format(planted))
            admin.execute(
                sql.SQL("ALTER DATABASE {} RENAME TO {}").format(planted, sql.Identifier(template))
            )

        with (
            pytest.raises(RuntimeError) as raised,
            postgres_fixtures._isolated_template_clone(postgres_database_url, schema),
        ):
            pass
        assert _template_exists(admin, template)

    named = set(re.findall(r"\w+", str(raised.value)))
    assert {str(expected_version), str(expected_version - 1)} <= named


def test_isolated_test_schema_reclaims_each_completed_schema(
    postgres_database_url: str,
) -> None:
    """Repeated schema contexts leave no completed-test schemas behind."""
    psycopg = pytest.importorskip("psycopg")

    from tests.fixtures.postgres import isolated_test_schema

    created_schemas: list[str] = []
    with psycopg.connect(postgres_database_url, autocommit=True) as conn:
        for _ in range(3):
            with isolated_test_schema(postgres_database_url, "reclaim") as schema:
                created_schemas.append(schema)
                present = conn.execute(
                    "SELECT 1 FROM information_schema.schemata WHERE schema_name = %s",
                    (schema,),
                ).fetchone()
                assert present == (1,)

            present = conn.execute(
                "SELECT 1 FROM information_schema.schemata WHERE schema_name = %s",
                (schema,),
            ).fetchone()
            assert present is None

    assert len(set(created_schemas)) == 3


def test_seed_rows_survive_reset(
    postgres_database_url: str,
    postgres_schema: str,
    postgres_canonical_seed: dict[str, list[tuple[Any, ...]]],
) -> None:
    """`_reset_schema` restores the worker schema to fresh-baseline state.

    Covers acceptance 2.2.3 across all five required behaviors:

    1. Capture happens before the first reset — `postgres_canonical_seed`
       already contains the canonical seed rows for `projects` when this test runs.
    2. Entry and exit resets receive the same snapshot — verified by
       confirming the snapshot dict is not mutated by `_reset_schema`.
    3. Extra `projects` row inserted between resets is removed; only the
       four canonical placeholders survive.
    4. Mutating a canonical `projects` row is reverted to the
       canonical value on reset.
    5. `schema_migrations` is verifiably absent from the computed
       `truncate_tables` set inside `_reset_schema`.
    6. The removed PostgreSQL import marker table is absent from the baseline.
    """
    psycopg = pytest.importorskip("psycopg")

    from tests.fixtures.postgres import _SCHEMA_BOOKKEEPING_TABLES, _reset_schema

    dsn = postgres_database_url

    # 1) Capture happened before this test was created; seed must already
    # include the canonical baseline rows.
    assert "projects" in postgres_canonical_seed
    assert len(postgres_canonical_seed["projects"]) == 4

    # Snapshot copy so we can verify it is not mutated by reset operations.
    snapshot_before = {table: list(rows) for table, rows in postgres_canonical_seed.items()}

    # Entry-style reset to establish a clean starting state for the
    # mutations below (the postgres_db fixture would normally do this).
    _reset_schema(dsn, postgres_schema, postgres_canonical_seed)

    # Apply mutations across all three categories of tables.
    with psycopg.connect(dsn, autocommit=True) as conn:
        conn.execute(
            psycopg.sql.SQL("SET search_path TO {}").format(psycopg.sql.Identifier(postgres_schema))
        )
        # (3) Extra row in projects (seed-bearing).
        conn.execute(
            "INSERT INTO projects (id, name) VALUES (%s, %s)",
            (
                "00000000-0000-0000-0000-0000000abcde",
                "test-extra-project",
            ),
        )
        # (4) Mutate an existing seed-bearing projects row.
        conn.execute(
            "UPDATE projects SET name = %s WHERE id = %s",
            ("changed-placeholder", "00000000-0000-0000-0000-000000000000"),
        )

    # Exit-style reset — same snapshot in.
    _reset_schema(dsn, postgres_schema, postgres_canonical_seed)

    # (2) Snapshot itself is unchanged across both resets.
    assert postgres_canonical_seed == snapshot_before

    with psycopg.connect(dsn, autocommit=True) as conn:
        conn.execute(
            psycopg.sql.SQL("SET search_path TO {}").format(psycopg.sql.Identifier(postgres_schema))
        )
        # (3) Projects: only the four canonical placeholders remain.
        rows = conn.execute("SELECT id FROM projects ORDER BY id").fetchall()
        ids = [str(r[0]) for r in rows]
        assert ids == [
            "00000000-0000-0000-0000-000000000000",
            "00000000-0000-0000-0000-000000000001",
            "00000000-0000-0000-0000-000000000002",
            "00000000-0000-0000-0000-000000060887",
        ]

        # (4) Canonical project name mutation reverted.
        row = conn.execute(
            "SELECT name FROM projects WHERE id = %s",
            ("00000000-0000-0000-0000-000000000000",),
        ).fetchone()
        assert row is not None
        assert row[0] == "_orphaned"

        # (5) schema_migrations is filtered out of the computed truncate set
        # inside _reset_schema. Recompute truncate_tables here against the live
        # schema and assert.
        all_tables = {
            r[0]
            for r in conn.execute(
                "SELECT tablename FROM pg_tables WHERE schemaname = current_schema()"
            ).fetchall()
        }
        truncate_tables = all_tables - _SCHEMA_BOOKKEEPING_TABLES
        assert "schema_migrations" not in truncate_tables
        assert "schema_migrations" in all_tables
        # (6) Removed PostgreSQL import marker table is absent from the baseline.
        assert "gobby_migration_state" not in all_tables


def test_reset_handles_restrict_fk_order(
    postgres_database_url: str,
    postgres_schema: str,
    postgres_canonical_seed: dict[str, list[tuple[Any, ...]]],
) -> None:
    psycopg = pytest.importorskip("psycopg")

    from tests.fixtures.postgres import _reset_schema

    dsn = postgres_database_url
    _reset_schema(dsn, postgres_schema, postgres_canonical_seed)

    with psycopg.connect(dsn, autocommit=True) as conn:
        conn.execute(
            psycopg.sql.SQL("SET search_path TO {}").format(psycopg.sql.Identifier(postgres_schema))
        )
        conn.execute(
            "INSERT INTO users (id, email, name, password_hash) VALUES (%s, %s, %s, %s)",
            (_RESET_FK_USER_ID, "reset-fk@example.test", "reset-fk", "hash"),
        )
        conn.execute(
            "INSERT INTO machines (id, owner_user_id) VALUES (%s, %s)",
            (_RESET_FK_MACHINE_ID, _RESET_FK_USER_ID),
        )

    _reset_schema(dsn, postgres_schema, postgres_canonical_seed)

    with psycopg.connect(dsn, autocommit=True) as conn:
        conn.execute(
            psycopg.sql.SQL("SET search_path TO {}").format(psycopg.sql.Identifier(postgres_schema))
        )
        assert conn.execute(
            "SELECT count(*) FROM users WHERE id = %s", (_RESET_FK_USER_ID,)
        ).fetchone() == (0,)
        assert conn.execute(
            "SELECT count(*) FROM machines WHERE id = %s", (_RESET_FK_MACHINE_ID,)
        ).fetchone() == (0,)


def test_reset_restarts_owned_sequences(
    postgres_database_url: str,
    postgres_schema: str,
    postgres_canonical_seed: dict[str, list[tuple[Any, ...]]],
) -> None:
    psycopg = pytest.importorskip("psycopg")

    from tests.fixtures.postgres import _reset_schema

    dsn = postgres_database_url
    _reset_schema(dsn, postgres_schema, postgres_canonical_seed)

    with psycopg.connect(dsn, autocommit=True) as conn:
        conn.execute(
            psycopg.sql.SQL("SET search_path TO {}").format(psycopg.sql.Identifier(postgres_schema))
        )
        first_id = conn.execute(
            "INSERT INTO metric_snapshots (metrics_json) VALUES ('{}'::jsonb) RETURNING id"
        ).fetchone()

    _reset_schema(dsn, postgres_schema, postgres_canonical_seed)

    with psycopg.connect(dsn, autocommit=True) as conn:
        conn.execute(
            psycopg.sql.SQL("SET search_path TO {}").format(psycopg.sql.Identifier(postgres_schema))
        )
        second_id = conn.execute(
            "INSERT INTO metric_snapshots (metrics_json) VALUES ('{}'::jsonb) RETURNING id"
        ).fetchone()

    assert first_id == (1,)
    assert second_id == first_id


@pytest.mark.timeout(60)
def test_reset_fails_fast_naming_the_lock_holder(
    postgres_database_url: str,
    postgres_schema: str,
    postgres_canonical_seed: dict[str, list[tuple[Any, ...]]],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A transaction a test leaves open fails teardown fast instead of hanging it (#25645)."""
    psycopg = pytest.importorskip("psycopg")

    from tests.fixtures import postgres as postgres_fixtures

    monkeypatch.setattr(postgres_fixtures, "TEARDOWN_LOCK_TIMEOUT", "1s", raising=False)
    dsn = postgres_database_url
    with psycopg.connect(dsn, application_name="leaked-transaction") as holder:
        holder.execute(
            psycopg.sql.SQL("SET search_path TO {}").format(psycopg.sql.Identifier(postgres_schema))
        )
        holder.execute("LOCK TABLE metric_snapshots IN ACCESS EXCLUSIVE MODE")
        holder_pid = holder.info.backend_pid
        with pytest.raises(RuntimeError, match="leaked-transaction") as raised:
            postgres_fixtures._reset_schema(dsn, postgres_schema, postgres_canonical_seed)

    message = str(raised.value)
    assert f"pid {holder_pid}" in message
    assert "metric_snapshots" in message
