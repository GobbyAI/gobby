"""Wake, mailbox and replay steps of the agents messaging vector family.

``wired`` builds one case's production objects over the case database: the wake dispatcher
(with the composition root's terminal wake sender writing through a write coordinator to the
fake native runtime), the mailbox, the ``send_message`` tool and the turn-end replay
coordinator. Every collaborator the dispatcher is handed is a recording double: the native
batch sender, the web-chat registry, the SDK resumer, the activity probe (answering from the
case's composer reports), the lease focus registry and the attention store (the real store,
with each read and transition logged). The send_keys target gate's process reads answer from
the case's foreground table, never from a real process.

The dispatcher's composer-retry wait is its time seam (scheduling runs the production body,
logged with whether a retry was already pending): a scheduled retry task logs its first wait
and parks there until the case ends, and a ``run_composer_retry`` step runs the retry loop
with a budget of waits, each logged and advancing the frozen clock by its delay.
"""

from __future__ import annotations

import asyncio
import contextlib
import dataclasses
from collections.abc import AsyncIterator, Iterator, Mapping
from dataclasses import replace
from pathlib import Path
from types import SimpleNamespace
from typing import TYPE_CHECKING, Any, cast

from gobby.agents.idle_detector import ComposerRead
from gobby.events.live_wake import TerminalActivity
from gobby.events.wake import NativeWakeTarget, WakeDispatcher
from gobby.events.wake_recovery import WakeReplayCoordinator
from gobby.hub.node_commands import PaneComposer, ReportAgent, ReportPane
from gobby.hub.remote_pane import remote_pane_store
from gobby.mcp_proxy.tools import agent_messaging
from gobby.mcp_proxy.tools.internal import InternalToolRegistry
from gobby.mcp_proxy.tools.sessions import _terminal_send_keys_gate as gate
from gobby.runner_init import orchestration
from gobby.sessions.daemon_notices import send_daemon_notice
from gobby.sessions.mailbox import MailboxService
from gobby.sessions.status_events import SessionStatusTransition
from gobby.storage.agents import LocalAgentRunManager
from gobby.storage.attention import AttentionStateManager
from gobby.storage.terminals import Terminal
from gobby.terminals.leases import TerminalLeaseRegistry
from gobby.terminals.runtime import WriteOutcome
from gobby.terminals.write_coordinator import UnresolvedWriteStore, WriteCoordinator
from gobby.utils.session_context import session_context_for_test
from tests.terminals.fakes import FakeRuntime, MemoryTerminalStore, make_memory_terminal
from tests.terminals.fakes import runtime_registry as fake_runtime_registry

if TYPE_CHECKING:
    from tests.contracts.agents_messaging_recorder import World

SHELL_PID = 4321
EPOCH = "synthetic-epoch"
DEFAULT_FOREGROUND = "claude"
TRANSITION_SOURCE = "synthetic-transition"
TURN_OPEN_FINGERPRINT = "synthetic-turn-open"
_CLI_DIR = "installed-clis"


class _RetryParked(Exception):
    """A composer-retry loop reached the end of its step's wait budget."""


@dataclasses.dataclass
class _LoggedRuntime(FakeRuntime):
    """The fake native runtime with each write logged before it is recorded."""

    world: Any = None

    async def _record(self, kind: str, payload: str | bytes) -> WriteOutcome:
        text = payload.decode() if isinstance(payload, bytes) else payload
        self.world.call("terminal_runtime", f"write_{kind}", (text,))
        return await super()._record(kind, payload)


