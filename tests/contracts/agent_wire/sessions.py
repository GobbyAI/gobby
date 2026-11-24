"""Drivers that run each recorded session's real Python client against its scripted fake agent.

A session fixture is its own script (see ``loader``): its ``stdout`` lines are what the fake
agent writes, and its ``stdin`` lines are what the client sent when it was recorded. Replaying a
session installs the fakes on a temporary PATH directory, writes the fixture beside them as the
script, runs the session's driver against the real client in-process, and reads the fake's
capture back. Recording is the same replay, with the capture written as the new fixture.

Each run is isolated and pinned:

- ``os.environ`` is replaced for the run by ``run_environment``: PATH (the fakes first), a run
  HOME, ``LC_ALL=C`` and the terminal secret only. The baseline the fake diffs against is that
  environment, so a fixture's ``env`` names exactly the keys the client added or changed, on any
  machine. ``os.environ`` is restored afterwards.
- Every run path is under one run root, which the fixtures hold as ``@ROOT@``; the interpreter
  that terminal commands run is ``@PYTHON@`` (``loader.WirePins``).

The Claude driver builds ``ClaudeAgentOptions`` the way ``src/gobby/servers/chat_session.py``
does, with the run-volatile options left out: the system prompt is fixed text (the product
appends the working directory and session ids), and there is no ``settings`` file and no
``gobby`` MCP entry (both are absolute paths under the operator's home). The CLI is resolved
through PATH with the product's own ``_find_cli_path``.
"""

from __future__ import annotations

import asyncio
import json
import os
import shutil
import sys
import tempfile
from collections.abc import Awaitable, Callable, Iterator, Mapping
from contextlib import contextmanager
from dataclasses import dataclass, field
from pathlib import Path
from types import MappingProxyType
from typing import Any

from claude_agent_sdk import (
    ClaudeAgentOptions,
    ClaudeSDKClient,
    HookMatcher,
    PermissionResultAllow,
    create_sdk_mcp_server,
    tool,
)
from claude_agent_sdk.types import (
    HookContext,
    HookInput,
    HookJSONOutput,
    McpServerConfig,
    PermissionResult,
    ToolPermissionContext,
)

from gobby.adapters.codex_impl.client import CodexAppServerClient
from gobby.adapters.grok_acp_client import GrokACPClient
from gobby.agents.constants import MCP_TIMEOUT, MCP_TIMEOUT_VALUE
from gobby.servers.chat_session_helpers import _find_cli_path
from tests.contracts.agent_wire import loader

# Bounds every client call, so a script that does not match the client fails in seconds.
CALL_TIMEOUT_SECONDS = 20.0
SESSION_TIMEOUT_SECONDS = 90.0
ROOT_TOKEN = "@ROOT@"
PYTHON_TOKEN = "@PYTHON@"
PROMPT = "agent wire prompt"
# The terminal env session's secret: set in the client's environment, absent from the child's.
SECRET_KEY = "SECRET_TOKEN"
SECRET_VALUE = "agent-wire-terminal-secret"
# Windows needs these to start any process; they are kept when present.
KEPT_ENV = ("SYSTEMROOT", "WINDIR", "COMSPEC", "PATHEXT")
PRE_TOOL_ALLOW: Mapping[str, str] = MappingProxyType({"decision": "allow"})
PRE_TOOL_DENY: Mapping[str, str] = MappingProxyType({"decision": "deny", "reason": "no shell"})
# The key the Codex login sends; masked on the wire as ``loader.CODEX_API_KEY_MASK``.
CODEX_API_KEY = "agent-wire-login-value"
CODEX_APPROVAL_METHOD = "item/commandExecution/requestApproval"
CLAUDE_SYSTEM_PROMPT = "You are the agent wire recording."
CLAUDE_MODEL = "claude-agent-wire"
CLAUDE_MCP_SERVER = "wire"

BYPASS_SESSION = "grok_handshake_pre_tool_bypass"
BYPASS_VECTOR = "vectors/acp_handshake_pre_tool_bypass.json"
BYPASS_FILES = {"handshake": "work/handshake.txt", "prompt": "work/prompt.txt"}


@dataclass
class Run:
    """One session run: its root directory and what the driver observed."""

    root: Path
    observations: dict[str, Any] = field(default_factory=dict)

    @property
    def work(self) -> Path:
        return self.root / "work"


@dataclass(frozen=True)
class Replay:
    """A replayed session: the fake's capture and the driver's observations."""

    capture: dict[str, Any]
    observations: dict[str, Any]


Driver = Callable[[Run], Awaitable[None]]


