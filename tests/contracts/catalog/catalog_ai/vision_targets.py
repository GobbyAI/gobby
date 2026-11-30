"""In-process vision observations at the SDK, app-server, and upload boundaries."""

from __future__ import annotations

import base64
import hashlib
import stat
import tempfile
from collections.abc import AsyncIterator
from dataclasses import asdict
from pathlib import Path
from types import SimpleNamespace
from typing import Any
from unittest.mock import AsyncMock, Mock, patch

import httpx
from claude_agent_sdk import AssistantMessage, ClaudeAgentOptions, TextBlock
from fastapi import FastAPI

from gobby.ai.registry import AIAdapterStyle, AICapability, AICapabilityRegistry, CapabilityBinding
from gobby.ai.vision import (
    ClaudeVisionExtractAdapter,
    CodexEndpointVisionExtractAdapter,
    VisionExtractRequest,
    VisionExtractResult,
    VisionExtractService,
)
from gobby.config.ai import AIConfig, GenerationConfig
from gobby.config.app import DaemonConfig
from gobby.servers.routes import llm
from tests.contracts.pilot_policy import SendRefusedError
from tests.contracts.pilot_policy_multipart import check_multipart_body

PNG = base64.b64decode(
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aX1sAAAAASUVORK5CYII="
)
MODEL = "synthetic-vision-model"
DESCRIPTION = "A synthetic square."
CONTEXT = "Describe the synthetic fixture."


async def claude_upload() -> dict[str, object]:
    captured: dict[str, object] = {}

    async def query(
        *, prompt: AsyncIterator[dict[str, Any]], options: ClaudeAgentOptions
    ) -> AsyncIterator[AssistantMessage]:
        messages = [message async for message in prompt]
        for message in messages:
            for block in message["message"]["content"]:
                if block["type"] == "image":
                    source = block["source"]
                    data = base64.b64decode(source.pop("data"), validate=True)
                    assert data == PNG
                    source.update(sha256=hashlib.sha256(data).hexdigest(), byte_length=len(data))
        captured.update(
            messages=messages,
            model=options.model,
            system_prompt=options.system_prompt,
        )
        yield AssistantMessage(content=[TextBlock(text=DESCRIPTION)], model=MODEL)

    with tempfile.TemporaryDirectory() as directory:
        image = Path(directory) / "shape.png"
        image.write_bytes(PNG)
        with (
            patch("gobby.llm.claude.ClaudeLLMProvider._find_cli_path", return_value=None),
            patch(
                "gobby.llm.claude.ClaudeLLMProvider._verify_cli_path", return_value="synthetic-cli"
            ),
            patch("gobby.llm.claude_sdk.query", new=query),
        ):
            adapter = ClaudeVisionExtractAdapter(DaemonConfig())
            description = await adapter.extract(
                VisionExtractRequest(image_path=str(image), model=MODEL, context=CONTEXT)
            )
    return {"request": captured, "description": description}


async def codex_responses() -> dict[str, object]:
    provider = "endpoint:synthetic-vision"
    config = DaemonConfig(
        ai=AIConfig(
            generation=GenerationConfig(
                endpoints={
                    "synthetic-vision": {
                        "api_base": "http://127.0.0.1:1/v1",
                        "model": MODEL,
                        "wire_api": "responses",
                        "input_modalities": ["text", "image"],
                    }
                }
            )
        )
    )
    thread_id = "synthetic-thread"
    captured: dict[str, object] = {}

    async def run_turn(
        thread: str, prompt: str, *, images: list[str]
    ) -> AsyncIterator[dict[str, Any]]:
        image_inputs = []
        for name in images:
            image = Path(name)
            data = image.read_bytes()
            assert data == PNG
            image_inputs.append(
                {
                    "name": image.name,
                    "sha256": hashlib.sha256(data).hexdigest(),
                    "byte_length": len(data),
                }
            )
        captured["turn"] = {
            "thread": thread,
            "prompt": prompt,
            "images": image_inputs,
        }
        yield {"type": "item/agentMessage/delta", "delta": "A synthetic "}
        yield {"type": "item/agentMessage/delta", "delta": "square."}
        yield {"type": "item/completed", "item": {"content": "Synthetic completed fallback."}}

    client = SimpleNamespace(
        is_connected=False,
        start=AsyncMock(),
        start_thread=AsyncMock(return_value=SimpleNamespace(id=thread_id)),
        run_turn=run_turn,
    )
    registry = AICapabilityRegistry(
        [
            CapabilityBinding(
                capability=AICapability.VISION_EXTRACT,
                provider=provider,
                adapter_style=AIAdapterStyle.DAEMON,
                available=True,
                models=(MODEL,),
            )
        ]
    )
    with tempfile.TemporaryDirectory() as directory:
        image = Path(directory) / "shape.png"
        image.write_bytes(PNG)
        with (
            patch("gobby.ai.vision.codex_endpoint_app_server_env", return_value={}),
            patch("gobby.ai.vision.CodexAppServerClient", return_value=client),
        ):
            adapter = CodexEndpointVisionExtractAdapter(config, "synthetic-vision")
            service = VisionExtractService(registry, {provider: adapter})
            result = await service.extract(
                VisionExtractRequest(
                    image_path=str(image), provider=provider, model=MODEL, context=CONTEXT
                )
            )
    assert client.start_thread.await_args is not None
    return {
        "started": client.start.await_count,
        "thread": client.start_thread.await_args.kwargs,
        "turn": captured["turn"],
        "result": asdict(result),
    }


