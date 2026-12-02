"""Content GC collects a parent version once the dead overlay that pinned it is purged."""

from __future__ import annotations

import json
import os
import subprocess
import uuid
from pathlib import Path

import pytest

from gobby.code_index.storage import CodeIndexStorage
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.utils.machine_id import get_machine_id
from tests.fixtures.gcode_binary import (
    built_gcode_bin,
    cache_interactive_grant,
    interactive_grant,
)

pytestmark = pytest.mark.integration

DEAD_PINNED = "pkg/dead_pinned.py"
LIVE_PINNED = "pkg/live_pinned.py"
OLD_SOURCE = "def value() -> int:\n    return 1\n"
NEW_SOURCE = "def value() -> int:\n    return 2\n"
PROJECT_ID = "dddddddd-dddd-4ddd-8ddd-000000026136"

_VERSION_SQL = """SELECT COUNT(*) AS cnt FROM code_indexed_files
                  WHERE project_id = %s AND file_path = %s AND content_hash = %s"""
_PINS_SQL = "SELECT COUNT(*) AS cnt FROM code_overlay_pins WHERE overlay_project_id = %s"


def _git(root: Path, *args: str) -> None:
    subprocess.run(
        ["git", "-c", "user.name=t", "-c", "user.email=t@example.invalid", *args],
        cwd=root,
        check=True,
        capture_output=True,
        text=True,
    )


def _run_gcode(gcode_bin: str, root: Path, env: dict[str, str], *args: str) -> str:
    result = subprocess.run(
        [gcode_bin, "--project", str(root), *args],
        cwd=root,
        env=env,
        text=True,
        capture_output=True,
        check=False,
        timeout=30,
    )
    assert result.returncode == 0, result.stderr or result.stdout
    return result.stderr


def _write_sources(root: Path, source: str) -> None:
    for relative in (DEAD_PINNED, LIVE_PINNED):
        path = root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(source)


def _count(db: PostgresHubDatabase, sql: str, *params: str) -> int:
    row = db.fetchone(sql, params)
    assert row is not None
    return int(row["cnt"])


def _content_hash(storage: CodeIndexStorage, project_id: str, file_path: str) -> str:
    indexed = storage.get_file(project_id, file_path)
    assert indexed is not None
    return indexed.content_hash


