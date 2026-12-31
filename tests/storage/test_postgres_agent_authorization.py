"""Integration tests for scoped PostgreSQL managed-agent principals."""

from __future__ import annotations

import json
import os
import re
from collections.abc import Iterator
from contextlib import contextmanager
from dataclasses import dataclass, replace
from pathlib import Path
from typing import Any
from uuid import UUID, uuid4

import psycopg
import pytest
from psycopg import sql
from psycopg.conninfo import conninfo_to_dict, make_conninfo
from psycopg.rows import dict_row

from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.schema_contract import apply_schema
from gobby.workflows.dirty_edit_grants import record_dirty_path_approval
from tests.fixtures.postgres import (
    TEST_USER_EMAIL,
    TEST_USER_ID,
    TEST_USER_NAME,
    TEST_USER_PASSWORD_HASH,
)

pytestmark = pytest.mark.integration

AUTH_SCHEMA = "gobby_agent_auth"
CAPABILITY_ROLE = "gobby_gcode_capability"
ISSUER_ROLE = "gobby_agent_issuer"
RUNTIME_ROLE = "gobby_daemon_runtime"


@dataclass(frozen=True)
class AuthorizationFixture:
    database_url: str
    project_id: UUID
    other_project_id: UUID
    session_id: UUID
    agent_run_id: UUID
    machine_id: UUID
    other_session_id: UUID
    other_agent_run_id: UUID
    other_machine_id: UUID
    execution_id: UUID
    other_execution_id: UUID
    role_name: str
    other_role_name: str
    password: str
    other_password: str

    @property
    def agent_url(self) -> str:
        return _agent_url(self.database_url, self.role_name, self.password, self.execution_id)

    @property
    def other_agent_url(self) -> str:
        return _agent_url(
            self.database_url,
            self.other_role_name,
            self.other_password,
            self.other_execution_id,
        )


def _agent_url(database_url: str, role_name: str, password: str, execution_id: UUID) -> str:
    parsed = conninfo_to_dict(database_url)
    parsed.update(
        user=role_name,
        password=password,
        application_name=f"gobby-agent-{execution_id}",
    )
    return make_conninfo("", **parsed)


def _require_isolated_hub(database_url: str) -> None:
    from tests.fixtures.postgres import _LOOPBACK_HOSTS, _TEST_SCHEMA_PREFIX

    parsed = conninfo_to_dict(database_url)
    assert parsed.get("host") in _LOOPBACK_HOSTS
    assert parsed.get("port") == "60892"
    # ``postgres_database_url`` yields a throwaway ``gobby_test_<pid>_<nonce>``
    # database per worker; the hub's own ``gobby_test`` is never handed out.
    assert str(parsed.get("dbname", "")).startswith(_TEST_SCHEMA_PREFIX)


def _as_runtime(
    conn: psycopg.Connection[Any],
    statement: str,
    params: tuple[Any, ...],
) -> Any:
    conn.execute(f"SET ROLE {RUNTIME_ROLE}")
    try:
        row = conn.execute(statement, params).fetchone()
        assert row is not None
        return row[0] if len(row) == 1 else row
    finally:
        conn.execute("RESET ROLE")


def _issue_on(
    conn: psycopg.Connection[Any],
    *,
    session_id: UUID,
    agent_run_id: UUID,
    machine_id: UUID,
    execution_id: UUID,
    password: str,
) -> tuple[str, int]:
    """Issue to the run named by the execution; the session keeps its own run afterwards."""
    if execution_id != agent_run_id:
        conn.execute(
            """
            INSERT INTO public.agent_runs (id, parent_session_id, machine_id, provider, prompt)
            VALUES (%s, %s, %s, 'codex', 'authorization fixture')
            ON CONFLICT (id) DO NOTHING
            """,
            (execution_id, session_id, machine_id),
        )
        conn.execute(
            "UPDATE public.sessions SET agent_run_id = %s WHERE id = %s",
            (execution_id, session_id),
        )
    try:
        row = _as_runtime(
            conn,
            f"""
            SELECT * FROM {AUTH_SCHEMA}.issue_principal(
                %s, 'agent_run', %s, %s, %s, NOW() + INTERVAL '30 minutes', %s
            )
            """,
            (execution_id, session_id, execution_id, machine_id, password),
        )
    finally:
        if execution_id != agent_run_id:
            conn.execute(
                "UPDATE public.sessions SET agent_run_id = %s WHERE id = %s",
                (agent_run_id, session_id),
            )
    return str(row[0]), int(row[1])


def _issue(
    conn: psycopg.Connection[Any],
    fixture: AuthorizationFixture,
    execution_id: UUID,
    password: str,
) -> tuple[str, int]:
    return _issue_on(
        conn,
        session_id=fixture.session_id,
        agent_run_id=fixture.agent_run_id,
        machine_id=fixture.machine_id,
        execution_id=execution_id,
        password=password,
    )


