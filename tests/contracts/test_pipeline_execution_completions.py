"""Record pipeline completion delivery to durable subscribers."""

import asyncio
import copy
import json
import os
import re
from collections import deque
from collections.abc import Callable
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any
from unittest.mock import AsyncMock, MagicMock

import pytest
from fastapi.encoders import jsonable_encoder

from gobby.events.completion_registry import CompletionEventRegistry
from gobby.events.wake import WakeDispatcher
from gobby.mcp_proxy.tools.internal import InternalToolRegistry
from gobby.mcp_proxy.tools.workflows import create_workflows_registry
from gobby.mcp_proxy.tools.workflows._pipeline_execution import _background_tasks_by_execution
from gobby.mcp_proxy.tools.workflows._pipelines import _auto_subscribe_lineage
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.inter_session_messages import InterSessionMessageManager
from gobby.storage.pipeline_subscribers import CompletionSubscriberManager
from gobby.storage.pipelines import LocalPipelineExecutionManager
from gobby.storage.sessions import SessionManager
from gobby.utils.project_context import reset_project_context, set_project_context
from gobby.utils.session_context import session_context_for_test
from gobby.workflows.pipeline_executor import PipelineExecutor
from gobby.workflows.pipeline_loader import PipelineLoader
from gobby.workflows.pipeline_models import PipelineDefinition, PipelineStep
from gobby.workflows.pipeline_state import StepStatus
from gobby.workflows.templates import TemplateEngine
from tests.fixtures.postgres import TEST_USER_ID

PYTHON_SHA = "5cc2152ebfeca0c9c6c5102ed394a6256559584a"
PROJECT = "45210000-0000-4000-8000-000000000001"
MACHINE = "45210000-0000-4000-8000-000000000002"
FIXTURE = Path(__file__).with_name("pipeline_execution") / "completions.json"
TIMESTAMP = re.compile(r"\d{4}-\d\d-\d\d[T ]\d\d:\d\d:\d\d(?:\.\d+)?(?:Z|[+-]\d\d:\d\d)?")

COMPLETED_PARENT = "45210000-0000-4000-8000-000000000110"
COMPLETED_CHILD = "45210000-0000-4000-8000-000000000111"
EXCEPTION_PARENT = "45210000-0000-4000-8000-000000000120"
EXCEPTION_CHILD = "45210000-0000-4000-8000-000000000121"
FAILED_STEP_PARENT = "45210000-0000-4000-8000-000000000130"
FAILED_STEP_CHILD = "45210000-0000-4000-8000-000000000131"
RESUME_PARENT = "45210000-0000-4000-8000-000000000140"
RESUME_CHILD = "45210000-0000-4000-8000-000000000141"
PROMPT_PARENT = "45210000-0000-4000-8000-000000000150"
PROMPT_CHILD = "45210000-0000-4000-8000-000000000151"
PRESENT_SESSION = "45210000-0000-4000-8000-000000000160"
MISSING_SESSION = "45210000-0000-4000-8000-000000000169"

DELIVERY = "synthetic-completion-delivery"
EXCEPTION = "synthetic-completion-exception"
FAILED_STEP = "synthetic-completion-failed-step"
RESUME = "synthetic-completion-resume"
CONTINUATION_PROMPT = "Synthetic continuation: read the delivered result."

type ExecReply = dict[str, object] | Exception | Callable[[], dict[str, object]]


def _ok(stdout: str) -> dict[str, object]:
    return {"stdout": stdout, "stderr": "", "exit_code": 0}


async def _inline_db[Result](operation: Callable[..., Result], *args: Any, **kwargs: Any) -> Result:
    return operation(*args, **kwargs)


class _GatedExec:
    """Replace the subprocess boundary and hold each run until it has subscribers."""

    def __init__(self) -> None:
        self.gate = asyncio.Event()
        self.replies: deque[ExecReply] = deque()
        self.commands: list[str] = []

    def arm(self, *replies: ExecReply) -> None:
        assert not self.replies
        self.gate = asyncio.Event()
        self.replies.extend(replies)

    async def __call__(self, command: str, _context: dict[str, Any]) -> dict[str, object]:
        self.commands.append(command)
        await self.gate.wait()
        reply = self.replies.popleft()
        if isinstance(reply, Exception):
            raise reply
        if callable(reply):
            return reply()
        return reply


class _WakeRecorder:
    """Registry wake callback that records each call around the real dispatcher."""

    def __init__(self, dispatcher: WakeDispatcher) -> None:
        self.dispatcher = dispatcher
        self.calls: list[dict[str, object]] = []

    async def __call__(self, session_id: str, message: str, result: dict[str, Any]) -> object:
        arguments = copy.deepcopy({"session_id": session_id, "message": message, "result": result})
        returned = await self.dispatcher.wake(session_id, message, result)
        self.calls.append({**arguments, "returned": copy.deepcopy(returned)})
        return returned


