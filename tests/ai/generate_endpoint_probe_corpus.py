"""Corpus for the native generation-endpoint probe client ``gruntime::probe``.

Every expectation is what ``gobby.ai.endpoint_activation`` does under the repository's
Python when its probe chain runs against ``crates/gruntime/tests/fixtures/probe_fakes.py``:
the outcome, what the fakes received, and the retry delays it asked for. A case scripts the
fakes and declares which probes degrade, or that the chain fails, and for how long it waits
between attempts. The generator refuses a run that does something else, leaves a scripted
answer unused, shows the API key in its outcome, or leaves a fake process running.

``text`` values are compared exactly. A text that embeds the message of a library exception
(the OpenAI SDK's rendering of a JSON body, its and httpx's transport errors, and ``json``)
is recorded as ``{"prefix": ...}``, the part the native client must match. The prefix is
declared per case in ``library_text`` and checked against the live text.

No expectation holds a path, port or pid. The fakes normalize their log, as their docstring
says. In an outcome the fake endpoint's port is written ``{port}``, the probe image's colour
``{color}`` and the other colour a scripted reply names ``{other_color}``; a suite fills
them in from ``port`` and ``colors`` in the case directory. ``api_base`` carries ``{port}``
too.

The environment of a chat case names the fake endpoint as its HTTP proxy and exempts
127.0.0.1. The ``environment_proxy`` cases have a base that only the proxy can answer; in
every other case a proxied request would show in the log. A ``tls`` case's endpoint serves
HTTPS with a CA made at its start, and its ``trust`` names that CA in ``SSL_CERT_FILE`` or
``SSL_CERT_DIR``, as paths relative to the case directory, colon-separated.

A chain that ran into its deadline must have ended every ``codex`` process it started when
it answers.

The chains repeat most of their requests, so ``log_entries`` holds each distinct entry once
and a case's ``log`` lists their indexes; ``expected_log`` resolves them. ``base_env`` is the
part of the environment that every case shares and that holds no path.

``g_format`` holds floats and Python's ``format(value, "g")``.

The output is deterministic: sorted keys, ASCII escapes and a trailing newline.

Run: ``uv run --no-sync python -m tests.ai.generate_endpoint_probe_corpus``.
"""

from __future__ import annotations

import asyncio
import importlib
import json
import os
import re
import shlex
import signal
import subprocess
import sys
import tempfile
import time
from collections.abc import Iterator, Sequence
from contextlib import contextmanager
from dataclasses import dataclass, field
from pathlib import Path
from types import SimpleNamespace
from typing import Any
from unittest.mock import patch

from gobby.agents.local_model import LocalModelError
from gobby.ai import codex_endpoint, endpoint_activation
from gobby.ai.endpoint_activation import (
    EndpointActivationError,
    EndpointActivationResult,
    probe_chat_completions_endpoint,
    probe_responses_endpoint,
)
from gobby.config.ai import GenerationEndpointConfig
from gobby.config.app import DaemonConfig

REPO_ROOT = Path(__file__).resolve().parents[2]
FIXTURES = REPO_ROOT / "crates" / "gruntime" / "tests" / "fixtures"
FAKES = FIXTURES / "probe_fakes.py"
OUTPUT = FIXTURES / "endpoint_probe_corpus.json"

# Synthetic: nothing outside the fakes sees it. It matches none of the chain's patterns,
# and no eight characters of it occur in any other text of the corpus, so a suite can look
# for parts of it.
API_KEY = "sk-Q7vX2mK9pL4tR8wZ"
BASE_ENV = {
    "GOBBY_AGENT_API_TOKEN": "synthetic-agent-token",
    "GOBBY_HOOKS_DISABLED": "0",
    "GOBBY_PROBE_INHERITED": "from the base environment",
}
TEXT_OK = "GOBBY_K3_TEXT_OK"
TOOL_OK = "GOBBY_K3_TOOL_OK"
CONTEXT_TOKEN = "GOBBY_K3_CONTEXT_7F3A"
PROCESS_EXIT_SECONDS = 10.0

type Json = dict[str, Any]


@dataclass(frozen=True)
class Case:
    """One scripted chain, with what its name claims about the result."""

    name: str
    endpoint: Json
    codex: Sequence[Json] = ()
    http: Sequence[Json] = ()
    degraded: Sequence[str] = ()
    fails: bool = False
    delays: Sequence[float] = ()
    timeout_seconds: float = 60.0
    codex_installed: bool = True
    library_text: dict[str, str] = field(default_factory=dict)
    # The fake endpoint serves HTTPS with a CA of its own.
    tls: bool = False
    # Environment variables that name a file or directory in the case directory.
    trust: dict[str, str] = field(default_factory=dict)

    def inputs(self) -> Json:
        scenario: Json = {"codex": list(self.codex), "http": list(self.http)}
        if self.tls:
            scenario["tls"] = True
        inputs = {
            "name": self.name,
            "endpoint": self.endpoint,
            "timeout_seconds": self.timeout_seconds,
            "codex_installed": self.codex_installed,
            "scenario": scenario,
        }
        if self.trust:
            inputs["trust"] = self.trust
        return inputs


# --- Codex: the Responses chain ---------------------------------------------------------

THREAD = "thread-1"


def _responses(*, tool_chat: bool = True, **changes: Any) -> Json:
    return {
        "name": "k3_test-2x",
        "protocol": "openai-compatible",
        "wire_api": "responses",
        "api_base": "https://endpoint.invalid/v1",
        "model": "synthetic/k3",
        "api_key": API_KEY,
        "tool_chat": tool_chat,
        **changes,
    }


def _exec(**entry: Any) -> Json:
    return {"mode": "exec", **entry}


def _app_server(*steps: Json, start: Sequence[Json] | None = None) -> Json:
    if start is None:
        start = (
            {"method": "initialize", "result": {"userAgent": "fake-codex"}},
            {"method": "initialized"},
        )
    return {"mode": "app-server", "steps": [*start, *steps]}


def _thread(method: str, provider: str | None = "gobby_endpoint_k3_test-2x") -> Json:
    thread = {"id": THREAD}
    if provider is not None:
        thread["modelProvider"] = provider
    return {"method": f"thread/{method}", "result": {"thread": thread}}


