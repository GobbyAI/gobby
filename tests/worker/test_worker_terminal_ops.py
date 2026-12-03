"""The terminal lifecycle ops: what they pass to the domain functions and what they answer."""

from __future__ import annotations

import asyncio
import inspect
from collections.abc import AsyncIterator
from contextlib import asynccontextmanager
from types import SimpleNamespace
from typing import Any

import pytest

from gobby.terminals import termination, web_spawn
from gobby.terminals.host_client import HostCommandError
from gobby.terminals.web_spawn import WebSpawnResult
from gobby.worker.decode import DecodeError
from gobby.worker.gate import owner_scope
from gobby.worker.ops import OPS, resolve

pytestmark = pytest.mark.unit


def _owner(*, row: object = None, runtime: object = None) -> SimpleNamespace:
    def resolve_backend(_backend: str) -> object:
        if runtime is None:
            raise LookupError("no native runtime")
        return runtime

    return SimpleNamespace(
        terminal_manager=SimpleNamespace(get=lambda _terminal_id: row),
        terminal_runtime_registry=SimpleNamespace(resolve=resolve_backend),
    )


def _call(owner: object, name: str, params: dict[str, object]) -> Any:
    """Decode ``params`` with the op's own specs, as the facade does, and run it."""
    op = OPS[name]
    assert params.keys() == op.params.keys()
    decoded = {key: spec.decode(params[key]) for key, spec in op.params.items()}

    async def run() -> Any:
        with owner_scope(owner):
            answer = resolve(op)(**decoded)
            assert inspect.isawaitable(answer)
            return await answer

    return asyncio.run(run())


SPAWN: dict[str, object] = {
    "project_id": "project",
    "rows": 24,
    "cols": 80,
    "cwd": "/work",
    "command": ["zsh", "-l"],
    "terminal_theme": {"background": "#000000"},
}


def test_spawn_passes_the_request_and_answers_the_outcome(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    seen: dict[str, object] = {}

    async def spawn(**kwargs: object) -> WebSpawnResult:
        seen.update(kwargs)
        return WebSpawnResult(False, "terminal", "host_unavailable", "gterm is down")

    monkeypatch.setattr(web_spawn, "spawn_web_terminal", spawn)
    runtime = SimpleNamespace(backend="native")
    owner = _owner(runtime=runtime)

    answer = _call(owner, "spawn_web_terminal", SPAWN)

    assert answer == {
        "success": False,
        "terminal_id": "terminal",
        "error": "host_unavailable",
        "error_detail": "gterm is down",
    }
    assert seen == {
        **SPAWN,
        "manager": owner.terminal_manager,
        "runtime": runtime,
        "session_id": None,
    }


def test_spawn_without_a_runtime_is_refused() -> None:
    assert _call(_owner(), "spawn_web_terminal", SPAWN) == {
        "success": False,
        "terminal_id": None,
        "error": "runtime_unavailable",
        "error_detail": "no native runtime",
    }


def test_spawn_refuses_a_theme_that_is_not_an_object() -> None:
    with pytest.raises(DecodeError):
        _call(_owner(), "spawn_web_terminal", {**SPAWN, "terminal_theme": "dark"})


@pytest.mark.parametrize(
    ("outcome", "answer"),
    [
        (SimpleNamespace(id="terminal"), {"killed": True, "error": None}),
        (None, {"killed": False, "error": None}),
        (RuntimeError("still present"), {"killed": False, "error": "still present"}),
        (TimeoutError(), {"killed": False, "error": "TimeoutError"}),
    ],
)
def test_terminate_answers_each_outcome(
    monkeypatch: pytest.MonkeyPatch, outcome: object, answer: dict[str, object]
) -> None:
    row = SimpleNamespace(id="terminal")
    owner = _owner(row=row)
    seen: list[object] = []

    async def kill(*args: object) -> object:
        seen.extend(args)
        if isinstance(outcome, Exception):
            raise outcome
        return outcome

    monkeypatch.setattr(termination, "kill_terminal", kill)

    assert _call(owner, "terminate_terminal", {"terminal_id": "terminal"}) == answer
    assert seen == [owner.terminal_manager, owner.terminal_runtime_registry, row]


def test_terminate_of_an_unknown_terminal_kills_nothing() -> None:
    answer = _call(_owner(), "terminate_terminal", {"terminal_id": "terminal"})

    assert answer == {"killed": False, "error": None}


@pytest.mark.parametrize(
    ("epoch", "failure", "expected", "calls"),
    [
        ("host-1", None, {"applied": True}, [(25, 90)]),
        ("host-2", None, {"applied": False, "refusal": "stale_terminal"}, []),
        ("host-1", "host_draining", {"applied": False, "refusal": "host_draining"}, [(25, 90)]),
    ],
)
def test_resize_fences_attempt_and_reports_host_refusal(
    epoch: str,
    failure: str | None,
    expected: dict[str, bool | str],
    calls: list[tuple[int, int]],
) -> None:
    seen: list[tuple[int, int]] = []
    row = SimpleNamespace(state="live", host_epoch="host-1", attempt_generation=3, backend="native")

    @asynccontextmanager
    async def settle_lock(terminal_id: str) -> AsyncIterator[None]:
        assert terminal_id == "terminal-1"
        yield

    async def resize(terminal: object, rows: int, cols: int) -> None:
        assert terminal is row
        seen.append((rows, cols))
        if failure:
            raise HostCommandError(failure)

    owner = _owner(row=row, runtime=SimpleNamespace(resize=resize))
    owner.terminal_manager.settle_lock = settle_lock
    params = {
        "terminal_id": "terminal-1",
        "host_epoch": epoch,
        "attempt_generation": 3,
        "rows": 25,
        "cols": 90,
    }
    assert _call(owner, "resize_terminal", params) == expected
    assert seen == calls
