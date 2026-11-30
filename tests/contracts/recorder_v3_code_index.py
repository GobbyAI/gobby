"""The code-index startup of a recording family: a fixture project indexed by the run's gcode.

A family that records code-index cases declares a ``code_index_project`` startup key: an object
whose ``files`` map a one-segment file name to its source text. Before the daemon starts,
``prepare_code_index_project`` seeds the project (a fixed project id, its checkout under the run
home, registered for the run machine, as a case's project seed is) and writes the files there.
Once the daemon is up, ``index_code_index_project`` runs the run's own gcode build (the
``native-bin`` copy the daemon resolves) against that daemon: it clears the project's code graph
on the test stack's FalkorDB, whose code graph name is fixed, and indexes the checkout with its
graph and vector projections written synchronously. gcode takes its grant from the run's daemon
through the run home; its environment is an explicit allowlist, so nothing in this process's
environment reaches it.

The startup ``sql`` key, applied by ``apply_startup_sql``, runs each named seed file against the
run database before the daemon starts, so a named group can start a daemon from damaged state.
"""

from __future__ import annotations

import json
import subprocess
import time
from collections.abc import Mapping, Sequence
from pathlib import Path, PurePosixPath
from typing import Any

from gobby.storage.hub.postgres import PostgresHubDatabase
from tests.contracts.recorder_v3_isolation import NATIVE_BIN_NAME, SYSTEM_PATH_DIRS
from tests.contracts.recorder_v3_seeds import _bound_machine, _seed_project, case_project_id

CODE_INDEX_PROJECT_KEY = "code_index_project"
SQL_KEY = "sql"
PROJECT_NAME = "code_index_project"
PROJECT_ID = case_project_id(PROJECT_NAME)
SEED_DIR = Path(__file__).resolve().parent / "v3" / "seeds"
GCODE_TIMEOUT_SECONDS = 300
SYNC_CAP_SECONDS = 120.0
SYNC_POLL_SECONDS = 0.25


class CodeIndexStartupError(RuntimeError):
    """The code-index project block is malformed, or its project could not be indexed."""


def _files(block: Any) -> dict[str, str]:
    files = block.get("files") if isinstance(block, Mapping) else None
    if not isinstance(files, Mapping) or not files or set(block) != {"files"}:
        raise CodeIndexStartupError(f"{CODE_INDEX_PROJECT_KEY} holds exactly a files object")
    checked: dict[str, str] = {}
    for name, text in files.items():
        path = PurePosixPath(str(name))
        if len(path.parts) != 1 or path.name.startswith(".") or not isinstance(text, str):
            raise CodeIndexStartupError(f"{name!r} is not a one-segment file name with text")
        checked[str(name)] = text
    return checked


def project_checkout(run_root: Path) -> Path:
    """Where the fixture project's checkout lies under the run root."""
    from tests.contracts.recorder_v3_seeds import HOME_NAME

    return run_root / HOME_NAME / "projects" / PROJECT_NAME


def prepare_code_index_project(
    block: Any, *, database: PostgresHubDatabase, run_root: Path, machine_id: str
) -> Path:
    """Seed the fixture project and write its files; return its checkout."""
    files = _files(block)
    with _bound_machine(machine_id):
        project_id, checkout = _seed_project(PROJECT_NAME, {}, database=database, run_root=run_root)
    if project_id != PROJECT_ID:
        raise CodeIndexStartupError("the fixture project was seeded under another id")
    for name, text in sorted(files.items()):
        (checkout / name).write_text(text, encoding="utf-8")
    # gcode indexes a git checkout only; the repository needs no commit.
    subprocess.run(
        ["git", "init", "--quiet", str(checkout)],
        env={"PATH": ":".join(SYSTEM_PATH_DIRS), "HOME": str(checkout)},
        capture_output=True,
        check=True,
        timeout=GCODE_TIMEOUT_SECONDS,
    )
    return checkout


def list_files(run_root: Path) -> list[str]:
    """The fixture project's source files, by name."""
    checkout = project_checkout(run_root)
    return sorted(path.name for path in checkout.iterdir() if path.is_file())


def apply_startup_sql(names: Sequence[str], *, database: PostgresHubDatabase) -> None:
    """Run each named seed file against the run database, in order, before the daemon starts."""
    for name in names:
        path = PurePosixPath(str(name))
        if path.is_absolute() or ".." in path.parts or path.suffix != ".sql":
            raise CodeIndexStartupError(f"the startup sql {name!r} is not a relative .sql name")
        text = (SEED_DIR / path).read_text(encoding="utf-8")
        with database.transaction() as connection:
            connection.execute(text)


def _gcode_env(home: Path, daemon_url: str) -> dict[str, str]:
    return {
        "PATH": ":".join(SYSTEM_PATH_DIRS),
        "HOME": str(home),
        "GOBBY_HOME": str(home),
        "GOBBY_DAEMON_URL": daemon_url,
        "GOBBY_TEST_PROTECT": "1",
        "LANG": "C.UTF-8",
    }


def _gcode(run_root: Path, home: Path, daemon_url: str, *args: str) -> dict[str, Any]:
    checkout = project_checkout(run_root)
    result = subprocess.run(
        [str(run_root / NATIVE_BIN_NAME / "gcode"), *args],
        cwd=checkout,
        env=_gcode_env(home, daemon_url),
        capture_output=True,
        text=True,
        timeout=GCODE_TIMEOUT_SECONDS,
        check=False,
    )
    if result.returncode != 0:
        raise CodeIndexStartupError(
            f"gcode {args[0]} exited {result.returncode}: {result.stderr.strip()[-2000:]}"
        )
    parsed = json.loads(result.stdout) if result.stdout.strip() else {}
    return parsed if isinstance(parsed, dict) else {"result": parsed}


def _unsynced(database_url: str) -> int:
    import psycopg

    with psycopg.connect(database_url, autocommit=True) as connection:
        row = connection.execute(
            "SELECT count(*) FROM code_indexed_files WHERE project_id = %s"
            " AND NOT (graph_synced AND vectors_synced)",
            (PROJECT_ID,),
        ).fetchone()
    return int(row[0]) if row else 0


def index_code_index_project(
    *, run_root: Path, home: Path, daemon_url: str, database_url: str
) -> dict[str, Any]:
    """Clear the project's code graph, index its checkout with the run's gcode, and wait until
    every indexed file has its graph and vector projections; return gcode's index summary."""
    _gcode(run_root, home, daemon_url, "graph", "clear", "--project-id", PROJECT_ID)
    checkout = str(project_checkout(run_root))
    summary = _gcode(
        run_root,
        home,
        daemon_url,
        "index",
        "--project",
        checkout,
        "--full",
        "--sync-projections",
        "--format",
        "json",
    )
    projections = summary.get("projections") or {}
    failed = sorted(
        name for name in ("graph", "vector") if (projections.get(name) or {}).get("status") != "ok"
    )
    if failed or summary.get("indexed_files") != len(list_files(run_root)):
        raise CodeIndexStartupError(f"gcode left the fixture project unindexed: {summary}")
    deadline = time.monotonic() + SYNC_CAP_SECONDS
    while (left := _unsynced(database_url)) > 0:
        if time.monotonic() >= deadline:
            raise CodeIndexStartupError(f"{left} indexed file(s) kept unsynced projections")
        time.sleep(SYNC_POLL_SECONDS)
    return summary