def _event(method: str, *, thread: str = THREAD, turn: str = "turn-1", **params: Any) -> Json:
    return {
        "jsonrpc": "2.0",
        "method": method,
        "params": {"threadId": thread, "turnId": turn, **params},
    }


def _completed(*, turn: str = "turn-1", status: str = "completed", **members: Any) -> Json:
    return {
        "jsonrpc": "2.0",
        "method": "turn/completed",
        "params": {"threadId": THREAD, "turn": {"id": turn, "status": status, **members}},
    }


def _turn(*events: Json | str, turn: str = "turn-1", done: Json | None = None, **step: Any) -> Json:
    return {
        "method": "turn/start",
        "result": {"turn": {"id": turn, "status": "inProgress"}},
        "after": [*events, done or _completed(turn=turn)],
        **step,
    }


def _delta(text: str, **ids: str) -> Json:
    return _event("item/agentMessage/delta", delta=text, **ids)


def _message(content: Any, **ids: str) -> Json:
    return _event("item/completed", item={"type": "agentMessage", "content": content}, **ids)


_TOOL_STARTED = _event("item/started", item={"type": "commandExecution", "id": "item-1"})
_TOOL_COMPLETED = _event("item/completed", item={"type": "commandExecution", "id": "item-1"})
_TOOL_TURN = _turn(_TOOL_STARTED, _TOOL_COMPLETED, _delta(f"{TOOL_OK} "), _delta(CONTEXT_TOKEN))
_CONTEXT_TURN = _turn(_delta(CONTEXT_TOKEN, turn="turn-2"), turn="turn-2")
_RESUME_TURN = _turn(_message([{"type": "text", "text": CONTEXT_TOKEN}]))

CODEX_TEXT = _exec(last_message=f"{TEXT_OK}\n")
CODEX_JSON = _exec(last_message=' {"ok": true}\n')
CODEX_TOOLS = (
    _app_server(_thread("start"), _TOOL_TURN, _CONTEXT_TURN),
    _app_server(_thread("resume"), _RESUME_TURN),
)


def _codex_vision(*events: Json | str) -> Json:
    return _app_server(_thread("start", None), _turn(*events))


CODEX_VISION = _codex_vision(_message("{color}."))
# Both quotes, and an unprintable character at code point 80, where the quoted reply ends.
_LONG_REPLY = f" It's \"{'é' * 73}\N{ZERO WIDTH SPACE}\N{SNOWMAN} and more "


def _codex(
    name: str,
    *,
    tool_chat: bool = True,
    text: Sequence[Json] = (CODEX_TEXT,),
    json_probe: Sequence[Json] = (CODEX_JSON,),
    tools: Sequence[Json] = CODEX_TOOLS,
    vision: Sequence[Json] = (CODEX_VISION,),
    endpoint: Json | None = None,
    **options: Any,
) -> Case:
    """A Responses case: the processes each probe starts, in the chain's order."""
    codex = [*text]
    if not options.get("fails"):
        codex += [*json_probe, *(tools if tool_chat else ()), *vision]
    return Case(
        f"responses_{name}",
        endpoint or _responses(tool_chat=tool_chat),
        codex=codex,
        **options,
    )


def _codex_tools_failure(name: str, *tools: Json, **options: Any) -> Case:
    return _codex(f"tools_{name}", tools=tools, degraded=("tools",), **options)


def _codex_vision_failure(name: str, *vision: Json, **options: Any) -> Case:
    options = {"tool_chat": False, "degraded": ("vision",), **options}
    return _codex(f"vision_{name}", vision=vision, **options)