@dataclass
class _Runtime:
    db: HubDatabase
    store: LocalPipelineExecutionManager
    sessions: SessionManager
    tools: InternalToolRegistry
    completions: CompletionEventRegistry
    recorder: _WakeRecorder
    fake_exec: _GatedExec
    execution_ids: list[str] = field(default_factory=list)
    message_ids: list[str] = field(default_factory=list)

    async def start(
        self, name: str, session_id: str, continuation_prompt: str | None = None
    ) -> str:
        arguments: dict[str, object] = {"name": name}
        if continuation_prompt is not None:
            arguments["continuation_prompt"] = continuation_prompt
        with session_context_for_test(session_id):
            started = await self.tools.call("run_pipeline", arguments)
        assert started["success"] is True, started
        execution_id = str(started["execution_id"])
        self.execution_ids.append(execution_id)
        return execution_id

    async def finish(self, execution_id: str) -> None:
        self.fake_exec.gate.set()
        task = _background_tasks_by_execution.get(execution_id)
        if task is not None:
            await asyncio.wait_for(task, timeout=15)

    def messages(self, session_id: str) -> list[dict[str, object]]:
        rows = self.db.fetchall(
            "SELECT id, from_session, to_session, content, priority, message_type,"
            " metadata_json, sent_at, delivered_at FROM inter_session_messages"
            " WHERE to_session = %s ORDER BY sent_at, id",
            (session_id,),
        )
        observed: list[dict[str, object]] = []
        for row in rows:
            message_id = str(row["id"])
            self.message_ids.append(message_id)
            metadata = row["metadata_json"]
            observed.append(
                {
                    "id": message_id,
                    "from_session": str(row["from_session"]),
                    "to_session": str(row["to_session"]),
                    "content": row["content"],
                    "priority": row["priority"],
                    "message_type": row["message_type"],
                    "metadata": json.loads(metadata) if isinstance(metadata, str) else metadata,
                    "sent_at": "<timestamp>" if row["sent_at"] is not None else None,
                    "delivered_at": "<timestamp>" if row["delivered_at"] is not None else None,
                }
            )
        return observed

    def snapshot(
        self, execution_id: str, subscribers: dict[str, str], call_start: int
    ) -> dict[str, object]:
        execution = self.store.get_execution(execution_id)
        assert execution is not None
        calls = self.recorder.calls[call_start:]
        durable = CompletionSubscriberManager(self.db).get_completion_subscribers(execution_id)
        return {
            "execution": {
                "status": execution.status.value,
                "outputs": json.loads(execution.outputs_json)
                if execution.outputs_json is not None
                else None,
                "session_id": execution.session_id,
                "continuation_prompt": execution.continuation_prompt,
            },
            "steps": [
                {
                    "step_id": step.step_id,
                    "status": step.status.value,
                    "output": json.loads(step.output_json)
                    if step.output_json is not None
                    else None,
                    "error": step.error,
                }
                for step in self.store.get_steps_for_execution(execution_id)
            ],
            "subscribers": {
                label: {
                    "session_id": session_id,
                    "messages": self.messages(session_id),
                    "wakes": [call for call in calls if call["session_id"] == session_id],
                }
                for label, session_id in subscribers.items()
            },
            "other_wakes": [
                call for call in calls if call["session_id"] not in subscribers.values()
            ],
            "durable_subscribers": sorted(str(session_id) for session_id in durable),
            "registry": {
                "registered": self.completions.is_registered(execution_id),
                "subscribers": self.completions.get_subscribers(execution_id),
                "continuation_prompt": self.completions.get_continuation_prompt(execution_id),
                "result": self.completions.get_result(execution_id),
            },
        }


def _definitions() -> dict[str, PipelineDefinition]:
    entries = (
        PipelineDefinition(
            name=DELIVERY,
            steps=[PipelineStep(id="produce", exec="synthetic produce")],
            outputs={"result": "${{ steps.produce.output.stdout }}"},
        ),
        PipelineDefinition(
            name=EXCEPTION,
            steps=[PipelineStep(id="produce", exec="synthetic raise")],
            outputs={"result": "${{ steps.produce.output.stdout }}"},
        ),
        PipelineDefinition(
            name=FAILED_STEP,
            steps=[
                PipelineStep(id="first", exec="synthetic first"),
                PipelineStep(id="second", exec="synthetic second"),
            ],
            outputs={
                "first": "${{ steps.first.output.stdout }}",
                "second": "${{ steps.second.output.stdout }}",
            },
        ),
        PipelineDefinition(
            name=RESUME,
            steps=[PipelineStep(id="produce", exec="synthetic retry")],
            outputs={"result": "${{ steps.produce.output.stdout }}"},
        ),
    )
    return {definition.name: definition for definition in entries}