class _Dispatcher(WakeDispatcher):
    """The production dispatcher with its retry scheduling logged and its retry wait recordable.

    Scheduling runs the production body, so a second withheld wake for a session that already
    holds a retry task is coalesced as it is in production; the log records whether a retry
    was already pending. A scheduled retry task parks at its first wait until the case ends
    (the frozen clock never reaches it), while a ``run_composer_retry`` step drives the loop
    itself with a budget of waits.
    """

    def __init__(self, world: World, **kwargs: Any) -> None:
        super().__init__(**kwargs)
        self._world = world
        self.retry_budget = 0
        self.parked: set[asyncio.Task[Any]] = set()
        self._never = asyncio.Event()

    def _schedule_composer_retry(self, session_id: str) -> None:
        pending = session_id in self._composer_retries
        self._world.call(
            "wake_dispatcher",
            "schedule_composer_retry",
            (session_id,),
            {"retry_pending": pending},
        )
        super()._schedule_composer_retry(session_id)

    def retry_tasks(self) -> list[asyncio.Task[Any]]:
        """The scheduled retry tasks that have not parked at a wait."""
        return [task for task in self._composer_retries.values() if task not in self.parked]

    async def _composer_retry_wait(self, delay: float) -> None:
        self._world.call("wake_dispatcher", "composer_retry_wait", (delay,))
        if self.retry_budget > 0:
            self.retry_budget -= 1
            self._world.clock.advance(delay)
            return
        current = asyncio.current_task()
        if current is None or current not in self._composer_retries.values():
            raise _RetryParked(f"retry parked before a {delay} s wait")
        self.parked.add(current)
        try:
            await self._never.wait()
        finally:
            self.parked.discard(current)


class _MailboxWakes:
    """The dispatcher as the mailbox and the replay coordinator see it, with each call logged."""

    def __init__(self, world: World, dispatcher: WakeDispatcher) -> None:
        self._world = world
        self._dispatcher = dispatcher

    async def dispatch_live_wake(self, session_id: str) -> dict[str, Any]:
        self._world.call("wake_dispatcher", "dispatch_live_wake", (session_id,))
        return await self._dispatcher.dispatch_live_wake(session_id)

    async def dispatch_live_wakes(self, session_ids: list[str]) -> list[dict[str, Any]]:
        self._world.call("wake_dispatcher", "dispatch_live_wakes", (list(session_ids),))
        return await self._dispatcher.dispatch_live_wakes(session_ids)


class _WebChat:
    def __init__(self, world: World) -> None:
        self._world = world

    async def wake_session(self, session_id: str) -> dict[str, Any]:
        self._world.call("web_chat_registry", "wake_session", (session_id,))
        return {"session_id": session_id, "delivered": True, "method": "web_chat"}


class _Leases:
    def __init__(self, world: World) -> None:
        self._world = world

    def focus_held(self, terminal_id: str) -> bool:
        self._world.call("lease_registry", "focus_held", (terminal_id,))
        return terminal_id in self._world.services["focus"]


class _LoggedAttention(AttentionStateManager):
    """The real attention store with each read and transition logged."""

    def __init__(self, world: World) -> None:
        super().__init__(
            world.db,
            event_publisher=lambda *args, **kwargs: world.call(
                "attention_store", "publish_event", args, kwargs
            ),
            notification_publisher=lambda *args, **kwargs: world.call(
                "attention_store", "publish_notification", args, kwargs
            ),
            epoch=EPOCH,
        )
        self._world = world

    def get(self, entry_id: str) -> Any:
        self._world.call("attention_store", "get", (entry_id,))
        return super().get(entry_id)

    async def transition_async(self, run_db: Any, entry_id: str, **kwargs: Any) -> Any:
        self._world.call("attention_store", "transition", (entry_id,), kwargs)
        return await super().transition_async(run_db, entry_id, **kwargs)


async def _inline_db(func: Any, *args: Any, **kwargs: Any) -> Any:
    return func(*args, **kwargs)


def _probe(world: World) -> Any:
    async def probe(session: Any, terminal: Any | None) -> TerminalActivity:
        terminal_id = str(terminal.id) if terminal is not None else None
        world.call("activity_probe", "probe", (str(session.id), terminal_id))
        report = world.services["composer"].get(terminal_id)
        if report is None:
            return TerminalActivity(ComposerRead("unknown"))
        composer = ComposerRead(
            report["state"],
            line=report.get("line"),
            reason=report.get("reason"),
            unsubmitted=bool(report.get("unsubmitted", False)),
        )
        fingerprint = TURN_OPEN_FINGERPRINT if report.get("turn_open") else None
        return TerminalActivity(composer, turn_in_flight_fingerprint=fingerprint)

    return probe