def _responses_cases() -> Iterator[Case]:
    for tool_chat in (True, False):
        suffix = "tool_chat" if tool_chat else "no_tool_chat"
        yield _codex(f"success_{suffix}", tool_chat=tool_chat)
        yield _codex(
            f"json_not_json_{suffix}",
            tool_chat=tool_chat,
            json_probe=(_exec(last_message="Sure, here it is."),),
            degraded=("json",),
        )
        yield _codex(
            f"vision_unseen_{suffix}",
            tool_chat=tool_chat,
            vision=(_codex_vision(_delta("I cannot see an image.")),),
            degraded=("vision",),
        )
    yield _codex(
        "every_optional_probe_degraded",
        json_probe=(_exec(last_message='["ok"]'),),
        tools=(_app_server(_thread("start"), _turn(_delta(f"{TOOL_OK} {CONTEXT_TOKEN}"))),),
        vision=(_codex_vision(),),
        degraded=("json", "tools", "vision"),
    )
    yield _codex(
        "openrouter_name_and_quoted_model",
        tool_chat=False,
        endpoint=_responses(tool_chat=False, name="openrouter", model='synthetic/"k3" \\ é\x7f'),
    )

    # The text probe is fatal.
    yield _codex(
        "text_unexpected_reply", text=(_exec(last_message="Hello. How can I help?"),), fails=True
    )
    yield _codex(
        "text_authentication_status",
        text=(_exec(exit=1, stderr="unexpected status 401: denied\n"),),
        fails=True,
    )
    yield _codex(
        "text_other_status",
        text=(_exec(exit=1, stderr="unexpected status 400: unknown model\n"),),
        fails=True,
    )
    yield _codex(
        "codex_exit_failure",
        text=(_exec(exit=3, stdout="ignored\n", stderr="  configuration is invalid \n"),),
        fails=True,
    )
    yield _codex(
        "codex_exit_failure_on_stdout",
        text=(_exec(exit=2, stdout="usage: codex\n", stderr=" \n"),),
        fails=True,
    )
    yield _codex("codex_missing", text=(), fails=True, codex_installed=False)
    for name, key in (("missing", None), ("empty", ""), ("unresolved", "$secret:probe_key")):
        yield _codex(f"key_{name}", text=(), fails=True, endpoint=_responses(api_key=key))
    yield _codex(
        "key_redacted_in_fatal_error",
        text=(_exec(exit=1, stderr=f"rejected {API_KEY}, then {API_KEY} again"),),
        fails=True,
    )
    yield _codex(
        "key_redacted_in_diagnostics",
        json_probe=(_exec(exit=1, stderr=f"rejected {API_KEY}"),),
        tools=(
            _app_server(
                {"method": "thread/start", "error": {"code": -32000, "message": f"bad {API_KEY}"}}
            ),
        ),
        vision=(_codex_vision(_delta(f"The key is {API_KEY}")),),
        degraded=("json", "tools", "vision"),
    )

    # Retries.
    yield _codex(
        "text_429_retried_after_2",
        tool_chat=False,
        text=(_exec(exit=1, stderr="429 slow down; Retry-After: 2"), CODEX_TEXT),
        delays=(2.0,),
    )
    yield _codex(
        "text_429_delay_capped",
        tool_chat=False,
        text=(_exec(exit=1, stderr="429 slow down; retry-after = 120.5"), CODEX_TEXT),
        delays=(60.0,),
    )
    yield _codex(
        "text_503_retried_after_default",
        tool_chat=False,
        text=(_exec(exit=1, stderr="status 503"), CODEX_TEXT),
        delays=(1.0,),
    )
    yield _codex(
        "text_503_exhausts_attempts",
        text=tuple(_exec(exit=1, stderr=f"status 503, attempt {number}") for number in (1, 2, 3)),
        fails=True,
        delays=(1.0, 1.0),
    )
    yield _codex(
        "number_inside_a_word_is_not_transient",
        text=(_exec(exit=1, stderr="error x503 and 5031"),),
        fails=True,
    )
    yield _codex(
        "tools_503_retries_the_whole_probe",
        tools=(
            CODEX_TOOLS[0],
            _app_server(
                {"method": "thread/resume", "error": {"code": 503, "message": "overloaded"}}
            ),
            *CODEX_TOOLS,
        ),
        delays=(1.0,),
    )

    # The app-server client.
    yield _codex_tools_failure(
        "app_server_rpc_error",
        _app_server(
            {"method": "thread/start", "error": {"code": -32602, "message": "unknown sandbox"}}
        ),
    )
    yield _codex_tools_failure(
        "app_server_initialize_error",
        _app_server(
            start=(
                {
                    "method": "initialize",
                    "stderr": f"  cannot use {API_KEY}\n",
                    # Python reads stderr as it arrives, then waits 0.1 s for the rest.
                    "delay": 0.3,
                    "error": {"code": -32000, "message": f"refused {API_KEY}"},
                },
            )
        ),
    )
    yield _codex_tools_failure(
        "app_server_initialize_error_long_stderr",
        _app_server(
            start=(
                {
                    "method": "initialize",
                    "stderr": f"dropped {'é' * 299}z",
                    "delay": 0.3,
                    "error": {"code": -32000, "message": "refused"},
                },
            )
        ),
    )
    yield _codex_tools_failure(
        "app_server_exits_at_initialize",
        _app_server(start=({"method": "initialize", "stderr": "no configuration", "exit": 1},)),
    )
    yield _codex_tools_failure(
        "app_server_exits_before_turn_starts",
        _app_server(_thread("start"), {"method": "turn/start", "exit": 1}),
    )
    yield _codex_tools_failure(
        "turn_failed",
        _app_server(
            _thread("start"), _turn(done=_completed(status="failed", error="model not found"))
        ),
    )
    yield _codex_tools_failure(
        "turn_failed_with_error_object",
        _app_server(
            _thread("start"),
            # Written as it stands, so the members keep this order.
            _turn(
                '{"jsonrpc":"2.0","method":"turn/failed","params":{"threadId":"thread-1",'
                '"turnId":"turn-1","turn":{"id":"turn-1","error":{"message":"it\'s gone",'
                '"codexErrorInfo":null,"retryable":false,"final":true,"details":["é",1.5,-2,{}]}}}}',
            ),
        ),
    )
    yield _codex_tools_failure(
        "turn_failed_with_status_only",
        _app_server(_thread("start"), _turn(done=_completed(status="Failed"))),
    )
    yield _codex_tools_failure(
        "thread_closed_during_turn",
        _app_server(
            _thread("start"),
            _turn(
                done={
                    "jsonrpc": "2.0",
                    "method": "thread/closed",
                    "params": {"thread": {"id": THREAD}},
                }
            ),
        ),
    )
    yield _codex_tools_failure(
        "wrong_provider_at_start", _app_server(_thread("start", "it's another"))
    )
    yield _codex_tools_failure("no_provider_at_start", _app_server(_thread("start", None)))
    yield _codex_tools_failure(
        "wrong_provider_at_resume", CODEX_TOOLS[0], _app_server(_thread("resume", "openai"))
    )
    yield _codex_tools_failure(
        "call_not_completed",
        _app_server(_thread("start"), _turn(_TOOL_STARTED, _delta(f"{TOOL_OK} {CONTEXT_TOKEN}"))),
    )
    yield _codex_tools_failure(
        "call_output_missing",
        _app_server(_thread("start"), _turn(_TOOL_STARTED, _TOOL_COMPLETED, _delta(CONTEXT_TOKEN))),
    )
    yield _codex_tools_failure(
        "second_turn_forgets",
        _app_server(
            _thread("start"),
            _TOOL_TURN,
            _turn(_delta("What token?", turn="turn-2"), turn="turn-2"),
        ),
    )
    yield _codex_tools_failure(
        "resumed_thread_forgets",
        CODEX_TOOLS[0],
        _app_server(_thread("resume"), _turn(_delta("What token?"))),
    )
    yield _codex(
        "server_request_refused",
        tools=(
            _app_server(
                _thread("start"),
                {
                    **_TOOL_TURN,
                    "requests": [
                        {
                            "id": 1,
                            "method": "item/commandExecution/requestApproval",
                            "params": {"threadId": THREAD},
                        },
                        {"id": "request-b", "method": "currentTime/read"},
                    ],
                },
                _CONTEXT_TURN,
            ),
            CODEX_TOOLS[1],
        ),
    )
    yield _codex(
        "unrelated_lines_ignored",
        tools=(
            _app_server(
                _thread("start"),
                _turn(
                    "this line is not JSON",
                    _event("thread/tokenUsage/updated", tokenUsage={}),
                    {
                        "jsonrpc": "2.0",
                        "method": "turn/started",
                        "params": {"threadId": THREAD, "turn": {"id": "turn-1"}},
                    },
                    _event("item/started", item={"type": "agentMessage", "content": "not yet "}),
                    _TOOL_STARTED,
                    _TOOL_COMPLETED,
                    _completed(turn="turn-0", status="failed"),
                    _event("item/completed", item={"type": "reasoning", "content": []}),
                    _message(f"{TOOL_OK} in the completed message"),
                ),
                # Text for another thread or turn is not this turn's answer.
                _turn(
                    _delta("wrong thread", thread="thread-9", turn="turn-2"),
                    _delta("wrong turn", turn="turn-9"),
                    _delta("GOBBY_K3_CONTEXT", turn="turn-2"),
                    _delta("_7F3A", turn="turn-2"),
                    turn="turn-2",
                ),
            ),
            _app_server(
                _thread("resume"),
                # Events may come before the answer to turn/start.
                _turn(
                    before=[
                        _event(
                            "item/completed",
                            item={
                                "type": "agentMessage",
                                "content": [{"delta": "GOBBY_K3_"}, {"text": "CONTEXT_7F3A"}, "x"],
                            },
                        )
                    ],
                ),
            ),
        ),
    )

    # Vision replies.
    yield _codex_vision_failure(
        "names_two_colors", _codex_vision(_delta("{color} or {other_color}"))
    )
    yield _codex_vision_failure("names_the_wrong_color", _codex_vision(_delta("{other_color}")))
    yield _codex_vision_failure("has_no_text", _codex_vision(_message(" \n")))
    yield _codex_vision_failure("long_reply_is_cut", _codex_vision(_delta(_LONG_REPLY)))
    yield _codex(
        "vision_reply_in_a_sentence",
        tool_chat=False,
        vision=(_codex_vision(_delta("The square is **{color}**, not redish or Greenland.")),),
    )

    # The chain's deadline, which leaves room for a fake to start on a busy machine. The
    # delay outlasts the wait for the fakes' exit, so only a kill of the group ends both.
    yield _codex(
        "timeout_during_codex_exec",
        text=(_exec(delay=60, descendant=True, last_message=TEXT_OK),),
        fails=True,
        timeout_seconds=3.0,
    )
    # A process that takes a second to exit after SIGTERM is gone before the chain answers.
    yield _codex(
        "timeout_during_codex_exec_slow_to_stop",
        text=(_exec(delay=60, last_message=TEXT_OK, term_delay=1.0),),
        fails=True,
        timeout_seconds=3.0,
    )
    yield Case(
        "responses_timeout_during_turn_slow_to_stop",
        _responses(tool_chat=False),
        codex=(
            CODEX_TEXT,
            CODEX_JSON,
            {
                **_app_server(
                    _thread("start"),
                    {**_turn(), "after": []},
                    {"method": "turn/interrupt", "result": {}},
                ),
                "term_delay": 1.0,
            },
        ),
        fails=True,
        timeout_seconds=5.0,
    )
    yield Case(
        "responses_timeout_during_turn",
        _responses(tool_chat=False),
        codex=(
            CODEX_TEXT,
            CODEX_JSON,
            _app_server(
                _thread("start"),
                {**_turn(), "after": []},
                {"method": "turn/interrupt", "result": {}},
            ),
        ),
        fails=True,
        timeout_seconds=5.0,
    )
    yield Case(
        "responses_timeout_after_app_server_exits_during_turn",
        _responses(tool_chat=False),
        codex=(
            CODEX_TEXT,
            CODEX_JSON,
            _app_server(_thread("start"), {**_turn(), "after": [], "exit_after": 1}),
        ),
        fails=True,
        timeout_seconds=5.0,
    )


