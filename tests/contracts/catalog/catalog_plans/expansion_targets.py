"""Replay target for the catalog_plans in-process expansion cases.

``run_scenario`` builds one case's world on an isolated test schema of the test hub (a project
with a checkout, a caller session lineage, a parent task, seeded runs and an optional contract
plan, whose project is then marked code-indexed so plan validation reads an empty index), runs
one expansion tool body against a spy completion registry and a fake model with a pinned output,
and returns ``{"outcome", "completion", "model_calls", "runs", "tasks"}``, plus ``plan_text``
when the case has a contract plan:

- ``outcome``: the tool answer;
- ``completion``: the registry calls in order, each ``{"op": "register" | "subscribe" |
  "notify" | "wake", ...}``; the spy defines no ``emit``, so Python's terminal events, which
  look that attribute up, reach no registry;
- ``model_calls``: how many times the fake model was called (its received arguments are never
  kept);
- ``runs``: the status and error of every run of the case's parent task after the call, oldest
  first; ``tasks``: the titles of the tasks the run created;
- ``plan_text``: the plan file after the call, with any stub coverage manifest the compile
  wrote into it.

The prompts table holds two synthetic templates, so a render never reads bundled prompt text.
Ids become ``@uuid:<n>@`` in first-appearance order, instants become ``@ts@`` and the checkout
path becomes ``@checkout@``, so the answer is the same forward and in reverse.
"""

from __future__ import annotations

import asyncio
import atexit
import hashlib
import json
import os
import re
import tempfile
import uuid
from collections.abc import Callable, Iterator, Mapping
from contextlib import ExitStack, contextmanager
from pathlib import Path
from typing import Any, cast

import pytest

from gobby.events.completion_registry import CompletionEventRegistry
from gobby.llm.service import LLMService
from gobby.mcp_proxy.tools.tasks import _expansion
from gobby.mcp_proxy.tools.tasks._context import RegistryContext
from gobby.storage.expansion_runs import LocalExpansionRunManager
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.schema_contract import apply_schema
from gobby.storage.sessions import SessionManager
from gobby.storage.tasks import LocalTaskManager
from gobby.utils.session_context import session_context_for_test
from tests.fixtures.isolated_checkout import (
    insert_isolated_machine,
    install_isolated_checkout_project,
)
from tests.fixtures.postgres import (
    TEST_USER_EMAIL,
    TEST_USER_ID,
    TEST_USER_NAME,
    TEST_USER_PASSWORD_HASH,
    isolated_test_schema,
)

MACHINE_ID = "21000000-0000-4000-8000-0000000000c7"
PLAN_PATH = ".gobby/plans/task-1-synthetic.md"
CONTRACT_PLAN = (
    "> **Plan ID:** task-1-synthetic\n\n## P1 Phase\n`kind: framing`\n\n"
    "### 1.1 Work [category: docs]\n`kind: deliverable`\n\nTarget: `docs/synthetic.md`\n\n"
    "Body.\n\n**Acceptance:**\n- 1.1.1 — Docs exist. file: `docs/synthetic.md`\n"
)
# A contract plan the compile refuses: its test artifact names no test symbol.
INVALID_CONTRACT_PLAN = (
    "> **Plan ID:** task-1-synthetic\n\n## P1 Phase\n`kind: framing`\n\n"
    "### 1.1 Work [category: code]\n`kind: deliverable`\n\nTarget: `src/synthetic/module.py`\n\n"
    "Body.\n\n**Acceptance:**\n"
    "- 1.1.1 — Behaviour is tested. test: `tests/synthetic/test_module.py`\n"
)
PLANS = {"contract": CONTRACT_PLAN, "invalid_contract": INVALID_CONTRACT_PLAN}
PROMPTS = {
    "expansion/system": "Synthetic expansion instructions.",
    "expansion/user": "Synthetic expansion request for {{ title | untrusted }}.",
}
HOLD_SECONDS = 30.0
_UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
_INSTANT = re.compile(r"\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})?")
_STACK = ExitStack()
_SCOPED_URL: list[str] = []


class SyntheticSubscribeFailure(RuntimeError):
    """The failure the spy raises on every register and subscribe of a failing case."""


