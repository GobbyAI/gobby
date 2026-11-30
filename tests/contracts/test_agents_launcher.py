"""The fake CLI launcher and its no-subprocess guard.

Every launch and signal entry point is first replaced by a recording tripwire, so no test
here can start or signal a real process whatever state the guard is in.
"""

from __future__ import annotations

import asyncio
import importlib
import re
import shutil
import subprocess
from collections.abc import Callable
from dataclasses import dataclass, field
from types import SimpleNamespace
from typing import Any, cast

import pytest

from gobby.agents import srt_runtime
from gobby.agents.spawn_models import SpawnRequest
from gobby.agents.srt_runtime import SandboxLaunch, SrtRuntimeError
from gobby.terminals import TerminalRuntimeRegistry
from tests.agents.prepared_spawn import prepared_spawn
from tests.contracts.agents_launcher import (
    GUARDED_CALLS,
    SYNTHETIC_BIN_DIR,
    LaunchGuardViolation,
    fake_launcher,
    no_subprocess_guard,
)
from tests.contracts.vector_support import CallLog
from tests.terminals.fakes import FakeRuntime, MemoryTerminalStore, runtime_registry

pytestmark = pytest.mark.unit

LAUNCH_CALLS = (
    "subprocess.Popen",
    "subprocess.run",
    "subprocess.call",
    "subprocess.check_call",
    "subprocess.check_output",
    "os.execl",
    "os.execle",
    "os.execlp",
    "os.execlpe",
    "os.execv",
    "os.execve",
    "os.execvp",
    "os.execvpe",
    "os.posix_spawn",
    "os.posix_spawnp",
    "os.system",
    "asyncio.create_subprocess_exec",
    "asyncio.create_subprocess_shell",
    "asyncio.subprocess.create_subprocess_exec",
    "asyncio.subprocess.create_subprocess_shell",
    "gobby.utils.spawn.run",
    "gobby.utils.spawn.popen",
    "gobby.utils.spawn.create_subprocess_exec",
    "gobby.utils.spawn.create_session_exec",
)
# The signal entry points: a case that reached one would signal a real process id.
SIGNAL_CALLS = ("os.kill", "os.killpg")
TRIPPED_CALLS = (*LAUNCH_CALLS, *SIGNAL_CALLS)


def _split(name: str) -> tuple[Any, str]:
    module_name, attribute = name.rsplit(".", 1)
    return importlib.import_module(module_name), attribute


@dataclass
class Tripwires:
    """The recording stubs standing in for the launch entry points, and what reached them."""

    stubs: dict[str, Callable[..., None]] = field(default_factory=dict)
    reached: list[str] = field(default_factory=list)


@pytest.fixture(autouse=True)
def tripwires(monkeypatch: pytest.MonkeyPatch) -> Tripwires:
    """Replace every launch and signal entry point with a stub that records it was reached."""
    wires = Tripwires()
    for name in TRIPPED_CALLS:
        module, attribute = _split(name)

        def tripwire(*_args: object, _name: str = name, **_kwargs: object) -> None:
            wires.reached.append(_name)

        monkeypatch.setattr(module, attribute, tripwire)
        wires.stubs[name] = tripwire
    return wires


def _spawn_request(**overrides: Any) -> SpawnRequest:
    values: dict[str, Any] = {
        "prompt": "synthetic prompt",
        "cwd": "/synthetic/checkout",
        "provider": "claude",
        "session_id": "synthetic-session",
        "run_id": "synthetic-run",
        "parent_session_id": "synthetic-parent",
        "project_id": "synthetic-project",
        "prepared_spawn": prepared_spawn(),
    }
    values.update(overrides)
    return SpawnRequest(**values)


def test_guarded_calls_name_every_launch_and_signal_entry_point() -> None:
    missing = sorted(set(TRIPPED_CALLS) - set(GUARDED_CALLS))

    assert missing == [], "the guard covers every process-launch and signal entry point"


@pytest.mark.parametrize("name", TRIPPED_CALLS)
def test_guard_refuses_each_launch_and_restores_it(name: str, tripwires: Tripwires) -> None:
    module, attribute = _split(name)

    with no_subprocess_guard() as guard:
        with pytest.raises(LaunchGuardViolation, match=re.escape(name)):
            getattr(module, attribute)("synthetic-provider")
        assert guard.reached == [name], "the guard notes the call it refused"

    assert tripwires.reached == [], "the refused call never reached the entry point"
    assert getattr(module, attribute) is tripwires.stubs[name], "the entry point is restored"