# --- HTTP: the chat-completions chain -----------------------------------------------------

MODEL = "synthetic-chat"
_CHAT_BASES = {
    "openai-compatible": "http://127.0.0.1:{port}/v1",
    "vllm": "http://127.0.0.1:{port}/v1",
    "lmstudio": "http://127.0.0.1:{port}/v1",
    "ollama": "http://127.0.0.1:{port}",
}
_SDK_PREFIX = "Error code: 400 - "
_FATAL_PREFIX = "Chat-completions endpoint activation failed: "
_NOT_JSON_PREFIX = "Failed to parse local LLM response as JSON: "


def _chat_endpoint(protocol: str, *, tool_chat: bool = True, **changes: Any) -> Json:
    return {
        "name": "chat-test",
        "protocol": protocol,
        "wire_api": "chat-completions",
        "api_base": _CHAT_BASES[protocol],
        "model": MODEL,
        "api_key": API_KEY,
        "tool_chat": tool_chat,
        **changes,
    }


def _completion(**message: Any) -> Json:
    choice = {"index": 0, "finish_reason": "stop", "message": {"role": "assistant", **message}}
    return {
        "json": {
            "id": "completion-1",
            "object": "chat.completion",
            "created": 0,
            "model": MODEL,
            "choices": [choice],
        }
    }


def _reply(protocol: str, text: str | None) -> Json:
    if protocol == "lmstudio":
        output = [
            {"type": "reasoning", "content": "blue green red"},
            {"type": "message", "content": text},
        ]
        return {"json": {"output": output, "stats": {"input_tokens": 1}}}
    if protocol == "ollama":
        return {"json": {"message": {"role": "assistant", "content": text}, "done": True}}
    return _completion(content=text)


def _refusal(status: int, message: str = "denied") -> Json:
    return {"status": status, "json": {"error": {"message": message}}}


TOOL_CALL = _completion(
    content=None,
    tool_calls=[
        {
            "id": "call-1",
            "type": "function",
            "function": {"name": "gobby_probe_tool", "arguments": "{}"},
        }
    ],
)


def _catalog(*models: str) -> Json:
    return {"json": {"object": "list", "data": [{"id": model} for model in models]}}