def hostile_filename() -> dict[str, str]:
    request = httpx.Request(
        "POST",
        "http://127.0.0.1:1/api/llm/vision/extract",
        files={"file": ("../../shape.exe", PNG, "image/png")},
    )
    _, _, params = request.headers["content-type"].partition(";")
    with tempfile.TemporaryDirectory() as directory:
        try:
            check_multipart_body(
                request.read(),
                params,
                case={"name": "synthetic-vision-upload"},
                run_root=Path(directory),
                operator=None,
            )
        except SendRefusedError as error:
            return {"refusal": str(error)}
    raise AssertionError("The multipart policy accepted an escaping filename")


def upload_parent_segment_filename() -> dict[str, object]:
    with (
        tempfile.TemporaryDirectory() as directory,
        patch.object(tempfile, "gettempdir", return_value=directory),
    ):
        image = llm._write_temp_image(PNG, "../x.png")
        return {
            "in_vision_temp_directory": image.parent == Path(directory) / "gobby-vision",
            "generated_filename": image.name.startswith("vision-"),
            "suffix": image.suffix,
            "image_bytes_match": image.read_bytes() == PNG,
        }


async def temp_mode_and_cleanup() -> dict[str, object]:
    app = FastAPI()
    server = Mock(config=DaemonConfig())
    server.services = None
    app.include_router(llm.create_llm_router(server))
    uploads: list[tuple[Path, dict[str, object]]] = []

    async def extract(request: VisionExtractRequest) -> VisionExtractResult:
        image = Path(request.image_path)
        uploads.append(
            (
                image,
                {
                    "file_mode": oct(stat.S_IMODE(image.stat().st_mode)),
                    "directory_mode": oct(stat.S_IMODE(image.parent.stat().st_mode)),
                    "suffix": image.suffix,
                    "image_bytes_match": image.read_bytes() == PNG,
                },
            )
        )
        if request.context == "Reject the synthetic fixture.":
            raise ValueError("Synthetic input rejected.")
        return VisionExtractResult(
            text=DESCRIPTION,
            capability=AICapability.VISION_EXTRACT,
            provider="endpoint:synthetic-vision",
            model=MODEL,
        )

    with (
        tempfile.TemporaryDirectory() as directory,
        patch.object(tempfile, "gettempdir", return_value=directory),
        patch.object(llm, "build_daemon_vision_extract_service") as build,
    ):
        build.return_value.extract = extract
        async with httpx.AsyncClient(
            transport=httpx.ASGITransport(app=app), base_url="http://synthetic.test"
        ) as client:
            files = {"file": ("shape.png", PNG, "image/png")}
            success = await client.post(
                "/api/llm/vision/extract", files=files, data={"context": CONTEXT}
            )
            refused = await client.post(
                "/api/llm/vision/extract",
                files=files,
                data={"context": "Reject the synthetic fixture."},
            )
        return {
            "uploads": [{**details, "removed": not image.exists()} for image, details in uploads],
            "success": {"status": success.status_code, "body": success.json()},
            "refused": {"status": refused.status_code, "body": refused.json()},
        }