async def _two_subscriber_run(
    runtime: _Runtime,
    name: str,
    parent: str,
    child: str,
    *replies: ExecReply,
    continuation_prompt: str | None = None,
    notified_error: str | None = None,
) -> dict[str, object]:
    call_start = len(runtime.recorder.calls)
    runtime.fake_exec.arm(*replies)
    execution_id = await runtime.start(name, child, continuation_prompt)
    await runtime.finish(execution_id)
    subscribers = {"parent": parent, "child": child}
    observed = runtime.snapshot(execution_id, subscribers, call_start)
    _assert_first_ending(runtime, execution_id, subscribers, call_start)
    if notified_error is not None:
        _assert_notified_error(runtime, call_start, notified_error)
    return observed


async def _failed_step(runtime: _Runtime) -> dict[str, object]:
    call_start = len(runtime.recorder.calls)
    runtime.fake_exec.arm()
    execution_id = await runtime.start(FAILED_STEP, FAILED_STEP_CHILD)

    def fail_first_then_succeed() -> dict[str, object]:
        rows = {step.step_id: step for step in runtime.store.get_steps_for_execution(execution_id)}
        runtime.store.update_step_execution(
            step_execution_id=rows["first"].id,
            status=StepStatus.FAILED,
            error="synthetic step marked failed",
        )
        return _ok("synthetic second")

    runtime.fake_exec.replies.extend([_ok("synthetic first"), fail_first_then_succeed])
    await runtime.finish(execution_id)
    subscribers = {"parent": FAILED_STEP_PARENT, "child": FAILED_STEP_CHILD}
    observed = runtime.snapshot(execution_id, subscribers, call_start)
    _assert_first_ending(runtime, execution_id, subscribers, call_start)
    _assert_notified_error(runtime, call_start, "Pipeline has failed steps: first")
    return observed


def _assert_first_ending(
    runtime: _Runtime, execution_id: str, subscribers: dict[str, str], call_start: int
) -> None:
    """Fail loudly when a swallowed wake or subscription error would hollow the corpus."""
    expected = sorted(subscribers.values())
    durable = CompletionSubscriberManager(runtime.db).get_completion_subscribers(execution_id)
    assert sorted(str(session_id) for session_id in durable) == expected
    calls = runtime.recorder.calls[call_start:]
    assert sorted(str(call["session_id"]) for call in calls) == expected, calls


def _assert_notified_error(runtime: _Runtime, call_start: int, fragment: str) -> None:
    for call in runtime.recorder.calls[call_start:]:
        result = call["result"]
        assert isinstance(result, dict) and fragment in str(result.get("error")), result


async def _resume(runtime: _Runtime) -> dict[str, object]:
    subscribers = {"parent": RESUME_PARENT, "child": RESUME_CHILD}
    first_start = len(runtime.recorder.calls)
    runtime.fake_exec.arm({"stdout": "", "stderr": "synthetic resume failure", "exit_code": 7})
    execution_id = await runtime.start(RESUME, RESUME_CHILD)
    await runtime.finish(execution_id)
    failed = runtime.snapshot(execution_id, subscribers, first_start)
    _assert_first_ending(runtime, execution_id, subscribers, first_start)
    resume_start = len(runtime.recorder.calls)
    runtime.fake_exec.arm(_ok("synthetic resumed result"))
    with session_context_for_test(RESUME_CHILD):
        resumed = await runtime.tools.call("resume_pipeline", {"execution_id": execution_id})
    assert resumed["success"] is True, resumed
    await runtime.finish(execution_id)
    return {
        "failed": failed,
        "resume_reply": resumed,
        "resumed": runtime.snapshot(execution_id, subscribers, resume_start),
    }


async def _missing_subscriber(runtime: _Runtime) -> dict[str, object]:
    call_start = len(runtime.recorder.calls)
    runtime.fake_exec.arm(_ok("synthetic result"))
    execution_id = await runtime.start(DELIVERY, PRESENT_SESSION)
    _auto_subscribe_lineage(
        runtime.completions, execution_id, MISSING_SESSION, runtime.sessions, None, runtime.db
    )
    await runtime.finish(execution_id)
    subscribers = {"present": PRESENT_SESSION, "missing": MISSING_SESSION}
    observed = runtime.snapshot(execution_id, subscribers, call_start)
    _assert_first_ending(runtime, execution_id, subscribers, call_start)
    return observed