def test_content_gc_collects_the_version_a_purged_dead_overlay_pinned(
    tmp_path: Path,
    postgres_database_url: str,
    postgres_schema: str,
    postgres_db: PostgresHubDatabase,
    request: pytest.FixtureRequest,
) -> None:
    """A parent version only a dead overlay pinned survives prune until the purge, then goes.

    The dead overlay has a hub row and nothing else: no selector on any machine and no
    registry row. A second overlay that is still live pins another old version, which
    stays through both prunes.
    """
    gcode_bin = built_gcode_bin()
    root = tmp_path / "repo"
    root.mkdir()
    # Content GC retains every candidate under a root whose git history cannot be read, so
    # the root is a repository whose only commit leaves the indexed files untracked.
    _git(root, "init", "--quiet")
    (root / "README").write_text("fixture\n")
    _git(root, "add", "README")
    _git(root, "commit", "--quiet", "-m", "fixture")
    _write_sources(root, OLD_SOURCE)

    separator = "&" if "?" in postgres_database_url else "?"
    scoped_database_url = (
        postgres_database_url + f"{separator}options=-csearch_path%3D{postgres_schema}"
    )
    storage = CodeIndexStorage(postgres_db)
    env = os.environ.copy()
    gobby_home = tmp_path / "gobby-home"
    gobby_home.mkdir()
    machine_id = get_machine_id()
    assert machine_id is not None
    (gobby_home / "machine_id").write_text(machine_id, encoding="utf-8")
    env["GOBBY_HOME"] = str(gobby_home)
    daemon_url = "http://127.0.0.1:1"
    env["GOBBY_DAEMON_URL"] = daemon_url
    env["DATABASE_URL"] = scoped_database_url
    env.setdefault("GCODE_BROKER_TIMEOUT_MS", "1")

    project_meta = root / ".gobby"
    project_meta.mkdir()
    (project_meta / "project.json").write_text(
        json.dumps({"id": PROJECT_ID, "name": "dead-overlay-gc"})
    )
    postgres_db.execute(
        "INSERT INTO projects (id, name) VALUES (%s, %s) ON CONFLICT (id) DO NOTHING",
        (PROJECT_ID, "dead-overlay-gc"),
    )
    postgres_db.execute(
        "INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES (%s, %s, %s)",
        (machine_id, PROJECT_ID, str(root.resolve())),
    )
    grant = interactive_grant(project_id=PROJECT_ID, machine_id=machine_id, dsn=scoped_database_url)
    cache_interactive_grant(gobby_home, daemon_url, grant)
    request.addfinalizer(lambda: storage.delete_project_index(PROJECT_ID))

    _run_gcode(gcode_bin, root, env, "init", "--quiet")
    _run_gcode(gcode_bin, root, env, "index", "--full", "--quiet")
    dead_hash = _content_hash(storage, PROJECT_ID, DEAD_PINNED)
    live_hash = _content_hash(storage, PROJECT_ID, LIVE_PINNED)
    _write_sources(root, NEW_SOURCE)
    _run_gcode(gcode_bin, root, env, "index", "--full", "--quiet")
    assert _content_hash(storage, PROJECT_ID, DEAD_PINNED) != dead_hash
    assert _content_hash(storage, PROJECT_ID, LIVE_PINNED) != live_hash
    # The replaced versions lost their selector; age them past the retention window.
    postgres_db.execute(
        """UPDATE code_indexed_files SET last_referenced_at = NOW() - INTERVAL '30 days'
           WHERE project_id = %s AND content_hash IN (%s, %s)""",
        (PROJECT_ID, dead_hash, live_hash),
    )

    dead_overlay = str(uuid.uuid4())
    live_overlay = str(uuid.uuid4())
    with postgres_db.transaction() as conn:
        for overlay_id in (dead_overlay, live_overlay):
            conn.execute("INSERT INTO code_indexed_projects (id) VALUES (%s)", (overlay_id,))
        conn.execute(
            """INSERT INTO code_indexed_project_states (machine_id, project_id, root_path)
               VALUES (%s, %s, %s)""",
            (machine_id, live_overlay, str(tmp_path / "live-worktree")),
        )
        for overlay_id, file_path, content_hash in (
            (dead_overlay, DEAD_PINNED, dead_hash),
            (live_overlay, LIVE_PINNED, live_hash),
        ):
            conn.execute(
                """INSERT INTO code_overlay_pins
                   (machine_id, overlay_project_id, file_path, source_project_id, content_hash)
                   VALUES (%s, %s, %s, %s, %s)""",
                (machine_id, overlay_id, file_path, PROJECT_ID, content_hash),
            )
    assert dead_overlay in storage.list_orphaned_index_projects()

    before = _run_gcode(gcode_bin, root, env, "prune", "--force", "--retention-days", "1")
    assert _count(postgres_db, _VERSION_SQL, PROJECT_ID, DEAD_PINNED, dead_hash) == 1, (
        f"a version the dead overlay still pins survives prune: {before}"
    )
    assert _count(postgres_db, _VERSION_SQL, PROJECT_ID, LIVE_PINNED, live_hash) == 1, before
    assert "Content GC: 0 version(s)" in before, before

    counts = storage.purge_index_project(dead_overlay)
    assert counts["projects"] == 1, "the dead overlay is purged"
    assert _count(postgres_db, _PINS_SQL, dead_overlay) == 0, "its pin rows go with it"

    after = _run_gcode(gcode_bin, root, env, "prune", "--force", "--retention-days", "1")
    assert _count(postgres_db, _VERSION_SQL, PROJECT_ID, DEAD_PINNED, dead_hash) == 0, (
        f"content GC collects the version only the purged overlay pinned: {after}"
    )
    assert _count(postgres_db, _VERSION_SQL, PROJECT_ID, LIVE_PINNED, live_hash) == 1, (
        f"a version a live overlay pins stays: {after}"
    )
    assert _count(postgres_db, _PINS_SQL, live_overlay) == 1, "the live overlay keeps its pin"
    assert "Content GC: 1 version(s)" in after, after