def _batch_sender(world: World) -> Any:
    async def send(targets: list[NativeWakeTarget]) -> list[dict[str, Any]]:
        world.call("native_batch_sender", "send", ([dataclasses.asdict(t) for t in targets],))
        missing = {world.session(name) for name in world.step.get("missing", [])}
        return [
            {
                "session_id": target.session_id,
                "delivered": True,
                "method": "terminal",
                "submit_dispatched_at": world.clock.now().isoformat(),
            }
            for target in targets
            if target.session_id not in missing
        ]

    return send


def _sdk_resumer(world: World) -> Any:
    async def resume(sdk_session_id: str, message: str) -> None:
        world.call("sdk_resumer", "resume", (sdk_session_id, message))

    return resume


@contextlib.contextmanager
def _patched(target: object, name: str, value: object) -> Iterator[None]:
    original = getattr(target, name)
    setattr(target, name, value)
    try:
        yield
    finally:
        setattr(target, name, original)


def _foreground_patches(world: World, stack: contextlib.ExitStack) -> None:
    """Answer the target gate's process reads from the case's foreground table."""
    bin_dir = world.home / _CLI_DIR
    bin_dir.mkdir(exist_ok=True)
    for cli in sorted(gate._AGENT_CLIS):
        (bin_dir / cli).write_bytes(b"")
    foreground: dict[str, str | None] = world.services["foreground"]

    def executable(name: str) -> str:
        return str(bin_dir / name) if name in gate._AGENT_CLIS else name

    def foreground_executables(pids: Mapping[str, int]) -> dict[str, str]:
        found = {tid: foreground.get(tid, DEFAULT_FOREGROUND) for tid in pids}
        return {tid: executable(name) for tid, name in found.items() if name is not None}

    def installed_cli(cli: str) -> Path:
        return (bin_dir / cli).resolve()

    stack.enter_context(_patched(gate, "shell_pid", lambda _row: SHELL_PID))
    stack.enter_context(_patched(gate, "foreground_executables", foreground_executables))
    stack.enter_context(_patched(gate, "_installed_cli", installed_cli))


def _build_dispatcher(
    world: World, store: MemoryTerminalStore, runtime: FakeRuntime
) -> _Dispatcher:
    dispatcher = _Dispatcher(
        world,
        session_manager=world.sessions,
        ism_manager=world.messages,
        terminal_sender=orchestration._send_terminal_session_wake,
        native_batch_sender=_batch_sender(world),
        sdk_resumer=_sdk_resumer(world),
        agent_run_manager=LocalAgentRunManager(world.db),
        web_chat_session_registry=_WebChat(world),
        terminal_manager=store,
        run_db=_inline_db,
        activity_probe=_probe(world),
        attention_manager=_LoggedAttention(world),
    )
    dispatcher.set_lease_registry(_Leases(world))
    dispatcher.set_terminal_runtime_registry(fake_runtime_registry(runtime))
    return dispatcher


@contextlib.asynccontextmanager
async def wired(world: World) -> AsyncIterator[None]:
    """Build the case's dispatcher, mailbox, tools and replay coordinator for its steps."""
    store = MemoryTerminalStore()
    runtime = _LoggedRuntime(backend="native", world=world)
    coordinator = WriteCoordinator(
        cast(UnresolvedWriteStore, store),
        fake_runtime_registry(runtime),
        lease_registry=TerminalLeaseRegistry(daemon_epoch=EPOCH),
    )
    world.services.update(
        store=store, composer={}, focus=set(), foreground={}, revisions={}, runtime=runtime
    )
    with contextlib.ExitStack() as stack:
        _foreground_patches(world, stack)
        stack.enter_context(
            _patched(orchestration, "wake_write_services", lambda: (store, coordinator))
        )
        dispatcher = _build_dispatcher(world, store, runtime)
        wakes = _MailboxWakes(world, dispatcher)
        registry = InternalToolRegistry("synthetic-agents")
        agent_messaging.add_messaging_tools(
            registry, world.messages, world.sessions, world.db, wake_dispatcher=wakes
        )
        replay = WakeReplayCoordinator(
            message_manager=world.messages,
            session_manager=world.sessions,
            dispatcher=wakes,
            run_db=_inline_db,
        )
        replay.bind_owner_loop(asyncio.get_running_loop())
        world.services.update(
            dispatcher=dispatcher,
            wakes=wakes,
            registry=registry,
            replay=replay,
            mailbox=MailboxService(
                db=world.db,
                message_manager=world.messages,
                session_manager=world.sessions,
                wake_dispatcher=wakes,
            ),
            background=lambda: [
                *dispatcher._focus_releases,
                *replay._tasks.values(),
                *dispatcher.retry_tasks(),
            ],
        )
        try:
            yield
        finally:
            leftover = [*replay._tasks.values(), *dispatcher._composer_retries.values()]
            for task in leftover:
                task.cancel()
            await asyncio.gather(*leftover, return_exceptions=True)


