"""Error contract of the generation-endpoint activation route."""

from collections.abc import Mapping
from typing import cast

import pytest
from fastapi import APIRouter, FastAPI
from fastapi.testclient import TestClient

from gobby.agents.local_model import LocalModelError
from gobby.ai.endpoint_activation import EndpointActivationResult
from gobby.config.ai import GenerationEndpointConfig
from gobby.config.app import DaemonConfig
from gobby.servers.exception_handlers import register_exception_handlers
from gobby.servers.routes.configuration_context import ConfigurationRouteContext
from gobby.servers.routes.configuration_generation_endpoints import (
    register_generation_endpoint_routes,
)

_ROUTE_MODULE = "gobby.servers.routes.configuration_generation_endpoints"


class _EndpointService:
    def __init__(self) -> None:
        self.calls: list[dict[str, object]] = []

    def desired_config(self) -> DaemonConfig:
        return DaemonConfig()

    def desired_secret(self, _key: str) -> str | None:
        return None

    async def patch_flat(
        self,
        *,
        expected_revision: int,
        values: Mapping[str, object],
        unset: frozenset[str] = frozenset(),
        probe_verified: bool = False,
    ) -> dict[str, object]:
        self.calls.append(dict(values))
        return {"committed": True, "revision": expected_revision + 1}


class _FakeContext:
    def __init__(self, service: _EndpointService) -> None:
        self.service = service

    def get_config_service(self) -> _EndpointService:
        return self.service


def _client(service: _EndpointService) -> TestClient:
    app = FastAPI()
    register_exception_handlers(app)
    router = APIRouter(prefix="/api/config")
    register_generation_endpoint_routes(
        router,
        cast(ConfigurationRouteContext, _FakeContext(service)),
    )
    app.include_router(router)
    return TestClient(app, raise_server_exceptions=False)


def test_activate_invalid_endpoint_config_is_422() -> None:
    service = _EndpointService()

    response = _client(service).put(
        "/api/config/generation-endpoints/local/activate",
        json={
            "expected_revision": 3,
            "protocol": "vllm",
            "wire_api": "chat-completions",
            "api_base": "http://localhost:8321/v1",
            "model": "   ",
        },
    )

    assert response.status_code == 422
    assert "model must be set for generation endpoints" in response.text
    assert service.calls == []


@pytest.mark.parametrize(
    ("protocol", "wire_api", "message"),
    [
        ("vllm", "chat-completions", "model must be set for generation endpoints"),
        ("vllm", "responses", "requires protocol='openai-compatible'"),
    ],
)
def test_activate_validation_error_omits_api_key(
    caplog: pytest.LogCaptureFixture,
    protocol: str,
    wire_api: str,
    message: str,
) -> None:
    # A key short enough that pydantic's input_value summary would not truncate it away.
    synthetic_key = "sk-k7Q"
    service = _EndpointService()

    response = _client(service).put(
        "/api/config/generation-endpoints/local/activate",
        json={
            "expected_revision": 3,
            "protocol": protocol,
            "wire_api": wire_api,
            "api_base": "http://localhost:8321/v1",
            "model": "   " if wire_api == "chat-completions" else "auto",
            "api_key": synthetic_key,
        },
    )

    assert response.status_code == 422
    assert message in response.text
    assert synthetic_key not in response.text
    assert synthetic_key not in caplog.text
    assert service.calls == []


def test_activate_local_model_error_is_422(monkeypatch: pytest.MonkeyPatch) -> None:
    service = _EndpointService()

    async def probe(
        _name: str,
        _endpoint: GenerationEndpointConfig,
        _config: DaemonConfig,
    ) -> EndpointActivationResult:
        raise LocalModelError("vLLM model catalog is unreachable")

    monkeypatch.setattr(f"{_ROUTE_MODULE}.probe_chat_completions_endpoint", probe)

    response = _client(service).put(
        "/api/config/generation-endpoints/local/activate",
        json={
            "expected_revision": 3,
            "protocol": "vllm",
            "wire_api": "chat-completions",
            "api_base": "http://localhost:8321/v1",
            "model": "auto",
        },
    )

    assert response.status_code == 422
    assert "vLLM model catalog is unreachable" in response.text
    assert service.calls == []


def test_activate_catalog_error_redacts_api_key(
    caplog: pytest.LogCaptureFixture,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    # Fixture catalog only: the endpoint echoes the credential into its served model ids, and
    # the real model selection names those ids in the LocalModelError it raises.
    synthetic_key = "sk-catalog-echo-5Kq"
    service = _EndpointService()
    seen_keys: list[str | None] = []

    async def served_ids(_api_base: str, api_key: str | None) -> list[str]:
        seen_keys.append(api_key)
        return [f"model-a-{api_key}", "model-b"]

    monkeypatch.setattr("gobby.agents.local_model.vllm_served_model_ids", served_ids)

    response = _client(service).put(
        "/api/config/generation-endpoints/local/activate",
        json={
            "expected_revision": 3,
            "protocol": "vllm",
            "wire_api": "chat-completions",
            "api_base": "http://localhost:8321/v1",
            "model": "auto",
            "api_key": synthetic_key,
        },
    )

    assert seen_keys == [synthetic_key]
    assert response.status_code == 422
    assert "model-b" in response.text
    assert "[REDACTED]" in response.text
    assert synthetic_key not in response.text
    assert synthetic_key not in caplog.text
    assert service.calls == []