def _seed(conn: psycopg.Connection[Any], fixture: AuthorizationFixture) -> None:
    conn.execute(
        "INSERT INTO public.projects (id, name) VALUES (%s, %s), (%s, %s)",
        (
            fixture.project_id,
            f"agent-auth-{fixture.project_id}",
            fixture.other_project_id,
            f"agent-auth-{fixture.other_project_id}",
        ),
    )
    conn.execute(
        """
        INSERT INTO public.users (id, email, name, password_hash)
        VALUES (%s, %s, %s, %s)
        ON CONFLICT (id) DO NOTHING
        """,
        (TEST_USER_ID, TEST_USER_EMAIL, TEST_USER_NAME, TEST_USER_PASSWORD_HASH),
    )
    for machine_id, hostname in (
        (fixture.machine_id, "agent-auth-test"),
        (fixture.other_machine_id, "agent-auth-test-other"),
    ):
        conn.execute(
            "INSERT INTO public.machines (id, hostname, owner_user_id) VALUES (%s, %s, %s)",
            (machine_id, hostname, TEST_USER_ID),
        )
    for session_id, machine_id in (
        (fixture.session_id, fixture.machine_id),
        (fixture.other_session_id, fixture.other_machine_id),
    ):
        conn.execute(
            """
            INSERT INTO public.sessions (id, external_id, machine_id, source, project_id)
            VALUES (%s, %s, %s, 'codex', %s)
            """,
            (session_id, f"agent-auth-{session_id}", machine_id, fixture.project_id),
        )
    for agent_run_id, session_id, machine_id in (
        (fixture.agent_run_id, fixture.session_id, fixture.machine_id),
        (fixture.other_agent_run_id, fixture.other_session_id, fixture.other_machine_id),
    ):
        conn.execute(
            """
            INSERT INTO public.agent_runs (id, parent_session_id, machine_id, provider, prompt)
            VALUES (%s, %s, %s, 'codex', 'authorization fixture')
            """,
            (agent_run_id, session_id, machine_id),
        )
        conn.execute(
            "UPDATE public.sessions SET agent_run_id = %s WHERE id = %s",
            (agent_run_id, session_id),
        )
    for machine_id in (fixture.machine_id, fixture.other_machine_id):
        conn.execute(
            """
            INSERT INTO public.project_checkouts
                (machine_id, project_id, root_path)
            VALUES (%s, %s, %s)
            """,
            (machine_id, fixture.project_id, f"/tmp/checkout-{machine_id}"),
        )
    for project_id in (fixture.project_id, fixture.other_project_id):
        conn.execute(
            "INSERT INTO public.code_indexed_projects (id) VALUES (%s)",
            (project_id,),
        )
        conn.execute(
            """
            INSERT INTO public.code_indexed_project_states
                (machine_id, project_id, root_path, total_files, total_symbols,
                 last_indexed_at, index_duration_ms)
            VALUES (%s, %s, %s, 1, 1, NOW(), 1)
            """,
            (fixture.machine_id, project_id, f"/tmp/{project_id}"),
        )
        conn.execute(
            """
            INSERT INTO public.code_indexed_files
                (id, project_id, file_path, language, content_hash, symbol_count, byte_size)
            VALUES (%s, %s, 'src/lib.rs', 'rust', %s, 1, 10)
            """,
            (uuid4(), project_id, f"hash-{project_id}"),
        )
        conn.execute(
            """
            INSERT INTO public.code_symbols (
                id, project_id, file_path, name, qualified_name, kind, language,
                byte_start, byte_end, line_start, line_end, content_hash,
                file_content_hash
            ) VALUES (%s, %s, 'src/lib.rs', %s, %s, 'function', 'rust', 0, 10, 1, 1, %s, %s)
            """,
            (
                uuid4(),
                project_id,
                f"symbol_{str(project_id).replace('-', '_')}",
                f"crate::symbol_{str(project_id).replace('-', '_')}",
                f"hash-{project_id}",
                f"hash-{project_id}",
            ),
        )
        conn.execute(
            """
            INSERT INTO public.code_content_chunks
                (id, project_id, file_path, chunk_index, line_start, line_end, content,
                 language, content_hash)
            VALUES (%s, %s, 'src/lib.rs', 0, 1, 1, %s, 'rust', %s)
            """,
            (uuid4(), project_id, f"content-{project_id}", f"hash-{project_id}"),
        )


def _cleanup(conn: psycopg.Connection[Any], fixture: AuthorizationFixture) -> None:
    execution_ids = conn.execute(
        f"SELECT DISTINCT managed_execution_id FROM {AUTH_SCHEMA}.principal_bindings "
        "WHERE session_id IN (%s, %s) AND revoked_at IS NULL",
        (fixture.session_id, fixture.other_session_id),
    ).fetchall()
    for (execution_id,) in execution_ids:
        _as_runtime(
            conn,
            f"SELECT {AUTH_SCHEMA}.revoke_principal(%s, NULL)",
            (execution_id,),
        )
    for table in (
        "code_content_chunks",
        "code_calls",
        "code_imports",
        "code_symbols",
        "code_indexed_files",
        "code_index_projection_cleanup_pending",
        "code_index_prune_dirty_projects",
    ):
        conn.execute(
            f"DELETE FROM public.{table} WHERE project_id IN (%s, %s)",
            (fixture.project_id, fixture.other_project_id),
        )
    conn.execute(
        "DELETE FROM public.code_indexed_projects WHERE id IN (%s, %s)",
        (fixture.project_id, fixture.other_project_id),
    )
    conn.execute(
        "UPDATE public.sessions SET agent_run_id = NULL WHERE id IN (%s, %s)",
        (fixture.session_id, fixture.other_session_id),
    )
    conn.execute(
        "DELETE FROM public.project_checkouts WHERE machine_id IN (%s, %s)",
        (fixture.machine_id, fixture.other_machine_id),
    )
    conn.execute(
        "DELETE FROM public.agent_runs WHERE parent_session_id IN (%s, %s)",
        (fixture.session_id, fixture.other_session_id),
    )
    conn.execute(
        "DELETE FROM public.sessions WHERE id IN (%s, %s)",
        (fixture.session_id, fixture.other_session_id),
    )
    conn.execute(
        "DELETE FROM public.machines WHERE id IN (%s, %s)",
        (fixture.machine_id, fixture.other_machine_id),
    )
    conn.execute(
        "DELETE FROM public.projects WHERE id IN (%s, %s)",
        (fixture.project_id, fixture.other_project_id),
    )


@contextmanager
def _authorization_fixture(postgres_database_url: str) -> Iterator[AuthorizationFixture]:
    _require_isolated_hub(postgres_database_url)
    # The fixture reaper's per-process shape, so a killed run's database is reclaimed.
    database_name = f"gobby_test_{os.getpid()}_{uuid4().hex[:12]}"
    parameters = conninfo_to_dict(postgres_database_url)
    parameters["dbname"] = database_name
    isolated_url = make_conninfo("", **parameters)
    with psycopg.connect(postgres_database_url, autocommit=True) as admin:
        admin.execute(sql.SQL("CREATE DATABASE {}").format(sql.Identifier(database_name)))
    try:
        with psycopg.connect(isolated_url, autocommit=True) as connection:
            connection.execute("CREATE EXTENSION pg_search")
        apply_schema(isolated_url)
        fixture = AuthorizationFixture(
            database_url=isolated_url,
            project_id=uuid4(),
            other_project_id=uuid4(),
            session_id=uuid4(),
            agent_run_id=uuid4(),
            machine_id=uuid4(),
            other_session_id=uuid4(),
            other_agent_run_id=uuid4(),
            other_machine_id=uuid4(),
            execution_id=uuid4(),
            other_execution_id=uuid4(),
            role_name="",
            other_role_name="",
            password=f"agent-test-{uuid4()}",
            other_password=f"agent-test-other-{uuid4()}",
        )
        with psycopg.connect(isolated_url, autocommit=True) as conn:
            try:
                _seed(conn, fixture)
                role_name, generation = _issue(
                    conn, fixture, fixture.execution_id, fixture.password
                )
                assert generation == 1
                other_role_name, other_generation = _issue_on(
                    conn,
                    session_id=fixture.other_session_id,
                    agent_run_id=fixture.other_agent_run_id,
                    machine_id=fixture.other_machine_id,
                    execution_id=fixture.other_execution_id,
                    password=fixture.other_password,
                )
                assert other_generation == 1
                fixture = replace(fixture, role_name=role_name, other_role_name=other_role_name)
                yield fixture
            finally:
                _cleanup(conn, fixture)
    finally:
        with psycopg.connect(postgres_database_url, autocommit=True) as admin:
            admin.execute(sql.SQL("DROP DATABASE {}").format(sql.Identifier(database_name)))