def _terminal_id(world: World, name: str) -> str:
    return world.name_id("terminal", name)


def _seed_terminal(world: World, step: Mapping[str, Any]) -> None:
    terminal_id = _terminal_id(world, str(step["terminal_id"]))
    row: Terminal = replace(
        make_memory_terminal(
            terminal_id=terminal_id, machine_id=step.get("machine_id") or world.machine_id
        ),
        session_id=world.session(step.get("session")),
        project_id=world.project(step.get("project")),
    )
    world.services["store"].rows[terminal_id] = row


def _report_pane(world: World, step: Mapping[str, Any]) -> None:
    machine_id = str(step["machine_id"])
    terminal_id = _terminal_id(world, str(step["terminal_id"]))
    entries = world.node.report_panes(machine_id, [{k: v for k, v in step.items() if k != "op"}])
    pane = None
    if entries[0].get("pane", True):
        pane = ReportPane(
            attention=None,
            injections=0,
            composer=PaneComposer(state=entries[0]["composer"], line=entries[0].get("line")),
            idle=None,
            tail="",
        )
    agent = ReportAgent(
        run_id=world.name_id("run", f"{step['terminal_id']}-run"),
        terminal_id=terminal_id,
        pid=SHELL_PID,
        locator="synthetic-locator",
        locator_key="synthetic-locator-key",
        workspace=None,
        pane=pane,
        sandbox=None,
    )
    revisions: dict[str, int] = world.services["revisions"]
    revisions[machine_id] = revisions.get(machine_id, 0) + 1
    store = remote_pane_store()
    store.apply_report(machine_id, revisions[machine_id], [agent])
    if step.get("stopped"):
        store.mark_stopped(terminal_id, machine_id)


def run_seed(world: World, step: Mapping[str, Any]) -> None:
    """Apply one terminal, composer, pane, focus or foreground seed step."""
    op = step["op"]
    if op == "seed_terminal":
        _seed_terminal(world, step)
    elif op == "report_composer":
        report = {key: value for key, value in step.items() if key not in {"op", "terminal_id"}}
        world.services["composer"][_terminal_id(world, str(step["terminal_id"]))] = report
    elif op == "report_pane":
        _report_pane(world, step)
    elif op == "set_focus":
        terminal_id = _terminal_id(world, str(step["terminal_id"]))
        if step.get("focused", True):
            world.services["focus"].add(terminal_id)
        else:
            world.services["focus"].discard(terminal_id)
    elif op == "set_foreground":
        world.services["foreground"][_terminal_id(world, str(step["terminal_id"]))] = step.get(
            "foreground"
        )
    else:
        raise ValueError(f"unknown seed op {op!r}")


def _send_arguments(world: World, step: Mapping[str, Any]) -> dict[str, Any]:
    target = str(step["target"])
    arguments: dict[str, Any] = {
        "target": target,
        "content": str(step.get("content", "synthetic message")),
    }
    if "to" in step:
        to = str(step["to"])
        arguments["target_id"] = world.run_ids[to] if target == "agent" else world.session(to)
    if "wake" in step:
        arguments["wake"] = step["wake"]
    if "message_type" in step:
        arguments["message_type"] = step["message_type"]
    if "project" in step:
        arguments["project_id"] = world.project(str(step["project"]))
    return arguments


