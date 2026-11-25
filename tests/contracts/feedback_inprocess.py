"""In-process recordings of the feedback review successes a recording daemon cannot reach.

A recording daemon has no reviewer to launch and no assigned reviewer session, so its corpus
holds only the empty-backlog, run-in-progress and failure answers of ``POST
/api/feedback/review`` and ``gobby-feedback:submit_review``. The two successes are recorded
here instead, over the real feedback router, store and tool registry against the isolated test
hub, with a fake reviewer that returns fixed findings and a fake task manager that files tasks
in memory.

Each recording is one JSON document in ``INPROCESS_DIR``, named after its case:

- ``name`` and ``ledger_key``;
- ``request``: the route's method, path and JSON body, or the tool's server, name and arguments;
- ``response``: the HTTP status and JSON body, or the tool's answer;
- ``db``: the run row and the feedback rows after the call, ids as ordinals;
- ``side_effects``: the tasks the fake task manager filed and whether the report was written.

Run ids, reviewer run ids, timestamps and the report path are replaced by stable placeholders,
so a fresh recording equals the committed one.
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

from gobby.storage.hub.protocol import HubDatabase

INPROCESS_DIR = Path(__file__).parent / "feedback_inprocess"
REVIEW_COMPLETED = "feedback_review_post_completed"
SUBMIT_ACCEPTED = "feedback_submit_review_accepted"
CASE_NAMES = (REVIEW_COMPLETED, SUBMIT_ACCEPTED)
LEDGER_KEYS = {
    REVIEW_COMPLETED: "HTTP POST /api/feedback/review",
    SUBMIT_ACCEPTED: "MCP gobby-feedback:submit_review",
}


def recorded_cases() -> dict[str, dict[str, Any]]:
    """The committed in-process recordings, by case name."""
    if not INPROCESS_DIR.is_dir():
        return {}
    cases: dict[str, dict[str, Any]] = {}
    for path in sorted(INPROCESS_DIR.glob("*.json")):
        document: dict[str, Any] = json.loads(path.read_text())
        cases[str(document.get("name", path.stem))] = document
    return cases


def record_review_completed(db: HubDatabase, workdir: Path) -> dict[str, Any]:
    """Record ``POST /api/feedback/review`` completing a batch with a fake reviewer."""
    raise NotImplementedError("the in-process review recording is not written yet")


def record_submit_accepted(db: HubDatabase, workdir: Path) -> dict[str, Any]:
    """Record ``gobby-feedback:submit_review`` accepting the assigned reviewer's findings."""
    raise NotImplementedError("the in-process submit recording is not written yet")