@pytest.fixture(scope="module")
def authorization_fixture(postgres_database_url: str) -> Iterator[AuthorizationFixture]:
    with _authorization_fixture(postgres_database_url) as fixture:
        yield fixture


@pytest.fixture
def fresh_authorization_fixture(postgres_database_url: str) -> Iterator[AuthorizationFixture]:
    with _authorization_fixture(postgres_database_url) as fixture:
        yield fixture


def _ids(conn: psycopg.Connection[Any], statement: str) -> set[UUID]:
    return {row[0] for row in conn.execute(statement).fetchall()}


def _denied(conn: psycopg.Connection[Any], statement: str) -> None:
    with pytest.raises(psycopg.Error):
        conn.execute(statement)


def test_roles_memberships_functions_and_rls_are_hardened(
    authorization_fixture: AuthorizationFixture,
) -> None:
    fixture = authorization_fixture
    with psycopg.connect(fixture.database_url, autocommit=True, row_factory=dict_row) as conn:
        roles = {
            row["rolname"]: row
            for row in conn.execute(
                """
                SELECT rolname, rolcanlogin, rolcreaterole, rolbypassrls
                FROM pg_roles WHERE rolname IN (%s, %s, %s)
                """,
                (ISSUER_ROLE, CAPABILITY_ROLE, RUNTIME_ROLE),
            ).fetchall()
        }
        assert set(roles) == {ISSUER_ROLE, CAPABILITY_ROLE, RUNTIME_ROLE}
        assert all(not row["rolcanlogin"] and not row["rolbypassrls"] for row in roles.values())
        assert roles[ISSUER_ROLE]["rolcreaterole"] is True
        assert roles[RUNTIME_ROLE]["rolcreaterole"] is False
        membership = conn.execute(
            """
            SELECT admin_option, inherit_option, set_option FROM pg_auth_members
            WHERE roleid = %s::regrole AND member = %s::regrole
            """,
            (CAPABILITY_ROLE, fixture.role_name),
        ).fetchone()
        assert membership == {
            "admin_option": False,
            "inherit_option": True,
            "set_option": False,
        }
        issuer_membership = conn.execute(
            """
            SELECT admin_option, inherit_option, set_option FROM pg_auth_members
            WHERE roleid = %s::regrole AND member = %s::regrole
            """,
            (CAPABILITY_ROLE, ISSUER_ROLE),
        ).fetchone()
        assert issuer_membership == {
            "admin_option": True,
            "inherit_option": False,
            "set_option": False,
        }
        project_scope_parallelism = conn.execute(
            """
            SELECT p.proparallel
            FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
            WHERE n.nspname = %s AND p.proname = 'current_project_id'
            """,
            (AUTH_SCHEMA,),
        ).fetchone()
        assert project_scope_parallelism == {"proparallel": "s"}
        functions = conn.execute(
            """
            SELECT p.proname, p.prosecdef, p.proconfig,
                   has_function_privilege('public', p.oid, 'EXECUTE') AS public_execute,
                   has_function_privilege(%s, p.oid, 'EXECUTE') AS runtime_execute
            FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
            WHERE n.nspname = %s AND p.proname = ANY(%s)
            """,
            (
                RUNTIME_ROLE,
                AUTH_SCHEMA,
                ["issue_principal", "rotate_principal", "revoke_principal", "reconcile_principal"],
            ),
        ).fetchall()
        assert len(functions) == 4
        for row in functions:
            settings = set(row["proconfig"] or [])
            assert row["prosecdef"] is True
            assert f"search_path={AUTH_SCHEMA}, pg_temp" in settings
            assert "createrole_self_grant=" in settings
            assert row["public_execute"] is False
            assert row["runtime_execute"] is True
        rls = conn.execute(
            """
            SELECT relname, relrowsecurity, relforcerowsecurity FROM pg_class
            WHERE relnamespace = 'public'::regnamespace
              AND relname = ANY(%s)
            """,
            (
                [
                    "projects",
                    "code_indexed_projects",
                    "code_indexed_files",
                    "code_symbols",
                    "code_imports",
                    "code_calls",
                    "code_content_chunks",
                    "code_index_projection_cleanup_pending",
                    "code_index_prune_dirty_projects",
                    "project_checkouts",
                ],
            ),
        ).fetchall()
        assert len(rls) == 10
        assert all(row["relrowsecurity"] and row["relforcerowsecurity"] for row in rls)


def test_representative_search_symbol_index_freshness_graph_vector_and_status_sql(
    authorization_fixture: AuthorizationFixture,
) -> None:
    fixture = authorization_fixture
    with psycopg.connect(fixture.agent_url, autocommit=True) as agent:
        assert agent.execute("SELECT current_user, session_user").fetchone() == (
            fixture.role_name,
            fixture.role_name,
        )
        assert _ids(agent, "SELECT id FROM code_indexed_projects") == {fixture.project_id}
        assert _ids(agent, "SELECT project_id FROM code_symbols") == {fixture.project_id}
        assert _ids(agent, "SELECT project_id FROM code_content_chunks") == {fixture.project_id}
        assert (
            agent.execute(
                "SELECT name FROM code_symbols WHERE project_id = %s",
                (fixture.other_project_id,),
            ).fetchone()
            is None
        )
        assert (
            agent.execute(
                "UPDATE code_indexed_files SET graph_synced = TRUE WHERE project_id = %s",
                (fixture.project_id,),
            ).rowcount
            == 1
        )
        assert (
            agent.execute(
                "UPDATE code_indexed_files SET vectors_synced = TRUE WHERE project_id = %s",
                (fixture.project_id,),
            ).rowcount
            == 1
        )
        assert (
            agent.execute(
                "UPDATE code_indexed_files SET content_hash = content_hash WHERE project_id = %s",
                (fixture.other_project_id,),
            ).rowcount
            == 0
        )


def test_scoped_content_search_keeps_bm25_pushdown_and_project_isolation(
    authorization_fixture: AuthorizationFixture,
) -> None:
    """The gcode read policy must stay one qual so ParadeDB can push the BM25 query down.

    Written as `project_id = a() OR project_id = b()`, the policy gave ParadeDB an
    OR of two non-constant legs, which it cannot render as a Tantivy filter, so it
    degraded the query to `"indexed_query":"all"` -- every document in the index.
    The collapsed scan also lost its row estimate, and the planner then put it on
    the inner side of a nested loop and re-ran it once per indexed file: 54.5s for
    a query the table owner answers in 0.06s, which timed out every native Ask
    bind (#22279). `= ANY (ARRAY[...])` is the same predicate and pushes down.

    Asserting the plan is a real ParadeDB scan first keeps this from passing
    vacuously on a fixture small enough to prefer a sequential scan.
    """
    fixture = authorization_fixture
    search = (
        "SELECT c.project_id FROM code_content_chunks c "
        "WHERE c.content @@@ 'content' ORDER BY pdb.score(c.id) DESC LIMIT 10"
    )
    with psycopg.connect(fixture.agent_url, autocommit=True) as agent:
        agent.execute("SET enable_seqscan = off")
        plan = "\n".join(row[0] for row in agent.execute(f"EXPLAIN {search}").fetchall())
        assert "Tantivy Query" in plan, plan
        assert '"indexed_query":"all"' not in plan, plan
        # The restriction itself is unchanged: still only the bound project.
        assert _ids(agent, search) == {fixture.project_id}