def _chat(
    protocol: str,
    name: str,
    *,
    tool_chat: bool = True,
    catalog: Sequence[Json] | None = None,
    text: Sequence[Json] | None = None,
    json_probe: Sequence[Json] | None = None,
    tools: Sequence[Json] = (TOOL_CALL,),
    vision: Sequence[Json] | None = None,
    degraded: Sequence[str] = (),
    endpoint: Json | None = None,
    **options: Any,
) -> Case:
    """A chat-completions case: the answers each probe gets, in the chain's order."""
    if catalog is None:
        catalog = (_catalog(MODEL),) if protocol == "vllm" else ()
    http = [*catalog, *((_reply(protocol, f"{TEXT_OK}."),) if text is None else text)]
    if not options.get("fails"):
        http += (_reply(protocol, '{"ok": true}'),) if json_probe is None else json_probe
        if tool_chat and protocol in ("openai-compatible", "vllm"):
            http += tools
        elif tool_chat:
            # Their adapters have no client to probe tools with.
            degraded = [
                probe
                for probe in ("json", "tools", "vision")
                if probe in degraded or probe == "tools"
            ]
        http += (_reply(protocol, "{color}"),) if vision is None else vision
    return Case(
        f"{protocol}_{name}",
        endpoint or _chat_endpoint(protocol, tool_chat=tool_chat),
        http=http,
        degraded=degraded,
        **options,
    )


def _each_protocol_cases() -> Iterator[Case]:
    for protocol in _CHAT_BASES:
        # The SDK renders a JSON error body as a Python repr; httpx names only the status.
        sdk = protocol in ("openai-compatible", "vllm")
        for tool_chat in (True, False):
            suffix = "tool_chat" if tool_chat else "no_tool_chat"
            yield _chat(protocol, f"success_{suffix}", tool_chat=tool_chat)
            yield _chat(
                protocol,
                f"json_not_json_{suffix}",
                tool_chat=tool_chat,
                json_probe=(_reply(protocol, "Sure, here it is."),),
                degraded=("json",),
                library_text={"json": _NOT_JSON_PREFIX},
            )
            yield _chat(
                protocol,
                f"vision_refused_{suffix}",
                tool_chat=tool_chat,
                vision=(_refusal(400, "this model takes no images"),),
                degraded=("vision",),
                library_text={"vision": _SDK_PREFIX} if sdk else {},
            )
        yield _chat(
            protocol,
            "json_non_object",
            tool_chat=False,
            json_probe=(_reply(protocol, '["ok"]'),),
            degraded=("json",),
        )
        yield _chat(
            protocol,
            "json_empty_reply",
            tool_chat=False,
            json_probe=(_reply(protocol, ""),),
            degraded=("json",),
        )
        yield _chat(
            protocol,
            "vision_has_no_text",
            tool_chat=False,
            vision=(_reply(protocol, " "),),
            degraded=("vision",),
        )
        yield _chat(protocol, "text_authentication_status", text=(_refusal(401),), fails=True)
        yield _chat(
            protocol,
            "text_other_status",
            text=(_refusal(400, "unknown model"),),
            fails=True,
            library_text={"error": f"{_FATAL_PREFIX}{_SDK_PREFIX}"} if sdk else {},
        )
        yield _chat(protocol, "keyless", endpoint=_chat_endpoint(protocol, api_key=None))
        proxied = _CHAT_BASES[protocol].replace("127.0.0.1:{port}", "endpoint.invalid")
        yield _chat(
            protocol,
            "environment_proxy",
            endpoint=_chat_endpoint(protocol, api_base=proxied),
        )
    for protocol in ("openai-compatible", "vllm"):
        yield _chat(
            protocol,
            "tools_no_call",
            tools=(_completion(content="I would call it."),),
            degraded=("tools",),
        )
        yield _chat(
            protocol,
            "tools_refused",
            tools=(_refusal(400, "tool choice is not enabled"),),
            degraded=("tools",),
            library_text={"tools": _SDK_PREFIX},
        )


def _openai_cases() -> Iterator[Case]:
    protocol = "openai-compatible"

    def case(name: str, **options: Any) -> Case:
        return _chat(protocol, name, tool_chat=False, **options)

    yield case(
        "base_with_trailing_slash",
        endpoint=_chat_endpoint(
            protocol, tool_chat=False, api_base="http://127.0.0.1:{port}/proxy/v1/"
        ),
    )
    yield case(
        "fenced_json_accepted", json_probe=(_reply(protocol, ' ```json\n{"ok": true}\n```\n'),)
    )
    yield case("text_unexpected_reply", text=(_reply(protocol, "Hello."),), fails=True)
    yield case("text_blank_reply", text=(_reply(protocol, None),), fails=True)
    yield case(
        "text_connection_dropped",
        text=({"drop": True},),
        fails=True,
        library_text={"error": _FATAL_PREFIX},
    )
    # A body that is not JSON is the SDK's whole message, without the status.
    yield case("text_401_with_text_body", text=({"status": 401, "text": " denied \n"},), fails=True)
    yield case(
        "text_503_with_text_body_not_retried",
        text=({"status": 503, "text": "overloaded"},),
        fails=True,
    )
    yield case(
        "key_redacted_in_fatal_error",
        text=({"status": 400, "text": f"rejected {API_KEY}, then {API_KEY}"},),
        fails=True,
    )
    yield _chat(
        protocol,
        "key_redacted_in_diagnostics",
        json_probe=({"status": 400, "text": f"json rejected {API_KEY}"},),
        tools=({"status": 400, "text": f"tools rejected {API_KEY}"},),
        vision=({"status": 400, "text": f"vision rejected {API_KEY}"},),
        degraded=("json", "tools", "vision"),
    )
    yield case(
        "text_429_retried_after_2",
        text=(_refusal(429, "slow down, retry-after: 2"), _reply(protocol, TEXT_OK)),
        delays=(2.0,),
    )
    yield case(
        "text_429_ignores_retry_after_header",
        text=(
            {**_refusal(429, "slow down"), "headers": {"Retry-After": "2"}},
            _reply(protocol, TEXT_OK),
        ),
        delays=(1.0,),
    )
    yield case(
        "text_503_retried_after_default",
        text=(_refusal(503, "overloaded"), _reply(protocol, TEXT_OK)),
        delays=(1.0,),
    )
    # Without a body the SDK's message is the status alone.
    yield case(
        "text_503_exhausts_attempts",
        text=({"status": 503},) * 3,
        fails=True,
        delays=(1.0, 1.0),
    )
    yield _chat(
        protocol,
        "optional_probes_exhaust_attempts",
        json_probe=({"status": 500},) * 3,
        tools=({"status": 502},) * 3,
        vision=({"status": 503},) * 3,
        degraded=("json", "tools", "vision"),
        delays=(1.0,) * 6,
    )
    yield case(
        "redirect_followed",
        text=(
            {"status": 307, "headers": {"Location": "/moved/chat/completions"}},
            _reply(protocol, TEXT_OK),
        ),
    )
    yield case(
        "vision_names_two_colors",
        vision=(_reply(protocol, "{color}, {other_color}"),),
        degraded=("vision",),
    )
    yield case(
        "vision_names_the_wrong_color",
        vision=(_reply(protocol, "{other_color}"),),
        degraded=("vision",),
    )
    yield case(
        "timeout_during_text",
        text=({"delay": 60, **_reply(protocol, TEXT_OK)},),
        fails=True,
        timeout_seconds=3.0,
    )