@contextmanager
def _database() -> Iterator[PostgresHubDatabase]:
    """A pool on the process's isolated test schema, closed after the case.

    The schema is created, migrated and seeded on first use and dropped at exit.
    """
    if _SCOPED_URL:
        database = PostgresHubDatabase(_SCOPED_URL[0])
        try:
            yield database
        finally:
            database.close()
        return
    url = os.environ["DATABASE_URL"]
    schema = _STACK.enter_context(isolated_test_schema(url, "catalogplans"))
    atexit.register(_STACK.close)
    apply_schema(url, schema=schema)
    scoped = f"{url}?options=-csearch_path%3D{schema}"
    database = PostgresHubDatabase(scoped)
    try:
        _seed(database)
        _SCOPED_URL.append(scoped)
        yield database
    finally:
        database.close()


def _seed(database: PostgresHubDatabase) -> None:
    database.execute(
        "INSERT INTO users (id, email, name, password_hash) VALUES (%s, %s, %s, %s)"
        " ON CONFLICT (id) DO NOTHING",
        (TEST_USER_ID, TEST_USER_EMAIL, TEST_USER_NAME, TEST_USER_PASSWORD_HASH),
    )
    insert_isolated_machine(database, MACHINE_ID)
    for name, content in PROMPTS.items():
        database.execute(
            "INSERT INTO prompts (id, name, description, content, scope)"
            " VALUES (gen_random_uuid(), %s, 'Synthetic', %s, 'global')",
            (name, content),
        )


class FakeModel:
    """The model seam: counts calls and answers with the case's pinned output."""

    def __init__(self, spec: Mapping[str, Any]) -> None:
        self.spec = spec
        self.calls = 0
        self.gate: asyncio.Event | None = None

    async def call_json_feature(self, *_args: Any, **_kwargs: Any) -> Any:
        self.calls += 1
        if self.gate is not None:
            await self.gate.wait()
        if "raises" in self.spec:
            raise RuntimeError(str(self.spec["raises"]))
        if self.spec.get("invalid_json"):
            raise json.JSONDecodeError("Expecting value", "synthetic", 0)
        return self.spec.get("output")


def _model_resolver(model: FakeModel | None) -> Callable[[], LLMService | None]:
    """The context's model resolver: the fake stands in for the service at its one seam,
    ``call_json_feature``, which is all the expansion compile path reads."""
    service = cast("LLMService | None", model)
    return lambda: service


class SpyRegistry(CompletionEventRegistry):
    """The real registry with each call logged; like it, it has no ``emit``, on purpose."""

    def __init__(self, ops: list[dict[str, Any]], *, fail_subscribe: bool) -> None:
        super().__init__(wake_callback=self._wake)
        self._ops = ops
        self._fail = fail_subscribe

    def register(
        self, completion_id: str, subscribers: list[str], continuation_prompt: str | None = None
    ) -> bool:
        self._ops.append(
            {"op": "register", "completion_id": completion_id, "subscribers": list(subscribers)}
        )
        if self._fail:
            raise SyntheticSubscribeFailure("synthetic subscribe failure")
        return super().register(completion_id, subscribers, continuation_prompt)

    def subscribe(self, completion_id: str, session_id: str) -> None:
        self._ops.append(
            {"op": "subscribe", "completion_id": completion_id, "session_id": session_id}
        )
        if self._fail:
            raise SyntheticSubscribeFailure("synthetic subscribe failure")
        super().subscribe(completion_id, session_id)

    async def notify(
        self,
        completion_id: str,
        result: dict[str, Any],
        message: str = "",
        durable_subscriber_count: int = 0,
    ) -> dict[str, bool] | None:
        self._ops.append(
            {
                "op": "notify",
                "completion_id": completion_id,
                "status": result.get("status"),
                "error": result.get("error"),
                "message": message,
            }
        )
        return await super().notify(
            completion_id,
            result,
            message=message,
            durable_subscriber_count=durable_subscriber_count,
        )

    async def _wake(self, session_id: str, message: str, payload: dict[str, Any]) -> bool:
        self._ops.append(
            {"op": "wake", "session_id": session_id, "completion_id": payload.get("completion_id")}
        )
        return True