def test_project_checkouts_are_machine_isolated_lock_only_and_daemon_writable(
    authorization_fixture: AuthorizationFixture,
) -> None:
    """Machine-isolated lock-only project_checkouts capability plus daemon CRUD."""
    fixture = authorization_fixture
    privilege_relations = {
        str(entry["relation"])
        for entry in json.loads(
            (
                Path(__file__).resolve().parents[2]
                / "crates/gcode/security/managed_postgres_privileges.json"
            ).read_text()
        )["relations"]
    }
    assert "project_checkouts" in privilege_relations
    checkout_select = (
        "SELECT machine_id, project_id, root_path FROM project_checkouts ORDER BY machine_id"
    )
    checkout_lock = "SELECT machine_id, project_id, root_path FROM project_checkouts FOR SHARE"
    with psycopg.connect(fixture.database_url, autocommit=True, row_factory=dict_row) as admin:
        policies = {
            row["polname"]: row
            for row in admin.execute(
                """
                SELECT pol.polname, pol.polcmd::text AS polcmd
                FROM pg_policy pol
                JOIN pg_class rel ON rel.oid = pol.polrelid
                WHERE rel.relname = 'project_checkouts'
                """
            ).fetchall()
        }
        assert "gobby_daemon_runtime_access" in policies
        assert "gobby_migration_owner_access" in policies
        assert policies["gobby_gcode_project_read"]["polcmd"] == "r"
        assert policies["gobby_gcode_project_update"]["polcmd"] == "w"
        assert "gobby_gcode_project_insert" not in policies
        assert "gobby_gcode_project_delete" not in policies
        grants = admin.execute(
            """
            SELECT
                has_table_privilege(%s, 'project_checkouts', 'INSERT') AS daemon_insert,
                has_table_privilege(%s, 'project_checkouts', 'UPDATE') AS daemon_update,
                has_table_privilege(%s, 'project_checkouts', 'DELETE') AS daemon_delete,
                has_column_privilege(%s, 'project_checkouts', 'root_path', 'SELECT')
                    AS capability_select,
                has_column_privilege(%s, 'project_checkouts', 'root_path', 'UPDATE')
                    AS capability_update,
                has_column_privilege(%s, 'projects', 'deleted_at', 'SELECT')
                    AS deleted_at_select
            """,
            (
                RUNTIME_ROLE,
                RUNTIME_ROLE,
                RUNTIME_ROLE,
                CAPABILITY_ROLE,
                CAPABILITY_ROLE,
                CAPABILITY_ROLE,
            ),
        ).fetchone()
        assert grants is not None
        assert grants["daemon_insert"] is True
        assert grants["daemon_update"] is True
        assert grants["daemon_delete"] is True
        assert grants["capability_select"] is True
        assert grants["capability_update"] is True
        assert grants["deleted_at_select"] is True
        assert (
            admin.execute(
                """
            SELECT 1 FROM information_schema.columns
            WHERE table_schema = 'public' AND table_name = 'projects'
              AND column_name = 'repo_path'
            """
            ).fetchone()
            is None
        )

    extra_root = f"/tmp/daemon-checkout-{uuid4()}"
    with psycopg.connect(fixture.database_url, autocommit=True) as admin:
        inserted = _as_runtime(
            admin,
            """
            INSERT INTO public.project_checkouts (machine_id, project_id, root_path)
            VALUES (%s, %s, %s)
            RETURNING root_path
            """,
            (fixture.machine_id, fixture.other_project_id, extra_root),
        )
        assert inserted == extra_root
        updated_root = f"{extra_root}-rebound"
        updated = _as_runtime(
            admin,
            """
            UPDATE public.project_checkouts SET root_path = %s
            WHERE machine_id = %s AND project_id = %s
            RETURNING root_path
            """,
            (updated_root, fixture.machine_id, fixture.other_project_id),
        )
        assert updated == updated_root
        deleted = _as_runtime(
            admin,
            """
            DELETE FROM public.project_checkouts
            WHERE machine_id = %s AND project_id = %s
            RETURNING machine_id
            """,
            (fixture.machine_id, fixture.other_project_id),
        )
        assert deleted == fixture.machine_id

    with psycopg.connect(fixture.agent_url, autocommit=True) as agent:
        rows = agent.execute(checkout_select).fetchall()
        assert rows == [
            (fixture.machine_id, fixture.project_id, f"/tmp/checkout-{fixture.machine_id}")
        ]
        locked = agent.execute(checkout_lock).fetchall()
        assert locked == rows
        _denied(
            agent,
            "INSERT INTO project_checkouts (machine_id, project_id, root_path) "
            f"VALUES ('{fixture.machine_id}', '{fixture.project_id}', '/tmp/denied')",
        )
        _denied(
            agent,
            "UPDATE project_checkouts SET root_path = '/tmp/mutated' "
            f"WHERE machine_id = '{fixture.machine_id}'",
        )
        _denied(
            agent,
            f"DELETE FROM project_checkouts WHERE machine_id = '{fixture.machine_id}'",
        )
        live = agent.execute("SELECT id FROM projects WHERE deleted_at IS NULL").fetchall()
        assert {row[0] for row in live} == {fixture.project_id}
        with pytest.raises(psycopg.errors.UndefinedColumn):
            agent.execute("SELECT repo_path FROM projects").fetchall()

    with psycopg.connect(fixture.other_agent_url, autocommit=True) as other:
        rows = other.execute(checkout_select).fetchall()
        assert rows == [
            (
                fixture.other_machine_id,
                fixture.project_id,
                f"/tmp/checkout-{fixture.other_machine_id}",
            )
        ]
        assert other.execute(checkout_lock).fetchall() == rows
        _denied(
            other,
            "UPDATE project_checkouts SET root_path = '/tmp/other-mutated'",
        )


