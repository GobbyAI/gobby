"""Record the Python oracle for the backup_tasks cross-lane replay (#26997).

Record the native file first (the ignored Rust row ``record_native_backup_fixture``), then run
from the checkout root with an allocated isolated hub and GOBBY_TEST_PROTECT=1:
    uv run --no-sync python -m scripts.port.record_backup_replay

It writes python_backup.jsonl (Python's backup of the seed) and python_restored.json (Python's
restore of each backup file into each destination, as the snapshot both lanes take). Each case
runs on its own migrated database, cloned from the checkout's schema template and dropped
afterwards, under a scratch home bound before either backup stack loads.
"""

from __future__ import annotations

import json
import os
import tempfile
from collections.abc import Iterator
from contextlib import contextmanager
from pathlib import Path
from typing import TYPE_CHECKING, Any

if TYPE_CHECKING:
    import psycopg

    from gobby.storage.hub.postgres import PostgresHubDatabase

FIXTURES = Path(__file__).resolve().parents[2] / "crates/gtasks/tests/fixtures/backup_replay"
# The allocated isolated hubs, as a literal allowlist checked before any connection.
HUBS = frozenset(
    {
        "postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test",
        "postgresql://gobby_test:gobby_test@127.0.0.1:60893/gobby_test",
        "postgresql://gobby_test:gobby_test@127.0.0.1:60894/gobby_test",
        "postgresql://gobby_test:gobby_test@127.0.0.1:60895/gobby_test",
    }
)
SCRATCH_ENV = ("HOME", "GOBBY_HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME", "TMPDIR")
PROJECT = "5e000000-0000-4000-8000-000000000001"
SEEDED_TASKS = 8

SEEDED = ("projects", "sessions", "tasks")
WITH_SESSIONS = ("projects", "sessions")
WITHOUT_SESSIONS = ("projects",)
LWW = ("projects", "sessions", "tasks", "lww")

EdgeKey = tuple[str, str, str]


def _require_isolated_hub() -> str:
    url = os.environ.get("DATABASE_URL", "")
    if url not in HUBS or os.environ.get("GOBBY_TEST_PROTECT") != "1":
        raise SystemExit(
            "record_backup_replay runs only against an allocated isolated hub "
            "with GOBBY_TEST_PROTECT=1"
        )
    return url


@contextmanager
def _scratch_home() -> Iterator[Path]:
    """Bind every home and cache variable under one fresh 0700 root for the whole run."""
    saved = {name: os.environ.get(name) for name in SCRATCH_ENV}
    with tempfile.TemporaryDirectory(prefix="backup-replay-") as raw:
        root = Path(raw).resolve()
        for name in SCRATCH_ENV:
            path = root / name.lower()
            path.mkdir(mode=0o700)
            os.environ[name] = str(path)
        tempfile.tempdir = None
        try:
            yield root
        finally:
            for name, value in saved.items():
                if value is None:
                    os.environ.pop(name, None)
                else:
                    os.environ[name] = value
            tempfile.tempdir = None


def _block(seed: str, name: str) -> str:
    """One labelled block of the seed: from its marker line to the next marker."""
    marker = f"-- block: {name}\n"
    start = seed.index(marker) + len(marker)
    rest = seed[start:]
    end = rest.find("\n-- block: ")
    return rest if end < 0 else rest[:end]


def _edge_key(edge: dict[str, Any]) -> EdgeKey:
    return (str(edge["task_id"]), str(edge["depends_on"]), str(edge["dep_type"]))


def _masked(before: dict[str, Any], after: dict[str, Any]) -> dict[str, Any]:
    """Fixture contract 1, exactly as the Rust rows apply it."""
    existing = {_edge_key(edge): edge["created_at"] for edge in before["dependencies"]}
    ids: set[str] = set()
    present: set[EdgeKey] = set()
    for edge in after["dependencies"]:
        ident = json.dumps(edge["id"])
        if ident in ids:
            raise RuntimeError("duplicate edge id")
        ids.add(ident)
        key = _edge_key(edge)
        fresh = edge.pop("after_start") is True
        edge["id"] = "<edge-id>"
        if key not in existing:
            if not fresh:
                raise RuntimeError(f"restore-inserted edge {key} predates the case")
            edge["created_at"] = "<restored-now>"
        present.add(key)
    after["removed_edges"] = [list(key) for key in sorted(existing) if key not in present]
    return after