def _normalized(value: Any, ids: dict[str, str], checkout: str) -> Any:
    if isinstance(value, Mapping):
        return {str(key): _normalized(item, ids, checkout) for key, item in value.items()}
    if isinstance(value, list | tuple):
        return [_normalized(item, ids, checkout) for item in value]
    if not isinstance(value, str):
        return value
    text = value.replace(checkout, "@checkout@")
    text = _UUID.sub(lambda match: ids.setdefault(match[0], f"@uuid:{len(ids) + 1}@"), text)
    return _INSTANT.sub("@ts@", text)


def _index_project(database: PostgresHubDatabase, project_id: str, root_path: str) -> None:
    """Mark the checkout as code-indexed on this machine, so contract plan validation reads an
    index instead of failing on its absence; the index holds no files or symbols."""
    database.execute("INSERT INTO code_indexed_projects (id) VALUES (%s)", (project_id,))
    database.execute(
        "INSERT INTO code_indexed_project_states (machine_id, project_id, root_path,"
        " total_files, total_symbols, last_indexed_at, index_duration_ms)"
        " VALUES (%s, %s, %s, 0, 0, now(), 0)",
        (MACHINE_ID, project_id, root_path),
    )


@contextmanager
def _world(spec: Mapping[str, Any]) -> Iterator[dict[str, Any]]:
    monkeypatch = pytest.MonkeyPatch()
    with _database() as database, tempfile.TemporaryDirectory(prefix="catalog-plans-") as scratch:
        try:
            monkeypatch.setattr("gobby.utils.machine_id._cached_machine_id", MACHINE_ID)
            checkout = install_isolated_checkout_project(
                database,
                Path(scratch) / "checkout",
                name=f"synthetic-plans-{uuid.uuid4().hex}",
                machine_id=MACHINE_ID,
            )
            project_id = checkout.project.id
            sessions = SessionManager(database)
            parent: str | None = None
            lineage: list[str] = []
            for depth in range(int(spec.get("lineage", 1))):
                session = sessions.register(
                    external_id=f"synthetic-{depth}-{project_id}",
                    machine_id=MACHINE_ID,
                    source="test",
                    project_id=project_id,
                    parent_session_id=parent,
                )
                parent = session.id
                lineage.append(session.id)
            task_manager = LocalTaskManager(database)
            text = spec.get("task", {})
            task = task_manager.create_task(
                project_id=project_id,
                title=str(text.get("title", "Synthetic expansion root")),
                description=text.get("description"),
                task_type="epic",
            )
            plan_file: Path | None = None
            if (plan := spec.get("plan")) is not None:
                plan_text = PLANS[str(plan)]
                plan_file = Path(checkout.root_path) / PLAN_PATH
                plan_file.parent.mkdir(parents=True, exist_ok=True)
                plan_file.write_text(plan_text, encoding="utf-8")
                database.execute(
                    "INSERT INTO plans (id, project_id, plan_id, plan_path, plan_hash, plan_kind,"
                    " state, root_task_ref) VALUES (gen_random_uuid(), %s, 'task-1-synthetic', %s,"
                    " %s, 'implementation', 'active', '1')",
                    (project_id, PLAN_PATH, hashlib.sha256(plan_text.encode()).hexdigest()),
                )
                _index_project(database, project_id, checkout.root_path)
            runs = LocalExpansionRunManager(database)
            seeded: dict[str, str] = {}
            for row in spec.get("runs", []):
                run = runs.create(
                    parent_task_id=task.id,
                    project_id=project_id,
                    triggering_session_id=None,
                    input_source="task",
                    plan_file=None,
                    provider=None,
                    model=None,
                    options={"auto_apply": True},
                )
                age = "31 minutes" if row.get("stale") else "0 minutes"
                database.execute(
                    "UPDATE expansion_runs SET status = %s, error = %s,"
                    " updated_at = now() - %s::interval WHERE id = %s",
                    (row["status"], row.get("error"), age, run.id),
                )
                seeded[str(row["label"])] = run.id
            yield {
                "plan_file": plan_file,
                "database": database,
                "project_id": project_id,
                "checkout": checkout.root_path,
                "lineage": lineage,
                "task_manager": task_manager,
                "task": task,
                "runs": seeded,
            }
            database.execute(
                "UPDATE expansion_runs SET status = 'cancelled' WHERE project_id = %s"
                " AND status IN ('pending', 'running', 'compiled', 'applying')",
                (project_id,),
            )
        finally:
            monkeypatch.undo()