def test_search_path_transactions_prepared_role_and_session_spoofs_fail_closed(
    authorization_fixture: AuthorizationFixture,
) -> None:
    fixture = authorization_fixture
    with psycopg.connect(fixture.agent_url, autocommit=True) as agent:
        agent.execute(f"SET search_path = pg_temp, public, {AUTH_SCHEMA}")
        agent.execute(
            "SELECT set_config('gobby.project_id', %s::text, false)",
            (fixture.other_project_id,),
        )
        assert _ids(agent, "SELECT id FROM code_indexed_projects") == {fixture.project_id}
        agent.execute(
            "PREPARE cross_project(UUID) AS SELECT id FROM code_indexed_projects WHERE id = $1"
        )
        execute_cross_project = sql.SQL("EXECUTE cross_project({})").format(
            sql.Literal(fixture.other_project_id)
        )
        assert agent.execute(execute_cross_project).fetchall() == []
        with agent.transaction():
            agent.execute("SET LOCAL search_path = public, pg_temp")
            agent.execute(
                "SELECT set_config('gobby.project_id', %s::text, true)",
                (fixture.other_project_id,),
            )
            assert (
                agent.execute(
                    "SELECT id FROM code_indexed_projects WHERE id = %s",
                    (fixture.other_project_id,),
                ).fetchall()
                == []
            )
        for statement in (
            f"SET ROLE {CAPABILITY_ROLE}",
            f"SET ROLE {RUNTIME_ROLE}",
            f"SET ROLE {ISSUER_ROLE}",
            f"ALTER ROLE {fixture.role_name} CREATEROLE",
            "SET SESSION AUTHORIZATION gobby_test",
        ):
            _denied(agent, statement)


def test_ownership_disabled_rls_public_defaults_and_operator_relations_are_denied(
    authorization_fixture: AuthorizationFixture,
) -> None:
    fixture = authorization_fixture
    probe = f"agent_default_probe_{uuid4().hex}"
    with psycopg.connect(fixture.database_url, autocommit=True) as admin:
        admin.execute(
            f"CREATE FUNCTION public.{probe}() RETURNS integer LANGUAGE sql AS 'SELECT 1'"
        )
        try:
            with psycopg.connect(fixture.agent_url, autocommit=True) as agent:
                for statement in (
                    "ALTER TABLE code_symbols OWNER TO gobby_gcode_capability",
                    "ALTER TABLE code_symbols DISABLE ROW LEVEL SECURITY",
                    "CREATE TEMP TABLE agent_escape(id integer)",
                    "CREATE TABLE public.agent_escape(id integer)",
                    "SELECT * FROM sessions",
                    "SELECT * FROM config_store",
                    "SELECT * FROM schema_migrations",
                    f"SELECT * FROM {AUTH_SCHEMA}.principal_bindings",
                    f"SELECT public.{probe}()",
                ):
                    with pytest.raises(psycopg.Error):
                        agent.execute(statement)
        finally:
            admin.execute(f"DROP FUNCTION public.{probe}()")


def test_managed_execution_cannot_record_an_operator_dirty_path_approval(
    authorization_fixture: AuthorizationFixture, tmp_path: Path
) -> None:
    fixture = authorization_fixture
    agent_db = PostgresHubDatabase(fixture.agent_url)
    try:
        with pytest.raises(psycopg.Error):
            record_dirty_path_approval(
                agent_db,
                str(fixture.session_id),
                checkout_root=str(tmp_path),
                paths=["a.txt"],
                approved_by="agent",
                reason="test",
            )
    finally:
        agent_db.close()
    with psycopg.connect(fixture.database_url, row_factory=dict_row) as admin:
        stored = admin.execute(
            "SELECT count(*) AS n FROM session_variables WHERE session_id = %s",
            (fixture.session_id,),
        ).fetchone()

    assert stored == {"n": 0}


@pytest.mark.parametrize(
    "function_name",
    [
        "issue_principal",
        "issue_tool_principal",
        "issue_maintenance_principal",
        "issue_or_reuse_interactive_principal",
        "rotate_principal",
        "rotate_interactive_principal",
    ],
)
def test_managed_password_functions_pin_scram(
    authorization_fixture: AuthorizationFixture, function_name: str
) -> None:
    with psycopg.connect(authorization_fixture.database_url, autocommit=True) as admin:
        rows = admin.execute(
            "SELECT p.proconfig @> ARRAY['password_encryption=scram-sha-256'] "
            "FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace "
            "WHERE n.nspname = %s AND p.proname = %s "
            "AND (p.prosrc LIKE '%%CREATE ROLE%%' OR p.prosrc LIKE '%%ALTER ROLE%%PASSWORD%%')",
            (AUTH_SCHEMA, function_name),
        ).fetchall()
        assert rows, function_name
        assert all(row == (True,) for row in rows), function_name


@pytest.mark.parametrize("operation", ["issue", "reissue", "rotate"])
def test_managed_passwords_override_md5_without_changing_caller(
    authorization_fixture: AuthorizationFixture, operation: str
) -> None:
    fixture = authorization_fixture
    execution_id = uuid4()
    with psycopg.connect(fixture.database_url, autocommit=True) as admin:
        if operation != "issue":
            _issue(admin, fixture, execution_id, f"initial-{uuid4()}")
        if operation == "reissue":
            _as_runtime(admin, f"SELECT {AUTH_SCHEMA}.revoke_principal(%s)", (execution_id,))
        admin.execute("SET password_encryption = 'md5'")
        if operation == "rotate":
            role, generation = _as_runtime(
                admin,
                f"SELECT * FROM {AUTH_SCHEMA}.rotate_principal(%s, "
                "NOW() + INTERVAL '30 minutes', %s)",
                (execution_id, f"rotated-{uuid4()}"),
            )
        else:
            role, generation = _issue(admin, fixture, execution_id, f"issued-{uuid4()}")
        assert int(generation) == (1 if operation == "issue" else 2)
        # Never retrieve the password verifier itself, even on an assertion failure.
        assert admin.execute(
            "SELECT rolpassword LIKE 'SCRAM-SHA-256$%%' FROM pg_authid WHERE rolname = %s",
            (role,),
        ).fetchone() == (True,)
        assert admin.execute("SHOW password_encryption").fetchone() == ("md5",)


def test_lifecycle_uses_derived_quoted_roles_and_reconciles_expiry(
    authorization_fixture: AuthorizationFixture,
) -> None:
    fixture = authorization_fixture
    with psycopg.connect(fixture.database_url, autocommit=True) as admin:
        rotated = _as_runtime(
            admin,
            f"SELECT * FROM {AUTH_SCHEMA}.rotate_principal(%s, NOW() + INTERVAL '45 minutes', %s)",
            (fixture.execution_id, f"rotated-{uuid4()}"),
        )
        rotated_role = str(rotated[0])
        assert int(rotated[1]) == 2
        assert re.fullmatch(r"gobby_agent_[0-9a-f]{32}_2", rotated_role)
        assert (
            _as_runtime(
                admin,
                f"SELECT {AUTH_SCHEMA}.revoke_principal(%s, %s)",
                (fixture.execution_id, 2),
            )
            == 1
        )
        rotated_role_row = admin.execute("SELECT to_regrole(%s)", (rotated_role,)).fetchone()
        assert rotated_role_row is not None
        assert rotated_role_row[0] is None

        expiring_execution = uuid4()
        expiring_role, _ = _issue(admin, fixture, expiring_execution, f"expiring-{uuid4()}")
        admin.execute(
            f"UPDATE {AUTH_SCHEMA}.principal_bindings "
            "SET issued_at = NOW() - INTERVAL '2 seconds', "
            "expires_at = NOW() - INTERVAL '1 second' "
            "WHERE managed_execution_id = %s",
            (expiring_execution,),
        )
        assert (
            _as_runtime(
                admin,
                f"SELECT {AUTH_SCHEMA}.reconcile_principal(%s)",
                (expiring_execution,),
            )
            == 1
        )
        expiring_role_row = admin.execute("SELECT to_regrole(%s)", (expiring_role,)).fetchone()
        assert expiring_role_row is not None
        assert expiring_role_row[0] is None