def _local_cases() -> Iterator[Case]:
    for protocol, member in (("lmstudio", "content"), ("ollama", "response")):
        yield _chat(
            protocol,
            "text_body_not_an_object",
            text=({"json": [TEXT_OK]},),
            fails=True,
        )
        yield _chat(
            protocol,
            "text_in_top_level_member",
            tool_chat=False,
            text=({"json": {member: TEXT_OK}},),
        )
        yield _chat(
            protocol,
            "text_redirect_not_followed",
            text=({"status": 307, "headers": {"Location": "/moved"}},),
            fails=True,
        )
        yield _chat(
            protocol,
            "text_429_ignores_body_and_header",
            tool_chat=False,
            text=(
                {**_refusal(429, "retry-after: 2"), "headers": {"Retry-After": "2"}},
                _reply(protocol, TEXT_OK),
            ),
            delays=(1.0,),
        )
        yield _chat(
            protocol,
            "text_503_exhausts_attempts",
            text=(_refusal(503),) * 3,
            fails=True,
            delays=(1.0, 1.0),
        )


def _vllm_cases() -> Iterator[Case]:
    protocol = "vllm"

    def served(name: str, model: str, catalog: Json, **options: Any) -> Case:
        base = options.pop("api_base", _CHAT_BASES[protocol])
        return _chat(
            protocol,
            name,
            tool_chat=False,
            catalog=(catalog,),
            endpoint=_chat_endpoint(protocol, tool_chat=False, model=model, api_base=base),
            **options,
        )

    def refused(name: str, model: str, catalog: Json, **options: Any) -> Case:
        return served(name, model, catalog, text=(), fails=True, **options)

    yield served("auto_one_served", "auto", _catalog("served-a"))
    yield refused("auto_none_served", "auto", _catalog())
    yield refused("auto_two_served", "auto", _catalog("served-a", "served-b"))
    yield refused("model_not_served", "it's absent", _catalog("served-a", "served-b"))
    yield refused("model_not_served_by_an_unreadable_catalog", "served-a", {"json": ["served-a"]})
    yield served(
        "catalog_under_models_with_other_keys",
        " served-b ",
        {
            "json": {
                "data": None,
                "models": [
                    "served-x",
                    {"id": " ", "model": "served-a"},
                    {"name": " served-b "},
                    {"id": "served-b"},
                ],
            }
        },
    )
    yield served(
        "base_without_version",
        MODEL,
        _catalog(MODEL),
        api_base="http://127.0.0.1:{port}/proxy/",
    )
    yield refused("catalog_authentication_status", MODEL, _refusal(401))
    yield refused("catalog_status_not_retried", MODEL, _refusal(503))
    yield refused(
        "catalog_redirect_not_followed",
        MODEL,
        {"status": 307, "headers": {"Location": "/v1/models/"}},
    )
    yield refused("catalog_not_json", MODEL, {"text": "<html>not a catalog</html>"})
    yield refused(
        "catalog_connection_dropped",
        MODEL,
        {"drop": True},
        library_text={
            "error": "Cannot connect to local vllm endpoint at http://127.0.0.1:{port}/v1: "
        },
    )
    # The catalog's own 10 seconds, which neither client can shorten.
    yield refused("catalog_timeout", MODEL, {"delay": 30, **_catalog(MODEL)})


def _tls_cases() -> Iterator[Case]:
    """HTTPS endpoints whose CA only the roots that the environment names hold."""
    for protocol, base in _CHAT_BASES.items():
        endpoint = _chat_endpoint(
            protocol, tool_chat=False, api_base=base.replace("http://", "https://")
        )
        options: Json = {"tool_chat": False, "endpoint": endpoint, "tls": True}
        unreachable = (
            f"Cannot connect to local vllm endpoint at {endpoint['api_base']}: "
            if protocol == "vllm"
            else _FATAL_PREFIX
        )
        refused: Json = {
            "catalog": (),
            "text": (),
            "fails": True,
            "library_text": {"error": unreachable},
        }
        yield _chat(
            protocol, "tls_ca_in_ssl_cert_file", trust={"SSL_CERT_FILE": "ca.pem"}, **options
        )
        yield _chat(protocol, "tls_ca_not_configured", **refused, **options)
        # Python's default context is strict, so OpenSSL wants an issuer to be a CA with
        # critical basic constraints and a key usage that signs certificates. Certificates
        # with the CA's subject and key that miss one of these are recorded as Python
        # answers them.
        not_ca = (
            ("tls_non_ca_issuer", "not_ca"),
            ("tls_unconstrained_issuer", "no_constraints"),
            ("tls_noncritical_constraints_issuer", "constraints_not_critical"),
            ("tls_issuer_without_key_usage", "no_key_usage"),
            ("tls_issuer_without_cert_sign", "no_cert_sign"),
        )
        for name, certificate in not_ca:
            yield _chat(
                protocol,
                f"{name}_in_ssl_cert_file",
                trust={"SSL_CERT_FILE": f"{certificate}.pem"},
                **refused,
                **options,
            )
        if protocol in ("openai-compatible", "ollama"):
            for name, certificate in not_ca:
                yield _chat(
                    protocol,
                    f"{name}_in_ssl_cert_dir",
                    trust={"SSL_CERT_DIR": certificate},
                    **refused,
                    **options,
                )
            yield _chat(
                protocol, "tls_ca_in_ssl_cert_dir", trust={"SSL_CERT_DIR": "certs"}, **options
            )
            yield _chat(
                protocol,
                "tls_ca_in_ssl_cert_dir_under_other_name",
                trust={"SSL_CERT_DIR": "unhashed"},
                **refused,
                **options,
            )
            # OpenSSL's directory lookup (crypto/x509/by_dir.c): each directory of the
            # colon-separated list in turn, files named by the subject hash only, and for each
            # directory the indexes .0, .1, ... up to the first missing or unloadable file.
            # Whether an unloadable .0 hides a CA at .1 depends on the OpenSSL version, so
            # crates/gruntime/tests/endpoint_probe.rs covers that directory (bad_first) alone.
            directories: tuple[tuple[str, str, bool], ...] = (
                ("tls_ca_in_ssl_cert_dir_under_wrong_hash", "misnamed", False),
                ("tls_ca_in_second_ssl_cert_dir", "empty:certs", True),
                ("tls_ca_beside_malformed_hash_file", "mixed", True),
                ("tls_ca_at_second_index_only", "second_index", False),
            )
            for name, directory, trusted in directories:
                yield _chat(
                    protocol,
                    name,
                    trust={"SSL_CERT_DIR": directory},
                    **({} if trusted else refused),
                    **options,
                )