def test_fake_launcher_fails_a_case_that_swallowed_a_launch(tripwires: Tripwires) -> None:
    with pytest.raises(LaunchGuardViolation, match=re.escape("subprocess.run")):
        with fake_launcher():
            try:
                subprocess.run(["synthetic-provider"], check=False)
            except LaunchGuardViolation:
                pass

    assert tripwires.reached == [], "the swallowed call never reached the entry point"


def test_fake_launcher_binds_a_fake_runtime_to_each_spawn_request() -> None:
    with fake_launcher() as launcher:
        first = _spawn_request()
        second = _spawn_request(run_id="synthetic-run-2")

        assert isinstance(first.terminal_runtime_registry, TerminalRuntimeRegistry), (
            "a request built inside the launcher gets a runtime registry"
        )
        assert [store for store, _ in launcher.bindings] == [
            cast(MemoryTerminalStore, request.terminal_manager) for request in (first, second)
        ], "each request gets its own in-memory terminal store, in build order"
        assert all(isinstance(store, MemoryTerminalStore) for store, _ in launcher.bindings)
        assert all(isinstance(runtime, FakeRuntime) for _, runtime in launcher.bindings)
        assert first.write_coordinator is not None, "the request gets a write coordinator"

    after = _spawn_request()
    assert after.terminal_runtime_registry is None, "requests built after exit stay unbound"


def test_fake_launcher_keeps_a_request_that_brought_its_own_registry() -> None:
    own = runtime_registry(FakeRuntime())

    with fake_launcher() as launcher:
        request = _spawn_request(terminal_runtime_registry=own)
        bound = _spawn_request()

        assert request.terminal_runtime_registry is own, "a request's own registry is kept"
        assert [store for store, _ in launcher.bindings] == [
            cast(MemoryTerminalStore, bound.terminal_manager)
        ], "only the unbound request is bound"


def test_fake_launcher_answers_which_from_its_script_and_logs_each_lookup() -> None:
    real_which = shutil.which
    calls = CallLog()

    # The spawn, resume and SRT modules all look executables up through ``shutil.which``.
    with fake_launcher(which={"droid": None}, calls=calls) as launcher:
        assert shutil.which("synthetic-provider") == f"{SYNTHETIC_BIN_DIR}/synthetic-provider", (
            "an unscripted name resolves under the synthetic bin directory"
        )
        assert shutil.which("droid") is None, "a scripted absent name is absent"
        assert shutil.which("node", path="/synthetic/path") == f"{SYNTHETIC_BIN_DIR}/node", (
            "a lookup with a search path is answered from the script too"
        )
        assert launcher.calls is calls, "the launcher logs into the case's call log"

    assert calls.entries() == [
        {"collaborator": "shutil", "method": "which", "args": [name], "kwargs": {}, "outcome": "ok"}
        for name in ("synthetic-provider", "droid", "node")
    ], "each lookup is logged by executable name only"
    assert shutil.which is real_which, "shutil.which is restored on exit"


def test_fake_launcher_replaces_the_srt_preflight_with_a_logged_no_op(
    tripwires: Tripwires,
) -> None:
    real_preflight = srt_runtime._preflight_srt
    launch = cast(SandboxLaunch, SimpleNamespace(node_path=None))

    with fake_launcher() as launcher:
        try:
            asyncio.run(srt_runtime._preflight_srt(launch, "/synthetic/workspace", {}))
        except SrtRuntimeError as exc:
            pytest.fail(f"the real preflight ran inside the launcher: {exc}")
        entries = launcher.calls.entries()

    assert entries == [
        {
            "collaborator": "srt_runtime",
            "method": "preflight",
            "args": [],
            "kwargs": {},
            "outcome": "ok",
        }
    ], "the preflight is logged once with no host-specific arguments"
    assert srt_runtime._preflight_srt is real_preflight, "the preflight is restored on exit"
    assert tripwires.reached == [], "the preflight reached no launch entry point"
