"""Each recorded case runs on its own clean database, cloned from the migrated template."""

from __future__ import annotations

import psycopg
import pytest

from tests.contracts import rules_recorder
from tests.fixtures.hub_guard import hub_database_url, maintenance_url

pytestmark = pytest.mark.integration

PROJECT_ID = "00000000-0000-4000-8000-00000000c001"


def test_each_case_gets_its_own_clean_database() -> None:
    names: list[str] = []
    for _ in range(2):
        with rules_recorder._hub_database() as db:
            row = db.fetchone("SELECT current_database() AS name")
            assert row is not None
            names.append(row["name"])
            leaked = db.fetchone("SELECT id FROM projects WHERE id = %s", (PROJECT_ID,))
            assert leaked is None, "a row written by an earlier case is visible"
            db.execute(
                "INSERT INTO projects (id, name) VALUES (%s, %s)",
                (PROJECT_ID, "synthetic-isolation-project"),
            )

    assert len(set(names)) == 2, f"the cases shared a database: {names}"
    with psycopg.connect(maintenance_url(hub_database_url())) as conn:
        left = conn.execute(
            "SELECT datname FROM pg_database WHERE datname = ANY(%s)", (names,)
        ).fetchall()
    assert left == [], f"a case left its database behind: {left}"