CASES: tuple[Case, ...] = (
    *_responses_cases(),
    *_each_protocol_cases(),
    *_openai_cases(),
    *_local_cases(),
    *_vllm_cases(),
    *_tls_cases(),
)

G_FORMAT_VALUES: tuple[float, ...] = (
    *(0.0, -0.0, 0.08, 0.1, 0.5, 1.0, 1.5, 2.5, 3.0, 10.0, 30.0, 60.0, 120.0, 1200.0),
    *(-1.5, -1200.0, 0.30000000000000004, 1 / 3, 2 / 3, 123.456, 1234.5678, 99999.95),
    # Six significant digits, rounded half to even on the exact binary value.
    *(123456.0, 123456.5, 123457.5, 999999.0, 999999.4, 999999.5, 1234567.0, 0.1234565),
    # Fixed notation holds for decimal exponents -4 to 5, taken after rounding.
    *(100000.0, 1000000.0, 1e7, 12345678.9, 0.0001, 0.00012345678, 0.00001, 0.0000999999),
    *(0.00009999995, 0.0000123, 1e15, 1e16, 1e22, 1e23, 1.5e99, 1e100, 1.7976931348623157e308),
    *(1e-5, 1e-10, 2.5e-99, 1e-100, 2.2250738585072014e-308, 5e-324),
)


# --- Running a case -----------------------------------------------------------------------


def _write_shim(directory: Path, case_dir: Path) -> None:
    command = shlex.join([sys.executable, "-I", "-S", str(FAKES), "codex", str(case_dir)])
    shim = directory / "codex"
    shim.write_text(f'#!/bin/sh\nexec {command} "$@"\n', encoding="utf-8")
    shim.chmod(0o755)


def _environment(case: Case, case_dir: Path) -> dict[str, str]:
    """Return the process environment of a case: the shim is the only ``codex`` it can find.

    An earlier ``PATH`` entry holds a ``codex`` that is not executable, which is skipped.
    """
    for name in ("home", "user", "bin", "decoy"):
        (case_dir / name).mkdir()
    (case_dir / "decoy" / "codex").write_text("not a program\n", encoding="utf-8")
    if case.codex_installed:
        _write_shim(case_dir / "bin", case_dir)
    return {
        **{
            name: os.pathsep.join(str(case_dir / part) for part in paths.split(os.pathsep))
            for name, paths in case.trust.items()
        },
        **BASE_ENV,
        "PATH": f"{case_dir / 'decoy'}{os.pathsep}{case_dir / 'bin'}",
        "HOME": str(case_dir / "user"),
        "GOBBY_HOME": str(case_dir / "home"),
        "GOBBY_TEST_PROTECT": "1",
        # httpx reads the machine's proxy settings unless the environment names some.
        "NO_PROXY": "127.0.0.1",
    }