def _write_private(path: Path, content: str) -> None:
    descriptor = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(descriptor, "w", encoding="utf-8", newline="") as handle:
        handle.write(content)


def record(url: str, root: Path) -> None:
    # The backup stacks load only here, after the scratch home is bound.
    import psycopg

    from gobby.storage.hub.postgres import PostgresHubDatabase
    from gobby.storage.schema_contract import expected_schema_identity
    from gobby.storage.tasks import LocalTaskManager
    from gobby.sync.tasks import TaskBackupManager
    from tests.fixtures.postgres import isolated_migrated_database

    seed = (FIXTURES / "seed.sql").read_text(encoding="utf-8")
    snapshot_sql = (
        (FIXTURES / "snapshot.sql")
        .read_text(encoding="utf-8")
        .replace("$1", "%(project)s")
        .replace("$2", "%(start)s")
    )
    native = (FIXTURES / "native_backup.jsonl").read_text(encoding="utf-8")
    if len(native.splitlines()) != SEEDED_TASKS:
        raise SystemExit("Record native_backup.jsonl with the ignored Rust row first")

    @contextmanager
    def case(
        blocks: tuple[str, ...],
    ) -> Iterator[tuple[psycopg.Connection[Any], PostgresHubDatabase]]:
        with (
            isolated_migrated_database(url) as case_url,
            psycopg.connect(case_url, autocommit=True) as conn,
        ):
            for name in blocks:
                conn.execute(_block(seed, name).encode())
            db = PostgresHubDatabase(case_url)
            try:
                yield conn, db
            finally:
                db.close()

    def snapshot(conn: psycopg.Connection[Any], start: str) -> dict[str, Any]:
        row = conn.execute(snapshot_sql, {"project": PROJECT, "start": start}).fetchone()
        if row is None:
            raise RuntimeError("snapshot returned no row")
        loaded: dict[str, Any] = json.loads(row[0])
        return loaded

    def restored(blocks: tuple[str, ...], content: str) -> dict[str, Any]:
        with case(blocks) as (conn, db):
            path = root / "tasks.jsonl"
            path.unlink(missing_ok=True)
            _write_private(path, content)
            conn.execute("SET TIME ZONE 'UTC'")
            start_row = conn.execute("SELECT clock_timestamp()::text").fetchone()
            if start_row is None:
                raise RuntimeError("clock_timestamp returned no row")
            start = str(start_row[0])
            before = snapshot(conn, start)
            TaskBackupManager(LocalTaskManager(db), backup_path=path).restore(PROJECT)
            return _masked(before, snapshot(conn, start))

    with case(SEEDED) as (_conn, db):
        path = root / "python.jsonl"
        count = TaskBackupManager(LocalTaskManager(db), backup_path=path).backup(PROJECT)
        if count != SEEDED_TASKS:
            raise RuntimeError(f"Python backup wrote {count} tasks")
        python = path.read_bytes().decode("utf-8")

    cases = {
        "python_into_empty_sessions": restored(WITH_SESSIONS, python),
        "python_into_empty_no_sessions": restored(WITHOUT_SESSIONS, python),
        "native_into_empty_sessions": restored(WITH_SESSIONS, native),
        "native_into_empty_no_sessions": restored(WITHOUT_SESSIONS, native),
        "python_lww": restored(LWW, python),
        "native_lww": restored(LWW, native),
    }
    document = {
        "schema_root_hash": expected_schema_identity()["assets_root_hash"],
        "cases": cases,
    }
    (FIXTURES / "python_backup.jsonl").write_bytes(python.encode("utf-8"))
    (FIXTURES / "python_restored.json").write_text(
        json.dumps(document, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )


def main() -> None:
    url = _require_isolated_hub()
    with _scratch_home() as root:
        record(url, root)


if __name__ == "__main__":
    main()