def test_operator_inventory_is_secret_free_and_drain_removes_login_authority(
    authorization_fixture: AuthorizationFixture,
) -> None:
    fixture = authorization_fixture
    with psycopg.connect(fixture.database_url, autocommit=True) as admin:
        row = _as_runtime(
            admin,
            f"""
            SELECT managed_execution_id, owner_kind, project_id, login_capable,
                   active_sessions
            FROM {AUTH_SCHEMA}.list_active_principals()
            WHERE managed_execution_id = %s
            """,
            (fixture.execution_id,),
        )
        assert row == (
            fixture.execution_id,
            "agent_run",
            fixture.project_id,
            True,
            0,
        )

        drained = _as_runtime(
            admin,
            f"SELECT {AUTH_SCHEMA}.drain_ephemeral_principals()",
            (),
        )
        assert drained >= 1
        role = admin.execute("SELECT to_regrole(%s)", (fixture.role_name,)).fetchone()
        assert role is not None
        assert role[0] is None
        active = admin.execute(
            f"SELECT count(*) FROM {AUTH_SCHEMA}.principal_bindings "
            "WHERE managed_execution_id = %s AND revoked_at IS NULL",
            (fixture.execution_id,),
        ).fetchone()
        assert active == (0,)


def _role_can_login(cluster: psycopg.Connection[Any], role_name: str) -> bool:
    row = cluster.execute(
        "SELECT rolcanlogin FROM pg_roles WHERE rolname = %s",
        (role_name,),
    ).fetchone()
    assert row is not None
    return bool(row[0])


def _assert_bystander_still_connects(
    cluster_url: str,
    bystander: AuthorizationFixture,
) -> None:
    with psycopg.connect(cluster_url, autocommit=True) as cluster:
        assert _role_can_login(cluster, bystander.role_name) is True
        assert cluster.execute(
            "SELECT pg_has_role(%s, %s, 'MEMBER')",
            (bystander.role_name, CAPABILITY_ROLE),
        ).fetchone() == (True,)
    with psycopg.connect(bystander.agent_url) as conn:
        assert conn.execute("SELECT 1").fetchone() == (1,)


def test_issued_role_records_the_database_and_schema_that_own_it(
    postgres_database_url: str,
) -> None:
    with _authorization_fixture(postgres_database_url) as fixture:
        with psycopg.connect(fixture.database_url, autocommit=True) as admin:
            database_name = admin.execute("SELECT current_database()").fetchone()
            owner_marker = admin.execute(
                "SELECT shobj_description(role.oid, 'pg_authid') "
                "FROM pg_roles AS role WHERE role.rolname = %s",
                (fixture.role_name,),
            ).fetchone()
        assert database_name is not None
        assert owner_marker == (f"{database_name[0]}:{AUTH_SCHEMA}",)


def test_drain_does_not_disable_a_role_bound_in_another_database(
    postgres_database_url: str,
) -> None:
    with _authorization_fixture(postgres_database_url) as draining:
        with _authorization_fixture(postgres_database_url) as bystander:
            with psycopg.connect(draining.database_url, autocommit=True) as admin:
                _as_runtime(admin, f"SELECT {AUTH_SCHEMA}.drain_ephemeral_principals()", ())
            _assert_bystander_still_connects(postgres_database_url, bystander)


def test_reconcile_does_not_disable_a_role_bound_in_another_database(
    postgres_database_url: str,
) -> None:
    with _authorization_fixture(postgres_database_url) as reconciling:
        with _authorization_fixture(postgres_database_url) as bystander:
            with psycopg.connect(reconciling.database_url, autocommit=True) as admin:
                _as_runtime(
                    admin,
                    f"SELECT {AUTH_SCHEMA}.reconcile_daemon(%s)",
                    (reconciling.machine_id,),
                )
            _assert_bystander_still_connects(postgres_database_url, bystander)


def test_drain_still_reaps_an_unbound_role_this_database_owns(
    postgres_database_url: str,
) -> None:
    with _authorization_fixture(postgres_database_url) as fixture:
        with psycopg.connect(fixture.database_url, autocommit=True) as admin:
            admin.execute(
                f"DELETE FROM {AUTH_SCHEMA}.principal_audit_events WHERE role_name = %s",
                (fixture.role_name,),
            )
            admin.execute(
                f"DELETE FROM {AUTH_SCHEMA}.principal_bindings WHERE role_name = %s",
                (fixture.role_name,),
            )
            drained = _as_runtime(admin, f"SELECT {AUTH_SCHEMA}.drain_ephemeral_principals()", ())
            assert drained >= 1
            role = admin.execute("SELECT to_regrole(%s)", (fixture.role_name,)).fetchone()
            assert role is not None
            assert role[0] is None


def test_drain_leaves_an_unbound_role_without_an_ownership_marker_alone(
    postgres_database_url: str,
) -> None:
    unmarked_role = f"gobby_agent_{uuid4().hex}_1"
    with psycopg.connect(postgres_database_url, autocommit=True) as admin:
        admin.execute(sql.SQL("CREATE ROLE {} LOGIN").format(sql.Identifier(unmarked_role)))
    try:
        with _authorization_fixture(postgres_database_url) as fixture:
            with psycopg.connect(fixture.database_url, autocommit=True) as admin:
                _as_runtime(admin, f"SELECT {AUTH_SCHEMA}.drain_ephemeral_principals()", ())
        with psycopg.connect(postgres_database_url, autocommit=True) as cluster:
            assert _role_can_login(cluster, unmarked_role) is True
    finally:
        with psycopg.connect(postgres_database_url, autocommit=True) as admin:
            admin.execute(sql.SQL("DROP ROLE IF EXISTS {}").format(sql.Identifier(unmarked_role)))