# --- ACP (grok) ---------------------------------------------------------------------------


@dataclass(frozen=True)
class AcpSession:
    """How an ACP session's client runs: its cwd, the files it starts with and the gate."""

    cwd: str = "work"
    files: Mapping[str, str] = field(default_factory=dict)
    decision: Mapping[str, str] = PRE_TOOL_ALLOW


async def _drive_grok(run: Run, session: AcpSession) -> None:
    cwd = run.root / session.cwd
    cwd.mkdir(parents=True, exist_ok=True)
    for relative, content in session.files.items():
        path = run.root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")
    gate_calls: list[dict[str, Any]] = []

    async def pre_tool(payload: dict[str, Any]) -> dict[str, Any] | None:
        gate_calls.append(payload)
        return dict(session.decision)

    client = GrokACPClient(
        cwd=str(cwd),
        request_timeout=CALL_TIMEOUT_SECONDS,
        prompt_timeout=CALL_TIMEOUT_SECONDS,
    )
    try:
        await client.start()
        run.observations["handshake"] = {
            "pre_tool_calls": len(gate_calls),
            "file_written": (run.root / BYPASS_FILES["handshake"]).is_file(),
        }
        async for _ in client.send(PROMPT, pre_tool_callback=pre_tool):
            pass
        run.observations["prompt"] = {
            "pre_tool_calls": len(gate_calls) - run.observations["handshake"]["pre_tool_calls"],
            "file_written": (run.root / BYPASS_FILES["prompt"]).is_file(),
        }
    finally:
        await client.stop()


def _grok(session: AcpSession) -> Driver:
    async def drive(run: Run) -> None:
        await _drive_grok(run, session)

    return drive


# --- Codex app-server ---------------------------------------------------------------------


async def _approve(params: dict[str, Any]) -> dict[str, Any]:
    return {"decision": "accept"}


async def _thread_and_turn(client: CodexAppServerClient, run: Run) -> None:
    # start_turn, not run_turn: run_turn learns the turn id only after turn/start returns, so
    # a turn/completed read before that is never matched, and whether it is depends on timing.
    thread = await client.start_thread(cwd=str(run.work))
    await client.start_turn(thread.id, PROMPT)


async def _login(client: CodexAppServerClient, run: Run) -> None:
    await client.login_with_api_key(CODEX_API_KEY)
    await client.get_account_status()


async def _drive_codex(
    run: Run,
    scenario: Callable[[CodexAppServerClient, Run], Awaitable[None]],
    handlers: Mapping[str, Callable[[dict[str, Any]], Awaitable[dict[str, Any]]]],
) -> None:
    run.work.mkdir(parents=True, exist_ok=True)
    client = CodexAppServerClient()
    for method, handler in handlers.items():
        client.register_request_handler(method, handler)
    try:
        await client.start()
        await scenario(client, run)
        # stop() sends SIGTERM at once; let the fake finish its script and exit by itself
        # first, so the recorded exit is the script's and not the terminate's.
        process = client._process
        if process is not None:
            await asyncio.to_thread(process.wait, CALL_TIMEOUT_SECONDS)
    finally:
        await client.stop()


def _codex(
    scenario: Callable[[CodexAppServerClient, Run], Awaitable[None]],
    handlers: Mapping[str, Callable[[dict[str, Any]], Awaitable[dict[str, Any]]]] | None = None,
) -> Driver:
    async def drive(run: Run) -> None:
        await _drive_codex(run, scenario, handlers or {})

    return drive


# --- Claude SDK ---------------------------------------------------------------------------


async def _allow_tool(
    tool_name: str, tool_input: dict[str, Any], context: ToolPermissionContext
) -> PermissionResult:
    return PermissionResultAllow()


async def _pre_tool_hook(
    hook_input: HookInput, tool_use_id: str | None, context: HookContext
) -> HookJSONOutput:
    return {
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "allow",
            "permissionDecisionReason": "agent wire hook",
        }
    }


@tool("echo", "Echo the given text back.", {"text": str})
async def _echo(arguments: dict[str, Any]) -> dict[str, Any]:
    return {"content": [{"type": "text", "text": str(arguments["text"])}]}


