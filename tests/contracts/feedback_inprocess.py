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
- ``side_effects``: the prompts the fake reviewer was given (batch only), the tasks the fake
  task manager filed (batch only), whether the report was written and its text.

Run ids, reviewer run ids, timestamps and the report path are replaced by stable placeholders,
so a fresh recording equals the committed one.

The feedback route keys, the prompt path and the config path are read from the product's own
router and config models, so this module spells none of them.
"""

from __future__ import annotations

import asyncio
import json
import re
from dataclasses import asdict
from datetime import UTC, datetime, timedelta
from pathlib import Path
from types import SimpleNamespace
from typing import Any, cast

import httpx
from fastapi import FastAPI
from fastapi.routing import APIRoute
from pydantic import BaseModel

from gobby.config.app import DaemonConfig
from gobby.config.sessions import FeedbackReviewConfig, SessionFeedbackConfig
from gobby.feedback.actions import GOBBY_PROJECT_NAME
from gobby.feedback.agent import FeedbackReviewerProtocol, FeedbackReviewerResult
from gobby.feedback.service import FeedbackReviewService
from gobby.feedback.storage import FeedbackReviewStore
from gobby.mcp_proxy.tools.feedback import create_feedback_registry
from gobby.servers.routes.feedback import create_feedback_router
from gobby.storage.agents import LocalAgentRunManager
from gobby.storage.hub.protocol import HubDatabase
from gobby.utils.session_context import SessionContext, reset_session_context, set_session_context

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


def write_recordings(db: HubDatabase, workdir: Path) -> list[Path]:
    """Record both successes and write them to ``INPROCESS_DIR``, one file per case.

    Each recording seeds fixed ids, so ``db`` must be a fresh database for each call.
    """
    INPROCESS_DIR.mkdir(exist_ok=True)
    written: list[Path] = []
    for name, record in (
        (REVIEW_COMPLETED, record_review_completed),
        (SUBMIT_ACCEPTED, record_submit_accepted),
    ):
        path = INPROCESS_DIR / f"{name}.json"
        path.write_text(json.dumps(record(db, workdir / name), indent=2) + "\n")
        written.append(path)
        _clear_seed(db)
    return written


# Fixed seed identities; the machine is one the test hub seeds.
_MACHINE_ID = "21000000-0000-4000-8000-000000000002"
_PROJECT_ID = "0b5f0000-0000-4000-8000-000000000d00"
_SESSION_ID = "0b5f0000-0000-4000-8000-000000000d01"
_FEEDBACK_IDS = ("0b5f0000-0000-4000-8000-000000000d11", "0b5f0000-0000-4000-8000-000000000d12")
_PROMPT_ID = "0b5f0000-0000-4000-8000-000000000d21"
_REVIEWER_RUN_ID = "0b5f0000-0000-4000-8000-000000000d31"
_FIRST_AT = datetime(2026, 8, 1, 12, 0, tzinfo=UTC)
_SEEDED_TIMES = frozenset(_FIRST_AT + timedelta(minutes=index) for index in range(2))
_SUMMARY = "# Synthetic synthesis\n\nThe synthetic observations were verified."
_PROMPT = "Synthetic prompt."
_REVIEWER_SEAT = "synthetic-findings-seat"


def _findings() -> dict[str, Any]:
    """One actionable cluster that files a task and one retained cluster."""
    first, second = _FEEDBACK_IDS
    return {
        "clusters": [
            {
                "observation_ids": [first],
                "cited_paths": [],
                "implementation_paths": [],
                "theme": "synthetic theme d11",
                "classification": "defect",
                "proposed_task": {
                    "title": "Synthetic filed fix",
                    "description": "Synthetic description.",
                    "verification_evidence": "Synthetic verification.",
                },
                "digest_note": "Synthetic digest note d11.",
            },
            {
                "observation_ids": [second],
                "cited_paths": [],
                "implementation_paths": [],
                "theme": "synthetic theme d12",
                "classification": "noise",
                "proposed_task": None,
                "digest_note": "Synthetic digest note d12.",
            },
        ]
    }


def _seed(db: HubDatabase, project_name: str) -> None:
    """A project, one of its sessions and two unreviewed feedback rows of that session."""
    db.execute(
        "INSERT INTO projects (id, name, created_at, updated_at) VALUES (%s, %s, %s, %s)",
        (_PROJECT_ID, project_name, _FIRST_AT, _FIRST_AT),
    )
    db.execute(
        "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num,"
        " created_at, updated_at) VALUES (%s, %s, %s, 'claude', %s, 'active', 7, %s, %s)",
        (_SESSION_ID, "feedback-inprocess/seeded", _MACHINE_ID, _PROJECT_ID, _FIRST_AT, _FIRST_AT),
    )
    for index, feedback_id in enumerate(_FEEDBACK_IDS):
        db.execute(
            "INSERT INTO session_feedback (id, session_id, source, kind, evidence, impact,"
            " frequency, reviewed, created_at)"
            " VALUES (%s, %s, 'survey', 'friction', %s, 'synthetic impact', 'repeated', FALSE, %s)",
            (
                feedback_id,
                _SESSION_ID,
                f"synthetic evidence {index + 1}",
                _FIRST_AT + timedelta(minutes=index),
            ),
        )


def _clear_seed(db: HubDatabase) -> None:
    """Remove what one recording seeded and wrote, so the next starts from the same state."""
    db.execute("DELETE FROM session_feedback WHERE session_id = %s", (_SESSION_ID,))
    db.execute("DELETE FROM feedback_review_runs")
    db.execute("DELETE FROM agent_runs WHERE id = %s", (_REVIEWER_RUN_ID,))
    db.execute("DELETE FROM prompts WHERE id = %s", (_PROMPT_ID,))
    db.execute("DELETE FROM sessions WHERE id = %s", (_SESSION_ID,))
    db.execute("DELETE FROM projects WHERE id = %s", (_PROJECT_ID,))


# The one method of the reviewer protocol, read from the protocol rather than spelled.
_REVIEWER_METHOD = next(
    name
    for name, item in vars(FeedbackReviewerProtocol).items()
    if not name.startswith("_") and callable(item)
)


class _FixedReviewer:
    """A reviewer that returns fixed findings and records the prompt it was given.

    It serves the reviewer protocol's method under the protocol's own name.
    """

    def __init__(self, report_path: Path) -> None:
        self.report_path = report_path
        self.prompts: list[str] = []
        setattr(self, _REVIEWER_METHOD, self._answer)

    async def _answer(
        self, prompt: str, *, run_id: str, timeout_seconds: float
    ) -> FeedbackReviewerResult:
        self.prompts.append(prompt)
        return FeedbackReviewerResult(
            agent_run_id=_REVIEWER_RUN_ID,
            findings=_findings(),
            summary_md=_SUMMARY,
            report_path=str(self.report_path),
        )


class _TaskLedger:
    """An in-memory task manager: it holds no task before the batch and files into a list."""

    def __init__(self) -> None:
        self.created: list[SimpleNamespace] = []

    def get_task(self, task_id: str, project_id: str | None = None) -> Any | None:
        return next((task for task in self.created if task.id == task_id), None)

    def list_tasks(
        self,
        *,
        project_id: str | None = None,
        closed: bool | None = None,
        title_like: str | None = None,
        label: str | None = None,
        limit: int = 50,
        offset: int = 0,
        sort_by: str = "hierarchy",
        sort_order: str = "asc",
    ) -> list[Any]:
        rows = [] if closed is True else list(self.created)
        wanted = (title_like or "").casefold()
        rows = [row for row in rows if wanted in str(row.title).casefold()]
        rows = [row for row in rows if not label or label in (row.labels or [])]
        return rows[offset : offset + limit]

    def create_task(
        self,
        project_id: str,
        title: str,
        description: str | None = None,
        *,
        priority: int = 2,
        labels: list[str] | None = None,
        category: str | None = None,
        validation_criteria: str | None = None,
        parent_task_id: str | None = None,
        task_type: str = "task",
    ) -> Any:
        task = SimpleNamespace(
            id=f"{task_type}-{len(self.created) + 1}",
            project_id=project_id,
            title=title,
            description=description,
            priority=priority,
            labels=labels,
            category=category,
            validation_criteria=validation_criteria,
            parent_task_id=parent_task_id,
            task_type=task_type,
        )
        self.created.append(task)
        return task

    def update_task(self, task_id: str, *, description: str) -> Any:
        task = next(task for task in self.created if task.id == task_id)
        task.description = description
        return task


def _plain(value: Any) -> Any:
    """``value`` as JSON data, datetimes as ISO strings."""
    return json.loads(
        json.dumps(
            value,
            default=lambda item: item.isoformat() if isinstance(item, datetime) else str(item),
        )
    )


def _stable(value: Any, replacements: dict[str, str], key: str = "") -> Any:
    """Replace run-time values: unseeded timestamps, and each ``replacements`` substring."""
    if isinstance(value, dict):
        return {
            _stable(name, replacements): _stable(item, replacements, str(name))
            for name, item in value.items()
        }
    if isinstance(value, list):
        return [_stable(item, replacements, key) for item in value]
    if not isinstance(value, str):
        return value
    if key.endswith("_at"):
        try:
            moment = datetime.fromisoformat(value)
        except ValueError:
            moment = None
        if moment is not None and moment not in _SEEDED_TIMES:
            return "@timestamp@"
    for found in sorted(replacements, key=len, reverse=True):
        value = value.replace(found, replacements[found])
    return value


def _replacements(run_id: str, report_path: Path, workdir: Path) -> dict[str, str]:
    stable = {
        run_id: "@run_id@",
        _REVIEWER_RUN_ID: "@reviewer_run_id@",
        str(report_path): "@report_path@",
        str(workdir): "@workdir@",
    }
    stable.update({value: f"@feedback:{index}@" for index, value in enumerate(_FEEDBACK_IDS, 1)})
    return stable


def _db_state(db: HubDatabase, run_id: str) -> dict[str, Any]:
    run = FeedbackReviewStore(db).get_run(run_id)
    rows = db.fetchall(
        "SELECT id, reviewed, review_run_id FROM session_feedback WHERE session_id = %s"
        " ORDER BY id",
        (_SESSION_ID,),
    )
    return {
        "run": asdict(run) if run is not None else None,
        "feedback": [dict(row) for row in rows],
    }


def record_review_completed(db: HubDatabase, workdir: Path) -> dict[str, Any]:
    """Record the feedback batch route completing a batch with a fake reviewer."""
    workdir.mkdir(parents=True, exist_ok=True)
    report_path = workdir / "report.md"
    _seed(db, GOBBY_PROJECT_NAME)
    config = FeedbackReviewConfig()
    db.execute(
        "INSERT INTO prompts (id, name, description, content, version, scope, project_id,"
        " enabled) VALUES (%s, %s, 'synthetic prompt', %s, '1.0.0', 'global', NULL, TRUE)",
        (_PROMPT_ID, config.prompt_path, _PROMPT),
    )
    reviewer = _FixedReviewer(report_path)
    ledger = _TaskLedger()
    service = FeedbackReviewService(db, cast(FeedbackReviewerProtocol, reviewer), config, ledger)
    server = SimpleNamespace(
        services=SimpleNamespace(feedback_review_service=service, cron_storage=None)
    )
    app = FastAPI()
    app.include_router(create_feedback_router(cast(Any, server)))
    route = LEDGER_KEYS[REVIEW_COMPLETED].split(" ", 2)
    body = {"dry_run": False}

    async def send() -> httpx.Response:
        transport = httpx.ASGITransport(app=app)
        async with httpx.AsyncClient(transport=transport, base_url="http://inprocess") as client:
            return await client.request(route[1], route[2], json=body)

    response = asyncio.run(send())
    answer = response.json()
    run_id = str(answer.get("run_id") or "")
    document = {
        "name": REVIEW_COMPLETED,
        "ledger_key": LEDGER_KEYS[REVIEW_COMPLETED],
        "request": {"method": route[1], "path": route[2], "body": body},
        "response": {"status": response.status_code, "body": answer},
        "db": _db_state(db, run_id),
        "side_effects": {
            "reviewer_prompts": reviewer.prompts,
            "tasks_filed": [vars(task) for task in ledger.created],
            "report_written": report_path.is_file(),
            "report": report_path.read_text() if report_path.is_file() else None,
        },
    }
    stable: dict[str, Any] = _stable(_plain(document), _replacements(run_id, report_path, workdir))
    return stable


def record_submit_accepted(db: HubDatabase, workdir: Path) -> dict[str, Any]:
    """Record ``gobby-feedback:submit_review`` accepting the assigned reviewer's findings."""
    workdir.mkdir(parents=True, exist_ok=True)
    report_path = workdir / "report.md"
    _seed(db, "feedback-inprocess-fixture")
    store = FeedbackReviewStore(db)
    batch = store.freeze_batch(len(_FEEDBACK_IDS), dry_run=False)
    if batch is None:
        raise RuntimeError("the seeded feedback rows froze no batch")
    run_id = batch[0]
    LocalAgentRunManager(db).create(
        parent_session_id=_SESSION_ID,
        child_session_id=_SESSION_ID,
        provider="claude",
        prompt="Synthetic seat.",
        agent_name=_REVIEWER_SEAT,
        run_id=_REVIEWER_RUN_ID,
        machine_id=_MACHINE_ID,
    )
    store.assign_reviewer(run_id, _REVIEWER_RUN_ID, str(report_path))
    registry = create_feedback_registry(db)
    tool = LEDGER_KEYS[SUBMIT_ACCEPTED].removeprefix("MCP ").split(":", 1)
    arguments = {"run_id": run_id, "findings": _findings(), "summary_md": _SUMMARY}

    async def call() -> Any:
        token = set_session_context(SessionContext(session_id=_SESSION_ID, project_id=_PROJECT_ID))
        try:
            return await registry.call(tool[1], arguments)
        finally:
            reset_session_context(token)

    answer = asyncio.run(call())
    document = {
        "name": SUBMIT_ACCEPTED,
        "ledger_key": LEDGER_KEYS[SUBMIT_ACCEPTED],
        "request": {"server": tool[0], "tool": tool[1], "arguments": arguments},
        "response": answer,
        "db": _db_state(db, run_id),
        "side_effects": {
            "report_written": report_path.is_file(),
            "report": report_path.read_text() if report_path.is_file() else None,
        },
    }
    stable: dict[str, Any] = _stable(_plain(document), _replacements(run_id, report_path, workdir))
    return stable