def test_crafted_missing_expired_and_duplicate_issue_inputs_are_rejected(
    fresh_authorization_fixture: AuthorizationFixture,
) -> None:
    fixture = fresh_authorization_fixture
    with psycopg.connect(fixture.database_url, autocommit=True) as admin:
        admin.execute(f"SET ROLE {RUNTIME_ROLE}")
        try:
            statements = (
                (
                    f"SELECT * FROM {AUTH_SCHEMA}.issue_principal(%s, 'agent_run', %s, %s, %s, "
                    "NOW() + INTERVAL '5 minutes', 'password')",
                    (fixture.agent_run_id, uuid4(), fixture.agent_run_id, fixture.machine_id),
                ),
                (
                    f"SELECT * FROM {AUTH_SCHEMA}.issue_principal(%s, 'crafted-owner', %s, %s, %s, "
                    "NOW() + INTERVAL '5 minutes', 'password')",
                    (
                        fixture.agent_run_id,
                        fixture.session_id,
                        fixture.agent_run_id,
                        fixture.machine_id,
                    ),
                ),
                (
                    f"SELECT * FROM {AUTH_SCHEMA}.issue_principal(%s, 'agent_run', %s, %s, %s, "
                    "NOW() - INTERVAL '1 second', 'password')",
                    (
                        fixture.agent_run_id,
                        fixture.session_id,
                        fixture.agent_run_id,
                        fixture.machine_id,
                    ),
                ),
                (
                    f"SELECT * FROM {AUTH_SCHEMA}.issue_principal(%s, 'agent_run', %s, %s, %s, "
                    "NOW() + INTERVAL '5 minutes', 'password')",
                    (
                        fixture.execution_id,
                        fixture.session_id,
                        fixture.execution_id,
                        fixture.machine_id,
                    ),
                ),
                (
                    f"SELECT * FROM {AUTH_SCHEMA}.issue_principal(%s::uuid, 'agent_run', %s, %s, %s, "
                    "NOW() + INTERVAL '5 minutes', 'password')",
                    (
                        "not-a-uuid'; CREATE ROLE escaped; --",
                        fixture.session_id,
                        fixture.agent_run_id,
                        fixture.machine_id,
                    ),
                ),
            )
            for statement, params in statements:
                with pytest.raises(psycopg.Error):
                    admin.execute(statement, params)
        finally:
            admin.execute("RESET ROLE")


def test_daemon_registry_and_principal_lifetime_bound_are_enforced(
    authorization_fixture: AuthorizationFixture,
) -> None:
    fixture = authorization_fixture
    execution_id = fixture.agent_run_id
    with psycopg.connect(fixture.database_url, autocommit=True) as admin:
        registered = _as_runtime(
            admin,
            f"SELECT {AUTH_SCHEMA}.heartbeat_daemon(%s, INTERVAL '2 minutes')",
            (fixture.machine_id,),
        )
        assert registered == fixture.machine_id

        registry = admin.execute(
            f"SELECT lease_expires_at > heartbeat_at FROM {AUTH_SCHEMA}.daemon_registry "
            "WHERE machine_id = %s",
            (fixture.machine_id,),
        ).fetchone()
        assert registry == (True,)

        with pytest.raises(psycopg.errors.InvalidParameterValue):
            _as_runtime(
                admin,
                f"""SELECT * FROM {AUTH_SCHEMA}.issue_principal(
                    %s, 'agent_run', %s, %s, %s,
                    NOW() + INTERVAL '24 hours 1 second', %s
                )""",
                (
                    execution_id,
                    fixture.session_id,
                    fixture.agent_run_id,
                    fixture.machine_id,
                    f"too-long-{uuid4()}",
                ),
            )

        binding = admin.execute(
            f"SELECT 1 FROM {AUTH_SCHEMA}.principal_bindings WHERE managed_execution_id = %s",
            (execution_id,),
        ).fetchone()
        assert binding is None


def _resolve_tool_session(conn: psycopg.Connection[Any], session_id: UUID) -> dict[str, Any] | None:
    conn.execute(f"SET ROLE {RUNTIME_ROLE}")
    try:
        return conn.execute(
            f"SELECT * FROM {AUTH_SCHEMA}.resolve_tool_session(%s)",
            (session_id,),
        ).fetchone()
    finally:
        conn.execute("RESET ROLE")


def test_resolve_tool_session_returns_checkout_root_and_machine_id(  # tdd-red window
    authorization_fixture: AuthorizationFixture,
) -> None:
    fixture = authorization_fixture
    with psycopg.connect(fixture.database_url, autocommit=True, row_factory=dict_row) as conn:
        row = _resolve_tool_session(conn, fixture.session_id)
    assert row is not None
    assert "repo_path" not in row
    assert row["session_id"] == fixture.session_id
    assert row["project_id"] == fixture.project_id
    assert row["machine_id"] == fixture.machine_id
    assert row["root_path"] == f"/tmp/checkout-{fixture.machine_id}"


def test_resolve_tool_session_allows_null_root_path_without_primary_checkout(  # tdd-red window
    authorization_fixture: AuthorizationFixture,
) -> None:
    fixture = authorization_fixture
    with psycopg.connect(fixture.database_url, autocommit=True, row_factory=dict_row) as conn:
        conn.execute(
            "DELETE FROM public.project_checkouts WHERE machine_id = %s AND project_id = %s",
            (fixture.machine_id, fixture.project_id),
        )
        row = _resolve_tool_session(conn, fixture.session_id)
    assert row is not None
    assert "root_path" in row
    assert row["root_path"] is None
    assert row["machine_id"] == fixture.machine_id


def test_resolve_tool_session_returns_no_row_for_expired_session(  # tdd-red window
    authorization_fixture: AuthorizationFixture,
) -> None:
    fixture = authorization_fixture
    with psycopg.connect(fixture.database_url, autocommit=True, row_factory=dict_row) as conn:
        conn.execute(
            "UPDATE public.sessions SET status = 'expired' WHERE id = %s",
            (fixture.session_id,),
        )
        row = _resolve_tool_session(conn, fixture.session_id)
    assert row is None


def test_resolve_tool_session_returns_no_row_for_deleted_session(  # tdd-red window
    authorization_fixture: AuthorizationFixture,
) -> None:
    fixture = authorization_fixture
    with psycopg.connect(fixture.database_url, autocommit=True, row_factory=dict_row) as conn:
        conn.execute(
            "UPDATE public.sessions SET status = 'deleted' WHERE id = %s",
            (fixture.session_id,),
        )
        row = _resolve_tool_session(conn, fixture.session_id)
    assert row is None