@contextmanager
def _fake_endpoint(case_dir: Path) -> Iterator[int]:
    """Run the fake HTTP endpoint and yield its port."""
    server = subprocess.Popen(
        [sys.executable, "-I", "-S", str(FAKES), "serve", str(case_dir)],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        port = case_dir / "port"
        deadline = time.monotonic() + 30
        while not port.exists():
            if server.poll() is not None or time.monotonic() > deadline:
                raise AssertionError("the fake endpoint did not start")
            time.sleep(0.01)
        yield int(port.read_text(encoding="utf-8"))
    finally:
        server.kill()
        server.wait()


def _lines(path: Path) -> list[str]:
    return path.read_text(encoding="utf-8").splitlines() if path.exists() else []


def _is_running(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    return True


def _end_fakes(case_dir: Path) -> Json:
    """Wait for every fake process to exit and be reaped, and kill the ones left running."""
    running = [int(line) for line in _lines(case_dir / "pids")]
    started = len(running)
    deadline = time.monotonic() + PROCESS_EXIT_SECONDS
    while running := [pid for pid in running if _is_running(pid)]:
        if time.monotonic() > deadline:
            for pid in running:
                os.kill(pid, signal.SIGKILL)
            break
        time.sleep(0.02)
    return {"started": started, "left running": len(running)}


def _scripted_processes(case: Case) -> Json:
    """Return what ``_end_fakes`` finds when the client starts and ends what the case scripts."""
    servers = 0 if case.endpoint["wire_api"] == "responses" else 1
    descendants = sum("descendant" in entry for entry in case.codex)
    return {"started": servers + len(case.codex) + descendants, "left running": 0}


async def _run_chain(
    case: Case, port: int | None, home: Path
) -> tuple[EndpointActivationResult | Exception, list[float]]:
    delays: list[float] = []

    async def record_sleep(delay: float) -> None:
        delays.append(delay)
        await asyncio.sleep(0)

    values = dict(case.endpoint)
    name = values.pop("name")
    values["api_base"] = values["api_base"].replace("{port}", str(port))
    endpoint = GenerationEndpointConfig.model_validate(values)
    config = DaemonConfig.model_validate(
        {
            "ai": {
                "generation": {
                    "timeout_seconds": case.timeout_seconds,
                    "endpoints": {name: values},
                }
            }
        }
    )
    # The chain imports the SDK at its first request, which would count against a deadline.
    importlib.import_module("openai")
    responses = endpoint.wire_api == "responses"
    probe = probe_responses_endpoint if responses else probe_chat_completions_endpoint
    clock = SimpleNamespace(sleep=record_sleep, timeout=asyncio.timeout)
    with (
        patch.object(endpoint_activation, "asyncio", clock),
        patch.object(codex_endpoint, "get_gobby_home", return_value=home),
    ):
        try:
            return await probe(name, endpoint, config), delays
        except (EndpointActivationError, LocalModelError, ValueError) as exc:
            return exc, delays


def _recorded_text(case: Case, key: str, text: str, port: int | None, colors: list[str]) -> Any:
    """Return an outcome's text with the port and the probe image's colours named."""
    if API_KEY in text:
        raise AssertionError(f"{case.name}: {key} text shows the API key")
    if port is not None:
        text = text.replace(f"127.0.0.1:{port}", "127.0.0.1:{port}")
    if colors:
        other = {"red": "green", "green": "blue", "blue": "red"}[colors[-1]]
        text = re.sub(rf"\b{colors[-1]}\b", "{color}", text)
        text = re.sub(rf"\b{other}\b", "{other_color}", text)
    prefix = case.library_text.get(key)
    if prefix is None:
        return text
    if not text.startswith(prefix):
        raise AssertionError(f"{case.name}: {key} text {text!r} does not start with {prefix!r}")
    return {"prefix": prefix}


def _check(case: Case, expected: Json, processes: Json) -> None:
    """Refuse a run that did something else than the case's name and script claim."""
    outcome = expected["outcome"]
    failed = "error" in outcome
    degraded = [] if failed else [probe for probe, _text in outcome["diagnostics"]]
    claims: dict[str, tuple[Any, Any]] = {
        "fails": (failed, case.fails),
        "degraded": (degraded, list(case.degraded)),
        "delays": (expected["delays"], list(case.delays)),
        "processes": (processes, _scripted_processes(case)),
        "library texts": (
            json.dumps(outcome).count('{"prefix": '),
            len(case.library_text),
        ),
        "unscripted": ([entry for entry in expected["log"] if "unscripted" in entry], []),
    }
    steps = [step for entry in case.codex for step in entry.get("steps", ())]
    for kind, scripted in (
        ("codex", len(case.codex)),
        ("http", len(case.http)),
        ("rpc", len(steps) + sum(len(step.get("requests", ())) for step in steps)),
    ):
        claims[kind] = (sum(kind in entry for entry in expected["log"]), scripted)
    for claim, (actual, wanted) in claims.items():
        if actual != wanted:
            raise AssertionError(
                f"{case.name}: {claim} is {actual!r}, not {wanted!r}: "
                f"{json.dumps(outcome)} after {len(expected['log'])} log entries"
            )


def _outcome(
    case: Case, result: EndpointActivationResult | Exception, port: int | None, colors: list[str]
) -> Json:
    if isinstance(result, Exception):
        return {"error": _recorded_text(case, "error", str(result), port, colors)}
    return {
        "probed_model": result.endpoint.probed_model,
        "input_modalities": result.endpoint.input_modalities,
        "probed_json": result.endpoint.probed_json,
        "probed_tools": result.endpoint.probed_tools,
        "diagnostics": [
            [probe, _recorded_text(case, probe, text, port, colors)]
            for probe, text in result.diagnostics.items()
        ],
    }


async def record_case(case: Case, case_dir: Path) -> Json:
    """Run Python's probe chain for ``case`` in the empty ``case_dir`` and return its row."""
    environment = _environment(case, case_dir)
    scenario = case.inputs()["scenario"]
    # Sorted as in the corpus, so the native suite's fakes answer with the same key order.
    script = json.dumps(scenario, sort_keys=True)
    (case_dir / "scenario.json").write_text(script, encoding="utf-8")
    port: int | None = None
    try:
        with patch.dict(os.environ, environment, clear=True):
            if case.endpoint["wire_api"] == "responses":
                result, delays = await _run_chain(case, port, case_dir / "home")
            else:
                with _fake_endpoint(case_dir) as port:
                    os.environ["HTTP_PROXY"] = f"http://127.0.0.1:{port}"
                    result, delays = await _run_chain(case, port, case_dir / "home")
        # A chain that ran into its deadline answers after its processes have ended.
        if isinstance(result, EndpointActivationError) and "timed out after" in str(result):
            alive = [pid for pid in _lines(case_dir / "codex-pids") if _is_running(int(pid))]
            if alive:
                raise AssertionError(f"{case.name}: codex {alive} outlived the chain's deadline")
    finally:
        processes = _end_fakes(case_dir)
    expected = {
        "outcome": _outcome(case, result, port, _lines(case_dir / "colors")),
        "log": [json.loads(line) for line in _lines(case_dir / "log.jsonl")],
        "delays": delays,
    }
    _check(case, expected, processes)
    return {**case.inputs(), "expected": expected}


def g_format_vectors() -> list[Json]:
    return [{"value": value, "text": format(value, "g")} for value in G_FORMAT_VALUES]


def build_document() -> Json:
    """Run every case and return the corpus."""
    rows = []
    entries: list[Json] = []
    for case in CASES:
        with tempfile.TemporaryDirectory(prefix="gobby-probe-corpus-") as directory:
            row = asyncio.run(record_case(case, Path(directory).resolve()))
        log = row["expected"]["log"]
        for entry in log:
            if entry not in entries:
                entries.append(entry)
        row["expected"]["log"] = [entries.index(entry) for entry in log]
        rows.append(row)
    return {
        "base_env": BASE_ENV,
        "cases": rows,
        "g_format": g_format_vectors(),
        "log_entries": entries,
    }


def expected_log(document: Json, row: Json) -> list[Json]:
    """Return the fakes' log that ``row`` of a corpus document expects."""
    return [document["log_entries"][index] for index in row["expected"]["log"]]


def render(document: Json) -> str:
    """Serialize the document deterministically."""
    return json.dumps(document, ensure_ascii=True, indent=1, sort_keys=True) + "\n"


def main() -> None:
    OUTPUT.write_text(render(build_document()), encoding="utf-8")


if __name__ == "__main__":
    main()
