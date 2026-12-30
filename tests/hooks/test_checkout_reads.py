"""Hub checkout-read seam: node origin, delivery memo, latch and git routing (#24522)."""

from __future__ import annotations

import asyncio
import base64
import logging
import subprocess
from pathlib import Path
from typing import Any, NoReturn, cast
from unittest.mock import AsyncMock, MagicMock

import pytest

from gobby.adapters.claude_code import ClaudeCodeAdapter
from gobby.hooks import checkout_reads
from gobby.hooks.adapter_execution import run_adapter_hook
from gobby.hooks.checkout_reads import (
    CheckoutReadUnavailable,
    delivery_scope,
    event_machine_id,
    node_origin,
    path_facts,
    run_git,
    run_git_async,
)
from gobby.hooks.events import HookEvent, HookResponse
from gobby.hooks.hook_manager import HookManager
from gobby.hooks.receipt_effects import STAGED_EFFECTS_FIELD
from gobby.workflows.state_manager import SessionVariableManager
from tests.hooks.checkout_read_fakes import HUB_MACHINE, NODE_MACHINE, FakeNode

pytestmark = pytest.mark.unit

_TIMEOUT = 5.0
_LATCHING = (
    "loop_thread",
    "node_routing_unavailable",
    "node_reply_lost",
    "node_offline",
    "node_timeout",
    "channel_closed",
)
_NON_LATCHING = ("no_project_root", "invalid_payload", "outside")


@pytest.fixture
def node(monkeypatch: pytest.MonkeyPatch) -> FakeNode:
    fake = FakeNode()
    fake.install(monkeypatch)
    return fake


def _adapter_payload(cwd: str, machine_id: str | None) -> dict[str, Any]:
    input_data: dict[str, Any] = {
        "source_event_id": "env-checkout-read",
        "tool_name": "Bash",
        "tool_input": {"command": "echo ok"},
        "cwd": cwd,
    }
    if machine_id is not None:
        input_data["machine_id"] = machine_id
    return {
        "_platform_session_id": "checkout-read-session",
        "hook_type": "pre-tool-use",
        "source": "claude",
        "input_data": input_data,
    }


def _observe() -> tuple[bool, str | None]:
    return node_origin(), event_machine_id()


async def _observe_async() -> tuple[bool, str | None]:
    return _observe()


@pytest.mark.asyncio
async def test_delivery_scope_marks_node_origin(node: FakeNode, tmp_path: Path) -> None:
    cwd = str(tmp_path)
    loop = asyncio.get_running_loop()
    assert node_origin() is False

    with delivery_scope(NODE_MACHINE, loop, cwd):
        assert node_origin() is True
        assert event_machine_id() == NODE_MACHINE
        assert await asyncio.to_thread(_observe) == (True, NODE_MACHINE)
        assert await asyncio.to_thread(asyncio.run, _observe_async()) == (True, NODE_MACHINE)

    for machine_id in (HUB_MACHINE, None):
        with delivery_scope(machine_id, loop, cwd):
            assert node_origin() is False
            assert event_machine_id() == HUB_MACHINE
    assert node_origin() is False

    seen: list[tuple[bool, str | None]] = []

    def handle(event: object) -> HookResponse:
        seen.append((node_origin(), event_machine_id()))
        return HookResponse(decision="allow")

    hook_manager = MagicMock()
    hook_manager.handle.side_effect = handle
    result = await run_adapter_hook(
        ClaudeCodeAdapter(),
        _adapter_payload(cwd, NODE_MACHINE),
        hook_manager,
        timeout_seconds=_TIMEOUT,
    )
    assert result == {"continue": True}
    assert seen == [(True, NODE_MACHINE)]
    assert node_origin() is False


