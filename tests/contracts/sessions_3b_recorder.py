"""Record the SES-3B contract from the isolated Python oracle."""

from __future__ import annotations

import json
import os
import subprocess
from collections.abc import Mapping
from pathlib import Path
from tempfile import TemporaryDirectory
from typing import Any

from tests.contracts import pilot_replay
from tests.contracts.sessions_3b_jobs import record_jobs
from tests.contracts.sessions_3b_processor import record_processor
from tests.contracts.sessions_3b_public import record_public

CORPUS_DIR = Path(__file__).resolve().parent / "sessions_3b"
REPO_ROOT = CORPUS_DIR.parents[2]


def _oracle_commit() -> str:
    result = subprocess.run(
        ["git", "rev-parse", "HEAD"],
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        check=True,
    )
    return result.stdout.strip()


def _write_json(path: Path, document: Mapping[str, Any]) -> None:
    path.write_text(json.dumps(document, indent=2, sort_keys=True) + "\n", encoding="utf-8")


def main() -> None:
    if os.environ.get("GOBBY_TEST_PROTECT") != "1":
        raise RuntimeError("SES-3B recording requires GOBBY_TEST_PROTECT=1")
    commit = _oracle_commit()
    with TemporaryDirectory(prefix="gobby-sessions-3b-") as scratch:
        groups = pilot_replay.ReplayGroups(("sessions_http", "sessions_mcp"), scratch=Path(scratch))
        try:
            public = record_public(groups)
        finally:
            groups.close()
    shards = {"public": public, "jobs": record_jobs(), "processor": record_processor()}
    cases_dir = CORPUS_DIR / "cases"
    cases_dir.mkdir(parents=True, exist_ok=True)
    for name, cases in shards.items():
        _write_json(cases_dir / f"{name}.json", cases)
    _write_json(
        CORPUS_DIR / "manifest.json",
        {"schema_version": 1, "oracle": {"language": "python", "commit": commit}},
    )


if __name__ == "__main__":
    main()