def test_managed_checkout_reads_only_registered_local_sibling_overlays(
    fresh_authorization_fixture: AuthorizationFixture,
) -> None:
    """Registration grants live reads to ordinary seats; writes remain frozen."""
    fixture = fresh_authorization_fixture
    roots = [f"/tmp/sibling-{uuid4()}" for _ in range(6)]
    with (
        psycopg.connect(fixture.database_url, autocommit=True) as owner,
        psycopg.connect(fixture.agent_url, autocommit=True) as agent,
    ):
        binding = agent.execute(
            "SELECT gobby_agent_auth.current_project_id(), "
            "gobby_agent_auth.current_code_overlay_project_id()"
        ).fetchone()
        assert binding == (fixture.project_id, None)
        overlay_ids: list[UUID] = []
        try:
            for index, root in enumerate(roots):
                row = owner.execute(
                    "SELECT gobby_agent_auth.code_index_project_id(%s)", (root,)
                ).fetchone()
                assert row is not None
                overlay_ids.append(row[0])
                owner.execute("INSERT INTO code_indexed_projects(id) VALUES (%s)", (row[0],))
                if index == 5:
                    continue  # Index metadata cannot authorize an unregistered checkout.
                table, column = (
                    ("clones", "clone_path") if index == 1 else ("worktrees", "worktree_path")
                )
                owner.execute(
                    sql.SQL(
                        "INSERT INTO {}(id, project_id, machine_id, branch_name, {}, status) "
                        "VALUES (%s, %s, %s, %s, %s, %s)"
                    ).format(sql.Identifier(table), sql.Identifier(column)),
                    (
                        uuid4(),
                        fixture.other_project_id if index == 2 else fixture.project_id,
                        fixture.other_machine_id if index == 3 else fixture.machine_id,
                        root,
                        root,
                        "removed" if index == 4 else "active",
                    ),
                )
            visible = _ids(agent, "SELECT id FROM code_indexed_projects")
            assert set(overlay_ids[:2]) <= visible
            assert not set(overlay_ids[2:]) & visible
            for overlay_id in overlay_ids[:2]:
                with pytest.raises(psycopg.errors.InsufficientPrivilege):
                    agent.execute(
                        "INSERT INTO code_indexed_files(id, project_id, file_path, language, "
                        "content_hash) VALUES (%s, %s, 'denied.rs', 'rust', 'denied')",
                        (uuid4(), overlay_id),
                    )
                assert (
                    agent.execute(
                        "DELETE FROM code_indexed_projects WHERE id = %s", (overlay_id,)
                    ).rowcount
                    == 0
                )
            owner.execute(
                "UPDATE worktrees SET status = 'removed' WHERE worktree_path = %s", (roots[0],)
            )
            assert overlay_ids[0] not in _ids(agent, "SELECT id FROM code_indexed_projects")
            owner.execute("DELETE FROM clones WHERE clone_path = %s", (roots[1],))
            assert overlay_ids[1] not in _ids(agent, "SELECT id FROM code_indexed_projects")
        finally:
            owner.execute("DELETE FROM worktrees WHERE worktree_path = ANY(%s)", (roots,))
            owner.execute("DELETE FROM clones WHERE clone_path = ANY(%s)", (roots,))
            owner.execute("DELETE FROM code_indexed_projects WHERE id = ANY(%s)", (overlay_ids,))


QUERY_READONLY_ROLE = "gobby_query_readonly"


def _run_as(
    conn: psycopg.Connection[Any], role: str, statement: str, params: tuple[Any, ...] = ()
) -> Any:
    """Run one statement as `role`; return its rows, or its rowcount when it returns none."""
    conn.execute(f"SET ROLE {role}")
    try:
        cursor = conn.execute(statement, params)
        return cursor.fetchall() if cursor.description is not None else cursor.rowcount
    finally:
        conn.execute("RESET ROLE")


def _task_ids(conn: psycopg.Connection[Any], role: str) -> set[UUID]:
    return {row[0] for row in _run_as(conn, role, "SELECT id FROM public.tasks")}


def test_plan_coverage_reads_are_bound_to_the_seat_project(
    fresh_authorization_fixture: AuthorizationFixture,
) -> None:
    """Db-mode plan coverage reads tasks as a seat, bound to that seat's project (#25804).

    The seat's login role inherits gobby_gcode_capability, which may SELECT tasks and
    task_dependencies only for its own project. The roles that already read these tables
    keep their access, and no role gains a write it did not have.
    """
    if os.environ.get("GOBBY_TEST_GDAEMON") != "checkout":
        # The installed gdaemon predates migration 490; prove the candidate schema instead.
        pytest.skip("needs the candidate schema: run with GOBBY_TEST_GDAEMON=checkout")
    fixture = fresh_authorization_fixture
    own_task, other_task = uuid4(), uuid4()
    with psycopg.connect(fixture.database_url, autocommit=True) as owner:
        try:
            for task_id, project_id in (
                (own_task, fixture.project_id),
                (other_task, fixture.other_project_id),
            ):
                _run_as(
                    owner,
                    RUNTIME_ROLE,
                    "INSERT INTO public.tasks (id, project_id, title, priority, task_type, "
                    "validation_criteria, created_at, updated_at) "
                    "VALUES (%s, %s, %s, 2, 'task', 'coverage read proof', NOW(), NOW())",
                    (task_id, project_id, f"coverage-{task_id}"),
                )
            # One edge owned by each project. The seat may see only the edge its task owns.
            _run_as(
                owner,
                RUNTIME_ROLE,
                "INSERT INTO public.task_dependencies (task_id, depends_on, dep_type) "
                "VALUES (%s, %s, 'blocks'), (%s, %s, 'blocks')",
                (own_task, other_task, other_task, own_task),
            )

            with psycopg.connect(fixture.agent_url, autocommit=True) as agent:
                assert _ids(agent, "SELECT id FROM public.tasks") == {own_task}
                edges = agent.execute("SELECT task_id, depends_on FROM public.task_dependencies")
                assert edges.fetchall() == [(own_task, other_task)]
                with pytest.raises(psycopg.errors.InsufficientPrivilege):
                    agent.execute(
                        "INSERT INTO public.tasks (id, project_id, title, priority, task_type, "
                        "validation_criteria, created_at, updated_at) "
                        "VALUES (%s, %s, 'denied', 2, 'task', 'denied', NOW(), NOW())",
                        (uuid4(), fixture.project_id),
                    )

            assert {own_task, other_task} <= _task_ids(owner, RUNTIME_ROLE)
            renamed = _run_as(
                owner,
                RUNTIME_ROLE,
                "UPDATE public.tasks SET title = 'renamed' WHERE id = %s",
                (other_task,),
            )
            assert renamed == 1

            assert {own_task, other_task} <= _task_ids(owner, ISSUER_ROLE)
            with pytest.raises(psycopg.errors.InsufficientPrivilege):
                _run_as(
                    owner,
                    ISSUER_ROLE,
                    "UPDATE public.tasks SET title = 'denied' WHERE id = %s",
                    (own_task,),
                )

            assert {own_task, other_task} <= _task_ids(owner, QUERY_READONLY_ROLE)
            with pytest.raises(psycopg.errors.InsufficientPrivilege):
                _run_as(
                    owner,
                    QUERY_READONLY_ROLE,
                    "UPDATE public.tasks SET title = 'denied' WHERE id = %s",
                    (own_task,),
                )
        finally:
            owner.execute(
                "DELETE FROM public.task_dependencies WHERE task_id IN (%s, %s)",
                (own_task, other_task),
            )
            owner.execute("DELETE FROM public.tasks WHERE id IN (%s, %s)", (own_task, other_task))