@pytest.mark.asyncio
async def test_path_facts_queries_node_once_per_delivery(node: FakeNode, tmp_path: Path) -> None:
    cwd = str(tmp_path)
    alpha, beta, gamma = f"{cwd}/alpha.txt", f"{cwd}/beta.txt", f"{cwd}/gamma.txt"
    node.add_file(NODE_MACHINE, alpha, b"alpha")
    node.add_file(NODE_MACHINE, beta, b"beta")
    node.add_file(NODE_MACHINE, gamma, b"gamma")
    node.set_checkout(NODE_MACHINE, cwd, root=cwd, project_id="project-a")
    loop = asyncio.get_running_loop()

    with delivery_scope(NODE_MACHINE, loop, cwd):
        first = await asyncio.to_thread(path_facts, [alpha, beta], read_limit=64)
        assert [fact.path for fact in first.files] == [alpha, beta]
        assert (first.root, first.project_id) == (cwd, "project-a")
        assert [fact.data for fact in first.files] == [b"alpha", b"beta"]
        assert first.files[0].kind == "file"
        assert node.requests == [
            (
                NODE_MACHINE,
                "checkout.read",
                {"cwd": cwd, "query": {"kind": "files", "paths": [alpha, beta], "read_limit": 64}},
                5000,
            )
        ]

        repeat = await asyncio.to_thread(path_facts, [alpha], read_limit=64)
        assert [fact.data for fact in repeat.files] == [b"alpha"]
        assert len(node.requests) == 1

        await asyncio.to_thread(path_facts, [alpha, gamma], read_limit=64)
        assert len(node.requests) == 2
        assert node.requests[-1][2]["query"]["paths"] == [gamma]

        other_cwd = f"{tmp_path}/other"
        delta = f"{other_cwd}/delta.txt"
        node.add_file(NODE_MACHINE, delta, b"delta")
        node.set_checkout(NODE_MACHINE, other_cwd, root=other_cwd, project_id="project-other")
        elsewhere = await asyncio.to_thread(path_facts, [delta], cwd=other_cwd, read_limit=64)
        assert (elsewhere.root, elsewhere.project_id) == (other_cwd, "project-other")
        assert [fact.data for fact in elsewhere.files] == [b"delta"]
        assert len(node.requests) == 3
        assert node.requests[-1][2]["cwd"] == other_cwd
        back = await asyncio.to_thread(path_facts, [alpha], read_limit=64)
        assert (back.root, back.project_id) == (cwd, "project-a")
        assert len(node.requests) == 3

    with delivery_scope(None, loop, cwd), pytest.raises(RuntimeError):
        path_facts([alpha], read_limit=64)


@pytest.mark.asyncio
@pytest.mark.parametrize("first_prefix", [b"", b"alp"])
async def test_path_facts_retries_first_entry_cut_by_reply_budget(
    node: FakeNode, tmp_path: Path, monkeypatch: pytest.MonkeyPatch, first_prefix: bytes
) -> None:
    cwd = str(tmp_path)
    alpha, beta = f"{cwd}/alpha.txt", f"{cwd}/beta.txt"
    node.add_file(NODE_MACHINE, alpha, b"alpha")
    node.add_file(NODE_MACHINE, beta, b"")
    node.set_checkout(NODE_MACHINE, cwd, root=cwd, project_id="project-a")
    send = node.send

    async def budgeted_send(
        machine_id: str, command: str, payload: dict[str, Any], timeout_ms: int
    ) -> dict[str, Any]:
        reply = await send(machine_id, command, payload, timeout_ms)
        if payload["query"]["paths"] == [alpha, beta]:
            reply["files"][0]["data"] = base64.b64encode(first_prefix).decode("ascii")
            reply["files"][0]["truncated"] = True
        return reply

    monkeypatch.setattr(node, "send", budgeted_send)
    with delivery_scope(NODE_MACHINE, asyncio.get_running_loop(), cwd):
        facts = await asyncio.to_thread(path_facts, [alpha, beta], read_limit=64)
        assert [(fact.path, fact.data, fact.truncated) for fact in facts.files] == [
            (alpha, b"alpha", False),
            (beta, b"", False),
        ]
        cached = await asyncio.to_thread(path_facts, [alpha, beta], read_limit=64)
        assert cached == facts

    assert [request[2]["query"]["paths"] for request in node.requests] == [[alpha, beta], [alpha]]