def _seed(db: HubDatabase) -> None:
    db.execute(
        "INSERT INTO projects (id, name, created_at, updated_at) VALUES (%s, %s, now(), now())",
        (PROJECT, "Synthetic completion delivery"),
    )
    db.execute(
        "INSERT INTO machines (id, hostname, owner_user_id) VALUES (%s, %s, %s)",
        (MACHINE, "synthetic-completion-machine", TEST_USER_ID),
    )
    sessions: list[tuple[str, str | None]] = [(PRESENT_SESSION, None)]
    for parent, child in (
        (COMPLETED_PARENT, COMPLETED_CHILD),
        (EXCEPTION_PARENT, EXCEPTION_CHILD),
        (FAILED_STEP_PARENT, FAILED_STEP_CHILD),
        (RESUME_PARENT, RESUME_CHILD),
        (PROMPT_PARENT, PROMPT_CHILD),
    ):
        sessions.extend([(parent, None), (child, parent)])
    for session_id, parent_id in sessions:
        db.execute(
            "INSERT INTO sessions"
            " (id, external_id, machine_id, source, project_id, status, parent_session_id)"
            " VALUES (%s, %s, %s, 'droid', %s, 'active', %s)",
            (session_id, f"{DELIVERY}/{session_id}", MACHINE, PROJECT, parent_id),
        )


def _normalized(observed: dict[str, object], runtime: _Runtime) -> str:
    payload = json.dumps(jsonable_encoder(observed), indent=2, sort_keys=True)
    for kind, values in (("execution", runtime.execution_ids), ("message", runtime.message_ids)):
        for index, value in enumerate(dict.fromkeys(values), 1):
            payload = payload.replace(value, f"<{kind}-{index}>")
    return TIMESTAMP.sub("<timestamp>", payload) + "\n"


@pytest.mark.integration
@pytest.mark.asyncio
async def test_python_pipeline_execution_completions(
    temp_db: HubDatabase, monkeypatch: pytest.MonkeyPatch
) -> None:
    _seed(temp_db)
    monkeypatch.setattr("gobby.utils.machine_id._cached_machine_id", MACHINE)
    fake_exec = _GatedExec()
    monkeypatch.setattr("gobby.workflows.pipeline_executor.execute_exec_step", fake_exec)
    sessions = SessionManager(temp_db)
    store = LocalPipelineExecutionManager(temp_db, project_id=PROJECT)
    recorder = _WakeRecorder(
        WakeDispatcher(
            session_manager=sessions,
            ism_manager=InterSessionMessageManager(temp_db),
            run_db=_inline_db,
        )
    )
    completions = CompletionEventRegistry(wake_callback=recorder)
    executor = PipelineExecutor(
        temp_db, store, None, TemplateEngine(), completion_registry=completions
    )
    definitions = _definitions()

    async def load(name: str, _project: str | None) -> PipelineDefinition | None:
        return definitions.get(name)

    loader = MagicMock(spec=PipelineLoader)
    loader.load_pipeline = AsyncMock(side_effect=load)
    tools = create_workflows_registry(
        loader=loader,
        session_manager=sessions,
        db=temp_db,
        pipeline_executor_resolver=lambda project: executor if project == PROJECT else None,
        completion_registry=completions,
    )
    runtime = _Runtime(temp_db, store, sessions, tools, completions, recorder, fake_exec)
    project_token = set_project_context({"id": PROJECT})
    try:
        observed: dict[str, object] = {
            "version": 1,
            "python_sha": PYTHON_SHA,
            "completed": await _two_subscriber_run(
                runtime, DELIVERY, COMPLETED_PARENT, COMPLETED_CHILD, _ok("synthetic result")
            ),
            "failed_by_exception": await _two_subscriber_run(
                runtime,
                EXCEPTION,
                EXCEPTION_PARENT,
                EXCEPTION_CHILD,
                RuntimeError("synthetic step exception"),
                notified_error="synthetic step exception",
            ),
            "failed_step": await _failed_step(runtime),
            "failed_then_resumed": await _resume(runtime),
            "completed_with_continuation_prompt": await _two_subscriber_run(
                runtime,
                DELIVERY,
                PROMPT_PARENT,
                PROMPT_CHILD,
                _ok("synthetic result"),
                continuation_prompt=CONTINUATION_PROMPT,
            ),
            "missing_subscriber_session": await _missing_subscriber(runtime),
            "rendered_commands": fake_exec.commands,
        }
    finally:
        reset_project_context(project_token)
    assert not fake_exec.replies
    payload = _normalized(observed, runtime)
    override = os.environ.get("GOBBY_PIPELINE_COMPLETIONS_CORPUS")
    path = Path(override) if override else FIXTURE
    if os.environ.get("GOBBY_CORPUS_RECORD") == "1":
        if not override or not path.is_absolute():
            pytest.fail(
                "Recording requires an absolute GOBBY_PIPELINE_COMPLETIONS_CORPUS scratch path"
            )
        with path.open("x", encoding="utf-8") as fixture:
            fixture.write(payload)
    else:
        assert json.loads(payload) == json.loads(path.read_text(encoding="utf-8"))