def _claude_options(
    run: Run,
    *,
    hooks: bool = False,
    mcp: bool = False,
) -> ClaudeAgentOptions:
    mcp_servers: dict[str, McpServerConfig] = {}
    if mcp:
        mcp_servers[CLAUDE_MCP_SERVER] = create_sdk_mcp_server(CLAUDE_MCP_SERVER, tools=[_echo])
    return ClaudeAgentOptions(
        system_prompt=CLAUDE_SYSTEM_PROMPT,
        max_turns=None,
        permission_mode="default",
        allowed_tools=[f"mcp__{CLAUDE_MCP_SERVER}__*"],
        can_use_tool=_allow_tool,
        cli_path=_find_cli_path(),
        mcp_servers=mcp_servers,
        cwd=str(run.work),
        hooks={"PreToolUse": [HookMatcher(matcher="Bash", hooks=[_pre_tool_hook])]}
        if hooks
        else None,
        setting_sources=[],
        env={MCP_TIMEOUT: MCP_TIMEOUT_VALUE},
        include_partial_messages=True,
    )


async def _prompt_turn(client: ClaudeSDKClient) -> None:
    await client.query(PROMPT)
    async for _ in client.receive_response():
        pass


async def _interrupted_turn(client: ClaudeSDKClient) -> None:
    await client.query(PROMPT)
    await client.interrupt()
    async for _ in client.receive_response():
        pass


async def _permission_mode(client: ClaudeSDKClient) -> None:
    await client.set_permission_mode("acceptEdits")


async def _model(client: ClaudeSDKClient) -> None:
    await client.set_model(CLAUDE_MODEL)


def _claude(
    scenario: Callable[[ClaudeSDKClient], Awaitable[None]],
    *,
    hooks: bool = False,
    mcp: bool = False,
) -> Driver:
    async def drive(run: Run) -> None:
        run.work.mkdir(parents=True, exist_ok=True)
        client = ClaudeSDKClient(options=_claude_options(run, hooks=hooks, mcp=mcp))
        await client.connect()
        try:
            await scenario(client)
        finally:
            await client.disconnect()

    return drive


# --- The session table --------------------------------------------------------------------

DRIVERS: dict[str, Driver] = {
    "grok_handshake_prompt": _grok(AcpSession()),
    "grok_fs_read_write": _grok(AcpSession(files={"work/notes.txt": "alpha\nbeta\ngamma\n"})),
    "grok_terminal_lifecycle": _grok(AcpSession()),
    "grok_request_permission": _grok(AcpSession()),
    "grok_unknown_client_method": _grok(AcpSession()),
    "grok_fs_refuses_nested_git_path": _grok(AcpSession(files={"work/src/.git/config": "x\n"})),
    "grok_fs_refuses_root_inside_git_dir": _grok(
        AcpSession(cwd="work/.git/inner", files={"work/.git/inner/notes.txt": "x\n"})
    ),
    "grok_fs_refuses_outside_root": _grok(AcpSession(files={"outside.txt": "x\n"})),
    "grok_terminal_env_allowlist": _grok(AcpSession()),
    "grok_terminal_output_character_boundary": _grok(AcpSession()),
    "grok_terminal_refuses_relative_cwd": _grok(AcpSession()),
    "grok_terminal_pre_tool_block": _grok(AcpSession(decision=PRE_TOOL_DENY)),
    BYPASS_SESSION: _grok(AcpSession(decision=PRE_TOOL_DENY)),
    "claude_initialize_prompt": _claude(_prompt_turn),
    "claude_can_use_tool": _claude(_prompt_turn),
    "claude_hook_callback": _claude(_prompt_turn, hooks=True),
    "claude_mcp_message": _claude(_prompt_turn, mcp=True),
    "claude_interrupt": _claude(_interrupted_turn),
    "claude_set_permission_mode": _claude(_permission_mode),
    "claude_set_model": _claude(_model),
    "codex_thread_turn": _codex(_thread_and_turn),
    "codex_account_login": _codex(_login),
    "codex_server_request_approval": _codex(_thread_and_turn, {CODEX_APPROVAL_METHOD: _approve}),
    "codex_unhandled_server_request": _codex(_thread_and_turn),
}


@contextmanager
def run_environment(bin_dir: Path, root: Path) -> Iterator[dict[str, str]]:
    """Replace ``os.environ`` with the pinned run environment; restore it afterwards."""
    saved = dict(os.environ)
    home = root / "home"
    home.mkdir(parents=True, exist_ok=True)
    pinned = {key: saved[key] for key in KEPT_ENV if key in saved}
    pinned.update(
        {
            "PATH": f"{bin_dir}{os.pathsep}{os.defpath}",
            "HOME": str(home),
            "LC_ALL": "C",
            SECRET_KEY: SECRET_VALUE,
        }
    )
    os.environ.clear()
    os.environ.update(pinned)
    try:
        yield dict(os.environ)
    finally:
        os.environ.clear()
        os.environ.update(saved)