async def _settle_background() -> None:
    pending = [task for task in _expansion._background_run_tasks.values() if not task.done()]
    if pending:
        await asyncio.wait_for(
            asyncio.gather(*pending, return_exceptions=True), timeout=HOLD_SECONDS
        )


async def _held(
    tools: Mapping[str, Callable[..., Any]], model: FakeModel, start_args: dict[str, Any], then: str
) -> Any:
    """Start a run whose model call holds, then resume or cancel it while it is scheduled."""
    model.gate = asyncio.Event()
    started = tools["start_expansion_run"](**start_args)
    run_id = started["run_id"]
    deadline = asyncio.get_running_loop().time() + HOLD_SECONDS
    while model.calls == 0:
        if asyncio.get_running_loop().time() > deadline:
            raise TimeoutError("the held run never reached the model")
        await asyncio.sleep(0.01)
    if then == "resume":
        answer = tools["resume_expansion_run"](run_id=run_id)
        model.gate.set()
    else:
        answer = await tools["cancel_expansion_run"](run_id=run_id)
    await _settle_background()
    return answer


def run_scenario(
    *,
    action: str,
    model: Mapping[str, Any] | None = None,
    args: Mapping[str, Any] | None = None,
    fail_subscribe: bool = False,
    **world: Any,
) -> dict[str, Any]:
    """Run one expansion case and return its normalized observation (see the module doc)."""
    with _world(world) as state:
        ops: list[dict[str, Any]] = []
        fake = FakeModel(model or {})
        absent = bool((model or {}).get("absent"))
        ctx = RegistryContext(
            task_manager=state["task_manager"],
            llm_service_resolver=_model_resolver(None if absent else fake),
            completion_registry=SpyRegistry(ops, fail_subscribe=fail_subscribe),
        )
        registry = _expansion.create_expansion_registry(ctx)
        tools = {
            name: tool
            for name in ("start_expansion_run", "resume_expansion_run", "cancel_expansion_run")
            if (tool := registry.get_tool(name)) is not None
        }
        given = {
            key: state["runs"].get(value[5:], value)
            if isinstance(value, str) and value.startswith("@run:")
            else value
            for key, value in (args or {}).items()
        }
        start_args = {"task_id": state["task"].id, "project": state["project_id"], **given}
        with session_context_for_test(state["lineage"][-1]):
            if action == "start":
                answer = tools["start_expansion_run"](**start_args)
            elif action == "resume":
                answer = tools["resume_expansion_run"](**given)
            elif action == "cancel":
                answer = asyncio.run(tools["cancel_expansion_run"](**given))
            elif action in ("start_then_resume", "start_then_cancel"):
                answer = asyncio.run(_held(tools, fake, start_args, action.rpartition("_")[2]))
            elif action == "startup_cleanup":
                LocalExpansionRunManager(state["database"]).cleanup_stale_runs()
                answer = {"cleanup": "startup"}
            else:
                raise ValueError(f"unknown expansion action {action!r}")
        database = state["database"]
        runs = database.fetchall(
            "SELECT status, error FROM expansion_runs WHERE parent_task_id = %s"
            " ORDER BY created_at, id",
            (state["task"].id,),
        )
        created = database.fetchall(
            "SELECT title FROM tasks WHERE project_id = %s AND parent_task_id IS NOT NULL"
            " ORDER BY title",
            (state["project_id"],),
        )
        observed = {
            "outcome": answer,
            "completion": ops,
            "model_calls": fake.calls,
            "runs": [{"status": row["status"], "error": row["error"]} for row in runs],
            "tasks": [row["title"] for row in created],
        }
        if state["plan_file"] is not None:
            # The compile writes its stub coverage manifest into the plan file.
            observed["plan_text"] = state["plan_file"].read_text(encoding="utf-8")
        ids: dict[str, str] = {}
        return dict(_normalized(observed, ids, state["checkout"]))
