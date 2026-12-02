"""Replay target for the local embedding service startup reason when its CLI is missing.

``ensure_ready`` runs ``ensure_local_embedding_service_ready`` with ``PATH`` set to an empty
directory for the call only, so no CLI can be found, and answers whether the service was
made ready plus the failure reason the startup progress reports. The LM Studio branch is
chosen by the loopback port in ``api_base`` and fails before any network or process call.
"""

from __future__ import annotations

import json
import os
import shutil
import tempfile
from functools import partial
from subprocess import CompletedProcess
from typing import Any
from unittest.mock import patch

import httpx
from openai import AsyncOpenAI

from gobby.ai import embeddings
from gobby.cli import services
from gobby.utils import spawn


async def ensure_ready(*, model: str, api_base: str) -> dict[str, Any]:
    """Whether the service became ready with no CLI on ``PATH``, and the reason it reports."""
    saved = os.environ.get("PATH")
    with tempfile.TemporaryDirectory() as empty:
        os.environ["PATH"] = empty
        try:
            ready = await services.ensure_local_embedding_service_ready(model, api_base)
            reason = services.get_local_embedding_service_failure_reason()
        finally:
            if saved is None:
                os.environ.pop("PATH", None)
            else:
                os.environ["PATH"] = saved
    return {"ready": ready, "reason": reason}


async def ollama_not_found_reload(*, model: str, api_base: str) -> dict[str, object]:
    """Exercise the provider retry with an in-process transport and a fake model pull."""
    calls: list[dict[str, object]] = []

    def respond(request: httpx.Request) -> httpx.Response:
        calls.append(
            {
                "method": request.method,
                "path": request.url.path,
                "body": json.loads(request.content),
            }
        )
        if len(calls) == 1:
            return httpx.Response(
                404, json={"error": {"message": f"model {model} not found, try pulling it first"}}
            )
        return httpx.Response(200, json={"data": [{"index": 0, "embedding": [0.25, 0.5]}]})

    def pull(argv: list[str], **_options: object) -> CompletedProcess[str]:
        calls.append({"argv": argv})
        return CompletedProcess(argv, 0, stdout="", stderr="")

    async with httpx.AsyncClient(transport=httpx.MockTransport(respond)) as client:
        with (
            patch("openai.AsyncOpenAI", partial(AsyncOpenAI, http_client=client)),
            patch.object(embeddings, "_last_reload_attempt", float("-inf")),
            patch.object(shutil, "which", return_value="ollama"),
            patch.object(spawn, "run", pull),
        ):
            result = await embeddings._fetch_embeddings(
                ["synthetic missing model"],
                model,
                api_base,
                api_key=None,
                max_retries=0,
                base_delay=0,
                expected_dim=2,
            )
    return {"embeddings": result, "calls": calls}
