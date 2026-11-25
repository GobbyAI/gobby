"""In-process recordings of the feedback batch successes a recording daemon cannot reach.

A recording daemon has no reviewer to launch and no assigned reviewer session, so its corpus
holds only the empty-backlog, run-in-progress and failure answers of the feedback batch route
and ``gobby-feedback:submit_review``. The two successes are recorded here instead, over the
real feedback router, store and tool registry against the isolated test hub, with a fake
reviewer that returns fixed findings and a fake task manager that files tasks in memory.

Each recording is one JSON document in ``INPROCESS_DIR``, named after its case:

- ``name`` and ``ledger_key``;
- ``request``: the route's method, path and JSON body, or the tool's server, name and arguments;
- ``response``: the HTTP status and JSON body, or the tool's answer;
- ``db``: the run row and the feedback rows after the call, ids as ordinals;
- ``side_effects``: the tasks the fake task manager filed and whether the report was written.

Run ids, reviewer run ids, timestamps and the report path are replaced by stable placeholders,
so a fresh recording equals the committed one.

The feedback route keys, the prompt path and the config path are read from the product's own
router and config models, so this module spells none of them.
"""

from __future__ import annotations

import json
import re
from pathlib import Path
from typing import Any, cast

from fastapi.routing import APIRoute
from pydantic import BaseModel

from gobby.config.app import DaemonConfig
from gobby.config.sessions import FeedbackReviewConfig, SessionFeedbackConfig
from gobby.servers.routes.feedback import create_feedback_router
from gobby.storage.hub.protocol import HubDatabase

INPROCESS_DIR = Path(__file__).parent / "feedback_inprocess"
# Handler names of the feedback router, which the corpus tables key their rows by.
BATCH_HANDLER = "feedback_review"
LATEST_HANDLER = "feedback_review_latest"
RUN_HANDLER = "feedback_review_run"
OBSERVATIONS_HANDLER = "feedback_observations"
RESULTS_HANDLER = "feedback_results"


def feedback_route_keys() -> dict[str, str]:
    """Ledger keys of the product's feedback routes, by handler name, read from its router.

    The router factory touches its server only when a request arrives, so building it here
    needs none.
    """
    router = create_feedback_router(cast(Any, None))
    keys: dict[str, str] = {}
    for route in router.routes:
        if isinstance(route, APIRoute):
            for method in sorted(route.methods):
                keys[route.endpoint.__name__] = f"HTTP {method} {route.path}"
    return keys


def _field_of(model: type[BaseModel], annotation: type[BaseModel]) -> str:
    """The name of the field of ``model`` typed ``annotation``, or "" when none is."""
    for name, info in model.model_fields.items():
        if info.annotation is annotation:
            return name
    return ""


def prompt_path() -> str:
    """The prompt template path the feedback batch renders by default."""
    return str(FeedbackReviewConfig.model_fields["prompt_path"].default)


def config_prefix() -> str:
    """The dotted daemon config path of the feedback batch settings, with a trailing dot."""
    outer = _field_of(DaemonConfig, SessionFeedbackConfig)
    inner = _field_of(SessionFeedbackConfig, FeedbackReviewConfig)
    return f"{outer}.{inner}." if outer and inner else ""


def product_words() -> re.Pattern[str]:
    """The product's own feedback route, prompt and config words, which name no definition."""
    route = feedback_route_keys().get(BATCH_HANDLER, "").split(" ", 2)[-1]
    path = prompt_path()
    words = {route, path, path.replace("/", " "), config_prefix()}
    ordered = sorted((word for word in words if word), key=len, reverse=True)
    return re.compile("|".join(re.escape(word) for word in ordered), re.I)


_ROUTE_KEYS = feedback_route_keys()
REVIEW_COMPLETED = "feedback_review_post_completed"
SUBMIT_ACCEPTED = "feedback_submit_review_accepted"
CASE_NAMES = (REVIEW_COMPLETED, SUBMIT_ACCEPTED)
LEDGER_KEYS = {
    REVIEW_COMPLETED: _ROUTE_KEYS.get(BATCH_HANDLER, ""),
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
    """Record the feedback batch route completing a batch with a fake reviewer."""
    raise NotImplementedError("the in-process batch recording is not written yet")


def record_submit_accepted(db: HubDatabase, workdir: Path) -> dict[str, Any]:
    """Record ``gobby-feedback:submit_review`` accepting the assigned reviewer's findings."""
    raise NotImplementedError("the in-process submit recording is not written yet")