@pytest.mark.asyncio
async def test_path_facts_refuses_a_cut_singleton_without_latching_delivery(
    node: FakeNode, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    cwd = str(tmp_path)
    path = f"{cwd}/alpha.txt"
    node.add_file(NODE_MACHINE, path, b"alpha")
    node.set_checkout(NODE_MACHINE, cwd, root=cwd, project_id="project-a")
    send = node.send

    async def budgeted_send(
        machine_id: str, command: str, payload: dict[str, Any], timeout_ms: int
    ) -> dict[str, Any]:
        reply = await send(machine_id, command, payload, timeout_ms)
        if len(node.requests) == 1:
            reply["files"][0]["data"] = ""
            reply["files"][0]["truncated"] = True
        return reply

    monkeypatch.setattr(node, "send", budgeted_send)
    with delivery_scope(NODE_MACHINE, asyncio.get_running_loop(), cwd):
        with pytest.raises(CheckoutReadUnavailable) as refusal:
            await asyncio.to_thread(path_facts, [path], read_limit=64)
        assert refusal.value.code == "truncated"
        assert len(node.requests) == 1

        facts = await asyncio.to_thread(path_facts, [path], read_limit=64)
        assert [(fact.path, fact.data, fact.truncated) for fact in facts.files] == [
            (path, b"alpha", False)
        ]

    assert [request[2]["query"]["paths"] for request in node.requests] == [[path], [path]]


@pytest.mark.asyncio
@pytest.mark.parametrize("code", [*_LATCHING, *_NON_LATCHING])
async def test_unavailable_answers_latch_per_delivery(
    node: FakeNode, tmp_path: Path, code: str
) -> None:
    cwd = str(tmp_path)
    first_path, second_path = f"{cwd}/first.txt", f"{cwd}/second.txt"
    node.add_file(NODE_MACHINE, first_path, b"first")
    node.add_file(NODE_MACHINE, second_path, b"second")
    loop = asyncio.get_running_loop()
    on_loop = code == "loop_thread"
    if not on_loop:
        node.fail(NODE_MACHINE, code, "none" if code in _NON_LATCHING else None)

    with delivery_scope(NODE_MACHINE, loop, cwd):
        with pytest.raises(CheckoutReadUnavailable) as first:
            if on_loop:
                path_facts([first_path])
            else:
                await asyncio.to_thread(path_facts, [first_path])
        assert first.value.code == code
        assert first.value.machine_id == NODE_MACHINE
        assert str(first.value) == f"checkout_read_unavailable: {code} (machine {NODE_MACHINE})"
        sent = len(node.requests)
        assert sent == (0 if on_loop else 1)

        node.recover(NODE_MACHINE)
        if code in _LATCHING:
            with pytest.raises(CheckoutReadUnavailable) as later:
                await asyncio.to_thread(path_facts, [second_path])
            assert later.value.code == code
            assert len(node.requests) == sent
        else:
            facts = await asyncio.to_thread(path_facts, [second_path])
            assert [fact.data for fact in facts.files] == [b"second"]
            assert len(node.requests) == sent + 1


@pytest.mark.asyncio
async def test_run_git_routes_by_origin(node: FakeNode, tmp_path: Path) -> None:
    cwd = str(tmp_path)
    loop = asyncio.get_running_loop()
    subprocess.run(["git", "-C", cwd, "init", "-q"], check=True)

    with delivery_scope(None, loop, cwd):
        local = run_git(["rev-parse", "--is-inside-work-tree"], cwd=cwd, timeout=_TIMEOUT)
    assert local.returncode == 0
    assert local.stdout == b"true\n"
    assert node.requests == []

    node.set_git(NODE_MACHINE, stdout=b"abc\n")
    with delivery_scope(NODE_MACHINE, loop, cwd):
        done = await asyncio.to_thread(
            run_git, ["log", "-1"], cwd=cwd, timeout=7.5, input_bytes=b"in"
        )
        assert done.returncode == 0
        assert done.stdout == b"abc\n"
        assert done.stderr == b""
        assert node.requests[-1] == (
            NODE_MACHINE,
            "checkout.read",
            {
                "cwd": cwd,
                "query": {
                    "kind": "git",
                    "args": ["log", "-1"],
                    "stdin": base64.b64encode(b"in").decode("ascii"),
                    "timeout_ms": 7500,
                },
            },
            7500,
        )
        awaited = await run_git_async(["log", "-1"], cwd=cwd, timeout=7.5)
        assert awaited.stdout == b"abc\n"

        node.set_git(NODE_MACHINE, exit_code=128, stderr="fatal: not a repository\n")
        failed = await asyncio.to_thread(run_git, ["status"], cwd=cwd, timeout=_TIMEOUT)
        assert failed.returncode == 128
        assert failed.stderr == b"fatal: not a repository\n"

        node.set_git(NODE_MACHINE, exit_code=None, timed_out=True)
        with pytest.raises(subprocess.TimeoutExpired):
            await asyncio.to_thread(run_git, ["status"], cwd=cwd, timeout=_TIMEOUT)

        node.set_git(NODE_MACHINE, exit_code=0, stdout=b"x" * 16, truncated=True)
        with pytest.raises(CheckoutReadUnavailable) as cut:
            await asyncio.to_thread(run_git, ["ls-files"], cwd=cwd, timeout=_TIMEOUT)
        assert cut.value.code == "truncated"

        node.set_git(NODE_MACHINE, stdout=b"ok\n")
        after = await asyncio.to_thread(run_git, ["ls-files"], cwd=cwd, timeout=_TIMEOUT)
        assert after.stdout == b"ok\n"


@pytest.mark.asyncio
async def test_node_content_stays_in_delivery_memo(
    node: FakeNode,
    tmp_path: Path,
    caplog: pytest.LogCaptureFixture,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    cwd = str(tmp_path)
    secret_path = f"{cwd}/secret.txt"
    node.add_file(NODE_MACHINE, secret_path, b"SECRET-FILE-BODY")
    node.set_git(NODE_MACHINE, stdout=b"SECRET-GIT-OUTPUT\n")
    seen: list[tuple[bytes | None, bytes]] = []
    set_variable = MagicMock()
    merge_variables = MagicMock()
    monkeypatch.setattr(SessionVariableManager, "set_variable", set_variable)
    monkeypatch.setattr(SessionVariableManager, "merge_variables", merge_variables)
    broadcasted = asyncio.Event()

    async def broadcast(event: HookEvent, response: HookResponse) -> None:
        broadcasted.set()

    broadcaster = MagicMock()
    broadcaster.broadcast_event = AsyncMock(side_effect=broadcast)

    def read_inside_delivery(event: object) -> HookResponse:
        facts = path_facts([secret_path], read_limit=64)
        git = run_git(["log"], cwd=cwd, timeout=_TIMEOUT)
        seen.append((facts.files[0].data, git.stdout))
        return HookManager._complete_response(
            cast(HookManager, hook_manager),
            cast(HookEvent, event),
            HookResponse(decision="allow"),
            None,
        )

    hook_manager = MagicMock()
    hook_manager.broadcaster = broadcaster
    hook_manager._loop = asyncio.get_running_loop()
    hook_manager.handle.side_effect = read_inside_delivery
    caplog.set_level(logging.DEBUG)
    result = await run_adapter_hook(
        ClaudeCodeAdapter(),
        _adapter_payload(cwd, NODE_MACHINE),
        hook_manager,
        timeout_seconds=_TIMEOUT,
    )

    # Positive control: the handler read the content, so the sink checks are not vacuous.
    await asyncio.wait_for(broadcasted.wait(), timeout=_TIMEOUT)
    assert seen == [(b"SECRET-FILE-BODY", b"SECRET-GIT-OUTPUT\n")]
    set_variable.assert_not_called()
    merge_variables.assert_not_called()
    assert STAGED_EFFECTS_FIELD not in result
    broadcaster.broadcast_event.assert_awaited_once()
    sinks = (
        repr(hook_manager.mock_calls)
        + repr(result)
        + caplog.text
        + repr(set_variable.mock_calls)
        + repr(merge_variables.mock_calls)
        + repr(broadcaster.broadcast_event.await_args)
    )
    for secret in (b"SECRET-FILE-BODY", b"SECRET-GIT-OUTPUT"):
        assert secret.decode("ascii") not in sinks
        assert base64.b64encode(secret).decode("ascii") not in sinks


@pytest.mark.asyncio
async def test_closed_loop_latches_channel_closed(node: FakeNode, tmp_path: Path) -> None:
    cwd = str(tmp_path)
    path = f"{cwd}/closed.txt"
    node.add_file(NODE_MACHINE, path, b"closed")
    closed = asyncio.new_event_loop()
    closed.close()

    with delivery_scope(NODE_MACHINE, closed, cwd):
        with pytest.raises(CheckoutReadUnavailable) as first:
            path_facts([path], read_limit=64)
        assert first.value.code == "channel_closed"
        assert first.value.machine_id == NODE_MACHINE
        with pytest.raises(CheckoutReadUnavailable) as later:
            path_facts([path], read_limit=64)
        assert later.value.code == "channel_closed"

    with delivery_scope(NODE_MACHINE, closed, cwd):
        with pytest.raises(CheckoutReadUnavailable) as awaited:
            await run_git_async(["status"], cwd=cwd, timeout=_TIMEOUT)
        assert awaited.value.code == "channel_closed"
    assert node.requests == []


def test_local_run_git_ignores_inherited_git_env(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    repo = tmp_path / "repo"
    other = tmp_path / "other"
    for checkout in (repo, other):
        checkout.mkdir()
        subprocess.run(["git", "-C", str(checkout), "init", "-q"], check=True)
    monkeypatch.setenv("GIT_DIR", str(other / ".git"))

    local = run_git(["rev-parse", "--absolute-git-dir"], cwd=str(repo), timeout=_TIMEOUT)

    assert local.returncode == 0
    assert Path(local.stdout.decode("utf-8").strip()).resolve() == (repo / ".git").resolve()


async def _hold_unanswered() -> NoReturn:
    """Stand in for a node that never replies. Only the seam or the caller may end the wait."""
    try:
        await asyncio.wait_for(asyncio.Event().wait(), timeout=_TIMEOUT)
    except TimeoutError as exc:
        raise AssertionError("the seam did not cut off an unanswered send") from exc
    raise AssertionError("an unanswered send cannot return")


@pytest.mark.asyncio
async def test_send_cancellation_is_mapped(
    node: FakeNode, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    cwd = str(tmp_path)
    node.add_file(NODE_MACHINE, f"{cwd}/cancelled.txt", b"cancelled")
    loop = asyncio.get_running_loop()

    async def cancelled_send(
        machine_id: str, command: str, payload: dict[str, Any], timeout_ms: int = 30000
    ) -> dict[str, Any]:
        raise asyncio.CancelledError

    monkeypatch.setattr(node, "send", cancelled_send)

    # Worker thread: the bridge future reports the cancelled send as a concurrent CancelledError.
    with delivery_scope(NODE_MACHINE, loop, cwd):
        with pytest.raises(CheckoutReadUnavailable) as worker:
            await asyncio.to_thread(run_git, ["status"], cwd=cwd, timeout=_TIMEOUT)
    assert (worker.value.code, worker.value.machine_id) == ("node_reply_lost", NODE_MACHINE)

    # Same loop: the send is awaited directly, so asyncio.CancelledError surfaces in the caller.
    with delivery_scope(NODE_MACHINE, loop, cwd):
        with pytest.raises(CheckoutReadUnavailable) as same_loop:
            await run_git_async(["status"], cwd=cwd, timeout=_TIMEOUT)
    assert same_loop.value.code == "node_reply_lost"

    # Foreign loop: the bridge future is wrapped, so the caller's loop sees asyncio.CancelledError.
    def foreign_loop_read() -> CheckoutReadUnavailable:
        with pytest.raises(CheckoutReadUnavailable) as foreign:
            asyncio.run(run_git_async(["status"], cwd=cwd, timeout=_TIMEOUT))
        return foreign.value

    with delivery_scope(NODE_MACHINE, loop, cwd):
        foreign_error = await asyncio.to_thread(foreign_loop_read)
    assert (foreign_error.code, foreign_error.machine_id) == ("node_reply_lost", NODE_MACHINE)

    # The caller's own cancellation is not mapped: it still reaches the caller as CancelledError.
    entered = asyncio.Event()

    async def held_send(
        machine_id: str, command: str, payload: dict[str, Any], timeout_ms: int = 30000
    ) -> dict[str, Any]:
        entered.set()
        await _hold_unanswered()

    monkeypatch.setattr(node, "send", held_send)
    with delivery_scope(NODE_MACHINE, loop, cwd):
        reader = asyncio.create_task(run_git_async(["status"], cwd=cwd, timeout=_TIMEOUT))
        await asyncio.wait_for(entered.wait(), timeout=_TIMEOUT)
        reader.cancel()
        with pytest.raises(asyncio.CancelledError):
            await reader


@pytest.mark.asyncio
async def test_path_facts_empty_paths_skips_node_query(node: FakeNode, tmp_path: Path) -> None:
    cwd = str(tmp_path)
    other_cwd = f"{tmp_path}/other"
    node.add_file(NODE_MACHINE, f"{cwd}/alpha.txt", b"alpha")
    node.set_checkout(NODE_MACHINE, cwd, root=cwd, project_id="project-a")
    node.set_checkout(NODE_MACHINE, other_cwd, root=other_cwd, project_id="project-other")
    loop = asyncio.get_running_loop()

    with delivery_scope(NODE_MACHINE, loop, cwd):
        # No cached header yet: one header-only request supplies the checkout facts.
        first = await asyncio.to_thread(path_facts, ())
        assert (first.root, first.project_id) == (cwd, "project-a")
        assert first.files == ()
        assert node.requests == [
            (
                NODE_MACHINE,
                "checkout.read",
                {"cwd": cwd, "query": {"kind": "files", "paths": [], "read_limit": None}},
                5000,
            )
        ]

        # The memo holds the header, so repeat calls make no request, whatever the read_limit.
        repeat = await asyncio.to_thread(path_facts, (), read_limit=64)
        assert (repeat.root, repeat.project_id) == (cwd, "project-a")
        assert repeat.files == ()
        assert len(node.requests) == 1

        # Headers are kept per checkout: another cwd gets its own request and its own facts.
        elsewhere = await asyncio.to_thread(path_facts, (), cwd=other_cwd)
        assert (elsewhere.root, elsewhere.project_id) == (other_cwd, "project-other")
        assert len(node.requests) == 2
        assert node.requests[-1][2]["cwd"] == other_cwd
        back = await asyncio.to_thread(path_facts, (), cwd=cwd)
        assert (back.root, back.project_id) == (cwd, "project-a")
        assert len(node.requests) == 2


@pytest.mark.asyncio
async def test_send_timeout_returns_mapped_error(
    node: FakeNode, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    cwd = str(tmp_path)
    loop = asyncio.get_running_loop()

    async def slow_send(
        machine_id: str, command: str, payload: dict[str, Any], timeout_ms: int = 30000
    ) -> dict[str, Any]:
        await _hold_unanswered()

    monkeypatch.setattr(node, "send", slow_send)
    monkeypatch.setattr(checkout_reads, "_BRIDGE_MARGIN_S", 0.0)

    with delivery_scope(NODE_MACHINE, loop, cwd):
        with pytest.raises(CheckoutReadUnavailable) as worker:
            await asyncio.to_thread(run_git, ["status"], cwd=cwd, timeout=0.05)
        assert (worker.value.code, worker.value.machine_id) == ("node_timeout", NODE_MACHINE)
    with delivery_scope(NODE_MACHINE, loop, cwd):
        with pytest.raises(CheckoutReadUnavailable) as same_loop:
            await run_git_async(["status"], cwd=cwd, timeout=0.05)
        assert same_loop.value.code == "node_timeout"
