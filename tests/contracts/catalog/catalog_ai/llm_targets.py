"""In-process targets for AI effects that the daemon case cannot collect."""

from __future__ import annotations

import json
import os
import tempfile
from collections.abc import Sequence
from datetime import UTC, datetime, timedelta
from pathlib import Path
from typing import Any
from unittest.mock import patch

import httpx

from gobby.ai import (
    _tool_chat_adapters,
    _tool_chat_tools,
    decisions,
    decisions_wire,
    embedding_switch_service,
)
from gobby.ai._tool_chat_contracts import ToolLoopLimits, ToolPolicy
from gobby.ai._tool_chat_mcp_server import ToolLoopController, ToolRuntimeMCPServer
from gobby.config.ai import DecisionsConfig
from gobby.servers.routes import llm


def vision_startup_sweep() -> dict[str, bool]:
    """Record the synchronous startup sweep with only run-owned paths."""
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        vision = root / "gobby-vision"
        vision.mkdir()
        old = vision / "old.png"
        fresh = vision / "fresh.png"
        target = root / "target.png"
        for path in (old, fresh, target):
            path.write_text("synthetic image fixture", encoding="utf-8")
        stale = (datetime.now(UTC) - timedelta(days=2)).timestamp()
        for path in (old, target):
            os.utime(path, (stale, stale))
        link = vision / "link.png"
        link.symlink_to(target)
        with patch.object(tempfile, "gettempdir", return_value=directory):
            llm.start_vision_temp_cleanup_task(None)
        return {
            "old_removed": not old.exists(),
            "link_removed": not link.is_symlink(),
            "target_kept": target.is_file(),
            "fresh_kept": fresh.is_file(),
        }


async def tool_callback(provider: str) -> dict[str, Any]:
    """Invoke the actual MCP callback without launching a provider or binding a socket."""
    with tempfile.TemporaryDirectory() as directory:
        runtime = _tool_chat_tools.ToolRuntime(
            ToolPolicy(cli="gcode", tools=("search",)),
            project_path=directory,
        )
        name = "gcode_search"
        arguments = {"args": ["synthetic-symbol"]}
        argv_calls: list[list[str]] = []

        async def run(argv: Sequence[str], **_kwargs: object) -> str:
            argv_calls.append(list(argv))
            return "Synthetic callback output."

        with patch.object(_tool_chat_tools, "run_argv", new=run):
            if provider == "claude":
                with patch("claude_agent_sdk.create_sdk_mcp_server") as create:
                    _, names = _tool_chat_adapters.build_repo_mcp_server(runtime)
                (tool,) = create.call_args.kwargs["tools"]
                result = await tool.handler(arguments)
                result = {"exposed_names": names, "reply": result}
            elif provider == "droid":
                server = ToolRuntimeMCPServer(runtime, ToolLoopController(ToolLoopLimits()))
                response = await server._call_tool(1, {"name": name, "arguments": arguments})
                result = {"reply": json.loads(bytes(response.body))}
            else:
                raise ValueError(f"Unknown callback fixture {provider!r}")
        return {**result, "calls": argv_calls}


async def switch_lmstudio_missing_base() -> dict[str, object]:
    """Record the coordinator's default URL without contacting the host service."""
    coordinator = embedding_switch_service.EmbeddingSwitchCoordinator(
        config_store=None, db=None, fence=None
    )
    calls: list[str] = []

    def refuse(request: httpx.Request) -> httpx.Response:
        calls.append(str(request.url))
        raise httpx.ConnectError("Synthetic connection refused.", request=request)

    client = httpx.AsyncClient(transport=httpx.MockTransport(refuse))
    with patch.object(httpx, "AsyncClient", return_value=client):
        try:
            await coordinator.start("qwen3-0.6b-q8", "lmstudio")
        except ValueError as error:
            return {"calls": calls, "error": str(error)}
    raise AssertionError("The injected connection refusal did not end the switch start")


async def decision_wire_observation(*, malformed: bool, long_context: bool) -> dict[str, object]:
    """Exercise the decision wire without a socket and capture safe telemetry fields."""
    state_value = "Synthetic state omitted from telemetry."
    service = decisions.DecisionService(
        DecisionsConfig(
            api_base="http://127.0.0.1:9",
            model="synthetic-decision-model",
            long_context=long_context,
        )
    )
    question = decisions_wire.ChoiceQuestion(
        instructions="Choose an option.", criteria={"first": "First.", "second": "Second."}
    )
    calls: list[dict[str, str | None]] = []

    def answer(request: httpx.Request) -> httpx.Response:
        calls.append(
            {
                "path": request.url.path,
                "long_context": request.headers.get("TypeSafe-Danger-Zone-Long-Context"),
            }
        )
        if malformed:
            return httpx.Response(200, text="Synthetic non-JSON reply.")
        return httpx.Response(
            200,
            json={
                "model": "synthetic-decision-response",
                "answers": {
                    "selection": {
                        "type": "choice",
                        "choice": "first",
                        "probabilities": {"first": 0.75, "second": 0.25},
                        "confidence": 0.75,
                    }
                },
                "usage": {"input_tokens": 25, "output_tokens": 9},
            },
        )

    client = httpx.AsyncClient(transport=httpx.MockTransport(answer))
    with (
        patch.object(decisions_wire, "_client", return_value=client),
        patch.object(decisions.logger, "debug") as debug,
    ):
        result = await service.evaluate(
            "synthetic-consumer", {"private": state_value}, {"selection": question}
        )
    outcome = result["selection"]
    logged = [
        call.args[0] % call.args[1:]
        for call in debug.call_args_list
        if call.args[0].startswith("decisions.call ")
    ]
    return {
        "reason": outcome.error.reason if outcome.error else None,
        "detail": outcome.error.detail if outcome.error else None,
        "calls": calls,
        "telemetry_logged": bool(logged),
        "state_logged": any(state_value in line for line in logged),
    }