def _write_json(path: Path, document: object) -> None:
    path.write_text(json.dumps(document, indent=2) + "\n", encoding="utf-8")


def replay(fixture: Mapping[str, Any], bin_dir: Path) -> Replay:
    """Run ``fixture``'s session against the fakes installed in ``bin_dir``."""
    name = fixture["session"]
    driver = DRIVERS.get(name)
    if driver is None:
        raise loader.AgentWireError(f"session {name} has no driver")
    client = fixture["client"]
    capture_path = bin_dir / f"{client}.capture.json"
    capture_path.unlink(missing_ok=True)
    _write_json(bin_dir / f"{client}.script.json", dict(fixture))
    unresolved = Path(tempfile.mkdtemp(prefix="agent-wire-"))
    root = unresolved.resolve()
    _write_json(
        bin_dir / loader.PLACEHOLDERS_FILE,
        [[ROOT_TOKEN, str(root)], [ROOT_TOKEN, str(unresolved)], [PYTHON_TOKEN, sys.executable]],
    )
    run = Run(root=root)
    try:
        with run_environment(bin_dir, root) as baseline:
            loader.write_baseline(bin_dir / loader.BASELINE_FILE, baseline)
            asyncio.run(asyncio.wait_for(driver(run), SESSION_TIMEOUT_SECONDS))
    finally:
        shutil.rmtree(unresolved, ignore_errors=True)
    if not capture_path.is_file():
        raise loader.AgentWireError(f"session {name} left no capture")
    capture = json.loads(capture_path.read_text(encoding="utf-8"))
    return Replay(capture=capture, observations=run.observations)


def _replies(capture: Mapping[str, Any]) -> dict[Any, dict[str, Any]]:
    return {
        line["json"]["id"]: line["json"]
        for line in capture["lines"]
        if line["dir"] == "stdin" and "id" in line["json"] and "method" not in line["json"]
    }


def bypass_vector(result: Replay) -> dict[str, Any]:
    """The handshake-time pre-tool bypass as Python's calls and results.

    It records a known Python defect as observed: the handshake-time write runs with no pre-tool
    check, and the prompt-time write is denied.
    """
    writes = [
        line["json"]
        for line in result.capture["lines"]
        if line["dir"] == "stdout" and line["json"].get("method") == "fs/write_text_file"
    ]
    replies = _replies(result.capture)
    phases = (("handshake", "start"), ("prompt", "send"))
    if len(writes) != len(phases):
        raise loader.AgentWireError(f"{BYPASS_SESSION} carries {len(writes)} writes, not 2")
    return {
        "vector": "acp_handshake_pre_tool_bypass",
        "known_bad": True,
        "session": BYPASS_SESSION,
        "observed": (
            "An fs/write_text_file the agent sends while the client waits for session/new is "
            "served with no pre-tool check and the file is written; the same request during "
            "session/prompt is denied by the pre-tool callback."
        ),
        "pre_tool_decision": dict(PRE_TOOL_DENY),
        "calls": [
            {
                "phase": phase,
                "call": call,
                "agent_request": request,
                "pre_tool_calls": result.observations[phase]["pre_tool_calls"],
                "reply": replies.get(request["id"]),
                "file_written": result.observations[phase]["file_written"],
            }
            for (phase, call), request in zip(phases, writes, strict=True)
        ],
    }


def record(names: list[str], scratch: Path) -> dict[str, dict[str, Any]]:
    """Record ``names`` from their current fixtures; each document keyed by its path.

    A capture the fake left incomplete, or one that fails the fixture checks, is refused.
    """
    documents: dict[str, dict[str, Any]] = {}
    for name in names:
        script = loader.load_fixture(loader.AGENT_WIRE_DIR / f"{name}.json")
        bin_dir = scratch / name
        bin_dir.mkdir(parents=True)
        loader.install_fakes(bin_dir)
        result = replay(script, bin_dir)
        if result.capture.get("complete") is not True:
            raise loader.AgentWireError(f"session {name} did not finish its script")
        fixture = {key: result.capture[key] for key in loader.FIXTURE_KEYS}
        problems = loader.fixture_problems(fixture)
        if problems:
            raise loader.AgentWireError(f"session {name}: " + "; ".join(problems))
        documents[f"{name}.json"] = fixture
        if name == BYPASS_SESSION:
            documents[BYPASS_VECTOR] = bypass_vector(result)
    return documents


def write_documents(documents: Mapping[str, Mapping[str, Any]], root: Path) -> None:
    """Write recorded documents under ``root`` at their paths."""
    for relative, document in documents.items():
        path = root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        _write_json(path, document)