async def _dispatch(world: World, step: Mapping[str, Any]) -> Any:
    dispatcher: _Dispatcher = world.services["dispatcher"]
    session_id = world.session(step.get("session"))
    registry = dispatcher._web_chat_session_registry
    if step.get("web_chat_registry") == "absent":
        dispatcher.set_web_chat_session_registry(None)
    try:
        return await dispatcher.dispatch_live_wake(
            session_id,
            bypass_debounce=bool(step.get("bypass_debounce", False)),
            require_unread=bool(step.get("require_unread", False)),
        )
    finally:
        dispatcher.set_web_chat_session_registry(registry)


async def _composer_retry(world: World, step: Mapping[str, Any]) -> Any:
    dispatcher: _Dispatcher = world.services["dispatcher"]
    dispatcher.retry_budget = int(step["waits"])
    try:
        await dispatcher._retry_withheld_wake(world.session(step.get("session")))
    except _RetryParked as parked:
        return {"parked": str(parked)}
    finally:
        dispatcher.retry_budget = 0
    return {"returned": True}


async def _release_focus(world: World, step: Mapping[str, Any]) -> Any:
    dispatcher: _Dispatcher = world.services["dispatcher"]
    dispatcher.release_focus_hold(_terminal_id(world, str(step["terminal_id"])))
    released = list(dispatcher._focus_releases)
    return {"released": list(await asyncio.gather(*released))}


async def _send_message(world: World, step: Mapping[str, Any]) -> Any:
    registry: InternalToolRegistry = world.services["registry"]
    arguments = _send_arguments(world, step)
    if "brief" in step:
        arguments["brief"] = step["brief"]
    with session_context_for_test(world.session(step.get("from"))):
        return await registry.call("send_message", arguments)


async def _send(world: World, step: Mapping[str, Any]) -> Any:
    mailbox: MailboxService = world.services["mailbox"]
    arguments = _send_arguments(world, step)
    return await mailbox.send(
        from_session_id=world.session(step.get("from")),
        target=arguments.pop("target"),
        content=arguments.pop("content"),
        **arguments,
    )


def _transition(world: World, step: Mapping[str, Any]) -> SessionStatusTransition:
    session_id = world.session(step.get("session"))
    row = world.db.fetchone("SELECT project_id FROM sessions WHERE id = %s", (session_id,))
    return SessionStatusTransition(
        session_id=session_id,
        project_id=str(row["project_id"]) if row is not None else "",
        agent_run_id=None,
        status=str(step["status"]),
        transitioned_at=world.clock.now(),
        seq_num=None,
        source=TRANSITION_SOURCE,
    )


async def call_step(world: World, step: Mapping[str, Any]) -> Any:
    """Run one wake, composer, node, batch, delivery or replay production call."""
    op = step["op"]
    replay: WakeReplayCoordinator = world.services["replay"]
    if op == "dispatch_live_wake":
        return await _dispatch(world, step)
    if op == "dispatch_live_wakes":
        sessions = [world.session(name) for name in step["sessions"]]
        return await world.services["dispatcher"].dispatch_live_wakes(sessions)
    if op == "run_composer_retry":
        return await _composer_retry(world, step)
    if op == "release_focus_hold":
        return await _release_focus(world, step)
    if op == "send":
        return await _send(world, step)
    if op == "send_message":
        return await _send_message(world, step)
    if op == "send_daemon_notice":
        runner = SimpleNamespace(
            database=world.db,
            session_manager=world.sessions,
            wake_dispatcher=world.services["wakes"],
        )
        return await send_daemon_notice(cast(Any, runner), str(step["content"]))
    if op == "wake_committed":
        mailbox: MailboxService = world.services["mailbox"]
        return await mailbox.wake_committed(world.message_ids[str(step["message"])])
    if op == "on_status_transition":
        return replay.on_status_transition(_transition(world, step))
    if op == "open":
        return await replay.open()
    if op == "request_replay":
        return await replay.request_replay(world.session(step.get("session")))
    if op == "close":
        return await replay.close()
    raise ValueError(f"unknown step op {op!r}")
