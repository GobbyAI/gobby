"""Tests for Responses endpoint activation policy."""

from __future__ import annotations

import asyncio
import logging
import struct
from collections.abc import Callable, Mapping
from types import SimpleNamespace
from typing import Any, cast

import pytest
import yaml
from pydantic import ValidationError

from gobby.ai import endpoint_activation
from gobby.ai._text_generation_service import image_candidate_eligible
from gobby.ai.endpoint_activation import (
    EndpointActivationError,
    modalities_for_served_model,
    probe_chat_completions_endpoint,
    probe_responses_endpoint,
)
from gobby.ai.registry import AICapability, build_daemon_ai_capability_registry
from gobby.config.ai import GenerationEndpointConfig
from gobby.config.app import DaemonConfig
from gobby.config.documents import ConfigDocumentsService
from gobby.config.runtime import ConfigSnapshot, RuntimeSecretBinding
from gobby.config.secret_mask import MASKED_SECRET
from gobby.config.values import ConfigValuesError, ConfigValuesService
from gobby.llm.base import LLMTextResult
from gobby.llm.local_provider_adapters import create_local_provider_adapter
from gobby.storage.config_mutations import ConfigMutationResult, ConfigPatch
from gobby.storage.config_repository import ConfigRepository
from gobby.storage.secrets import SecretStore

pytestmark = pytest.mark.unit


def _endpoint(*, tool_chat: bool = True) -> GenerationEndpointConfig:
    return GenerationEndpointConfig(
        wire_api="responses",
        api_base="https://openrouter.ai/api/v1",
        api_key="super-secret-key",
        model="moonshotai/kimi-k3",
        tool_chat=tool_chat,
    )


def test_thread_provider_identity_is_stable_for_endpoint() -> None:
    endpoint_activation._assert_thread_provider(
        SimpleNamespace(model_provider="gobby_endpoint_openrouter"),
        "openrouter",
        phase="thread resume",
    )

    with pytest.raises(
        EndpointActivationError,
        match="expected 'gobby_endpoint_openrouter'",
    ):
        endpoint_activation._assert_thread_provider(
            SimpleNamespace(model_provider="openai"),
            "openrouter",
            phase="thread resume",
        )


@pytest.mark.asyncio
async def test_core_probe_failure_keeps_endpoint_dark_and_redacts_key(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    async def fail_text(_name: str, _endpoint: GenerationEndpointConfig) -> None:
        raise RuntimeError("401 invalid super-secret-key")

    monkeypatch.setattr(endpoint_activation, "_probe_text", fail_text)

    with pytest.raises(EndpointActivationError) as exc_info:
        await probe_responses_endpoint("openrouter", _endpoint(), DaemonConfig())

    assert str(exc_info.value) == (
        "Responses endpoint authentication failed; verify the configured secret"
    )
    assert "super-secret-key" not in str(exc_info.value)


@pytest.mark.asyncio
async def test_vision_only_failure_activates_text_only(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    async def pass_probe(*_args: object) -> None:
        return None

    async def fail_vision(*_args: object) -> None:
        raise RuntimeError("image input unsupported")

    monkeypatch.setattr(endpoint_activation, "_probe_text", pass_probe)
    monkeypatch.setattr(endpoint_activation, "_probe_json", pass_probe)
    monkeypatch.setattr(endpoint_activation, "_probe_tool_context_and_resume", pass_probe)
    monkeypatch.setattr(endpoint_activation, "_probe_vision", fail_vision)

    result = await probe_responses_endpoint("openrouter", _endpoint(), DaemonConfig())

    assert result.vision_enabled is False
    assert result.endpoint.input_modalities == ["text"]
    assert result.endpoint.probed_json is True
    assert result.endpoint.tool_chat is True


@pytest.mark.asyncio
async def test_activation_timeout_covers_complete_serial_probe_chain(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    calls: list[str] = []

    async def slow_text(*_args: object) -> None:
        calls.append("text")

    async def slow_json(*_args: object) -> None:
        calls.append("json")

    async def slow_tool(*_args: object) -> None:
        calls.append("tool")
        await asyncio.Event().wait()

    async def slow_vision(*_args: object) -> None:
        calls.append("vision")

    monkeypatch.setattr(endpoint_activation, "_probe_text", slow_text)
    monkeypatch.setattr(endpoint_activation, "_probe_json", slow_json)
    monkeypatch.setattr(endpoint_activation, "_probe_tool_context_and_resume", slow_tool)
    monkeypatch.setattr(endpoint_activation, "_probe_vision", slow_vision)

    with pytest.raises(EndpointActivationError, match="timed out after 0.08 seconds"):
        await probe_responses_endpoint(
            "openrouter",
            _endpoint(),
            DaemonConfig(ai={"generation": {"timeout_seconds": 0.08}}),
        )

    assert calls == ["text", "json", "tool"]


@pytest.mark.asyncio
async def test_activation_retries_transient_errors_three_times_and_honors_retry_after(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    attempts = 0
    delays: list[float] = []

    async def operation() -> str:
        nonlocal attempts
        attempts += 1
        if attempts < 3:
            raise RuntimeError("429 rate limited; Retry-After: 120")
        return "ok"

    async def fake_sleep(delay: float) -> None:
        delays.append(delay)

    monkeypatch.setattr(asyncio, "sleep", fake_sleep)

    result = await endpoint_activation._retry_activation(operation)

    assert result == "ok"
    assert attempts == 3
    assert delays == [60.0, 60.0]


@pytest.mark.asyncio
async def test_activation_surfaces_terminal_429_after_retries(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    attempts = 0

    async def operation() -> str:
        nonlocal attempts
        attempts += 1
        raise RuntimeError("429 rate limited")

    async def fake_sleep(_delay: float) -> None:
        return None

    monkeypatch.setattr(asyncio, "sleep", fake_sleep)

    with pytest.raises(RuntimeError, match="429 rate limited"):
        await endpoint_activation._retry_activation(operation)

    assert attempts == 3


async def test_activation_does_not_retry_non_transient_failure(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    calls = 0

    async def operation() -> None:
        nonlocal calls
        calls += 1
        raise RuntimeError("invalid response contract")

    with pytest.raises(RuntimeError, match="invalid response contract"):
        await endpoint_activation._retry_activation(operation)

    assert calls == 1


_VLLM_FLAGLESS_TOOLS_400 = (
    'Error code: 400 - {"object":"error","message":""auto" tool choice requires '
    '--enable-auto-tool-choice and --tool-call-parser to be set","type":"BadRequestError",'
    '"param":null,"code":400}'
)


def _chat_endpoint(**overrides: object) -> GenerationEndpointConfig:
    payload: dict[str, object] = {
        "protocol": "vllm",
        "wire_api": "chat-completions",
        "api_base": "http://127.0.0.1:8000/v1",
        "model": "vision-vlm",
        "tool_chat": True,
    }
    payload.update(overrides)
    return GenerationEndpointConfig.model_validate(payload)


class _FakeChatAdapter:
    def __init__(
        self,
        *,
        headers: dict[str, str] | None = None,
        client: object | None = None,
    ) -> None:
        self.headers = headers if headers is not None else {}
        self.client = client
        self.text = "GOBBY_K3_TEXT_OK and more"
        self.vision_text = "Red."
        self.json_result: dict[str, object] = {"ok": True}
        self.json_error: BaseException | None = None
        self.vision_error: BaseException | None = None
        self.generate_calls: list[dict[str, object]] = []
        self.json_calls: list[dict[str, object]] = []

    async def generate_text_result(
        self,
        prompt: str,
        *,
        system_prompt: str | None,
        model: str,
        max_tokens: int | None,
        reasoning_effort: str | None = None,
        images: list[str] | None = None,
    ) -> LLMTextResult:
        del reasoning_effort
        self.generate_calls.append(
            {
                "prompt": prompt,
                "system_prompt": system_prompt,
                "model": model,
                "max_tokens": max_tokens,
                "images": list(images) if images is not None else None,
            }
        )
        if images:
            if self.vision_error is not None:
                raise self.vision_error
            return LLMTextResult(text=self.vision_text)
        return LLMTextResult(text=self.text)

    async def generate_json(
        self,
        prompt: str,
        *,
        system_prompt: str | None,
        model: str,
        max_tokens: int | None = None,
        reasoning_effort: str | None = None,
        allow_fallback: bool = True,
    ) -> dict[str, object]:
        del reasoning_effort
        self.json_calls.append(
            {
                "prompt": prompt,
                "system_prompt": system_prompt,
                "model": model,
                "max_tokens": max_tokens,
                "allow_fallback": allow_fallback,
            }
        )
        if self.json_error is not None:
            raise self.json_error
        return self.json_result


class _FakeCompletions:
    def __init__(self, *, error: BaseException | None = None) -> None:
        self.error = error
        self.calls: list[dict[str, object]] = []

    async def create(self, **kwargs: object) -> SimpleNamespace:
        self.calls.append(dict(kwargs))
        if self.error is not None:
            raise self.error
        message = SimpleNamespace(
            tool_calls=[SimpleNamespace(function=SimpleNamespace(name="gobby_probe_tool"))],
            content=None,
        )
        return SimpleNamespace(choices=[SimpleNamespace(message=message)])


@pytest.fixture(autouse=True)
def _pin_probe_color(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(
        endpoint_activation,
        "_probe_color",
        lambda: ("red", endpoint_activation._solid_color_png((255, 0, 0), 8)),
    )


def _tool_client(*, error: BaseException | None = None) -> tuple[object, _FakeCompletions]:
    completions = _FakeCompletions(error=error)
    client = SimpleNamespace(chat=SimpleNamespace(completions=completions))
    return client, completions


def _snapshot(
    revision: int,
    *,
    desired: DaemonConfig,
    desired_values: Mapping[str, object],
    desired_secrets: Mapping[str, str] | None = None,
) -> ConfigSnapshot:
    bindings = {
        key: RuntimeSecretBinding(f"$secret:{key}", plaintext, f"fingerprint-{key}")
        for key, plaintext in (desired_secrets or {}).items()
    }
    values = dict(desired_values)
    return ConfigSnapshot(
        revision=revision,
        desired=desired,
        active=desired,
        row_revisions=dict.fromkeys(values, revision),
        pending_restart_keys=frozenset(),
        failed_live_keys={},
        desired_values=values,
        active_values=values,
        desired_bindings=bindings,
        active_bindings=bindings,
    )


class _ValuesRuntime:
    def __init__(self, snapshot: ConfigSnapshot) -> None:
        self.current = snapshot
        self.reconciled = snapshot

    @property
    def snapshot(self) -> ConfigSnapshot:
        return self.current

    async def reconcile_local_commit(self, revision: int) -> ConfigSnapshot:
        del revision
        self.current = self.reconciled
        return self.current


class _ValuesMutations:
    def __init__(self) -> None:
        self.calls: list[tuple[int, ConfigPatch]] = []

    def patch(self, *, expected_revision: int, patch: ConfigPatch) -> ConfigMutationResult:
        self.calls.append((expected_revision, patch))
        return ConfigMutationResult(expected_revision + 1, frozenset(patch.values))


class _DocumentRuntime:
    def __init__(self, snapshot: ConfigSnapshot) -> None:
        self.snapshot = snapshot
        self.reconciled = snapshot

    async def reconcile_local_commit(self, revision: int) -> ConfigSnapshot:
        del revision
        self.snapshot = self.reconciled
        return self.snapshot


class _DocumentMutations:
    def __init__(self) -> None:
        self.calls: list[tuple[str, int, ConfigPatch]] = []

    def replace_namespace(
        self,
        *,
        namespace: str,
        expected_revision: int,
        patch: ConfigPatch,
    ) -> ConfigMutationResult:
        self.calls.append((namespace, expected_revision, patch))
        return ConfigMutationResult(expected_revision + 1, frozenset(patch.values))


async def _inline[T](operation: Callable[[], T]) -> T:
    return operation()


_CANDIDATE_REPOSITORY = ConfigRepository(
    cast(Any, object()),
    secret_store=cast(SecretStore, object()),
)


def _probed_chat_config() -> tuple[DaemonConfig, dict[str, object], str]:
    # Shaped like ConfigRepository.runtime_candidate output: the resolved
    # plaintext lives in DaemonConfig while desired_values keeps the reference.
    endpoint = _chat_endpoint(
        api_key="local-secret",
        probed_model="vision-vlm",
        input_modalities=["text", "image"],
        probed_json=True,
        probed_tools=True,
    )
    config = DaemonConfig(ai={"generation": {"endpoints": {"local": endpoint}}})
    prefix = "ai.generation.endpoints.local"
    values: dict[str, object] = {
        f"{prefix}.protocol": "vllm",
        f"{prefix}.wire_api": "chat-completions",
        f"{prefix}.api_base": "http://127.0.0.1:8000/v1",
        f"{prefix}.model": "vision-vlm",
        f"{prefix}.api_key": "$secret:local_key",
        f"{prefix}.tool_chat": True,
        f"{prefix}.probed_model": "vision-vlm",
        f"{prefix}.input_modalities": ["text", "image"],
        f"{prefix}.probed_json": True,
        f"{prefix}.probed_tools": True,
    }
    return config, values, prefix


def _evidence_cleared(patch: ConfigPatch, prefix: str) -> bool:
    for field in ("probed_model", "input_modalities", "probed_json", "probed_tools"):
        key = f"{prefix}.{field}"
        if patch.values.get(key) is not None and key not in patch.unset:
            return False
    return True


@pytest.mark.asyncio
async def test_vision_probe_degrades_to_text(monkeypatch: pytest.MonkeyPatch) -> None:
    adapter = _FakeChatAdapter()
    adapter.vision_error = RuntimeError("image input unsupported")
    client, _completions = _tool_client()
    adapter.client = client
    monkeypatch.setattr(
        endpoint_activation,
        "create_local_provider_adapter",
        lambda _endpoint: adapter,
    )

    async def _resolve(_endpoint: GenerationEndpointConfig) -> str:
        return "vision-vlm"

    monkeypatch.setattr(endpoint_activation, "resolve_vllm_served_model", _resolve)

    result = await probe_chat_completions_endpoint("local", _chat_endpoint(), DaemonConfig())

    assert result.vision_enabled is False
    assert result.endpoint.input_modalities == ["text"]
    assert result.endpoint.probed_model == "vision-vlm"
    assert "image" not in (result.endpoint.input_modalities or [])


@pytest.mark.asyncio
async def test_model_scoped_modalities_mixed_endpoint(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    adapter = _FakeChatAdapter()
    client, _completions = _tool_client()
    adapter.client = client
    monkeypatch.setattr(
        endpoint_activation,
        "create_local_provider_adapter",
        lambda _endpoint: adapter,
    )

    async def _resolve(_endpoint: GenerationEndpointConfig) -> str:
        return "vision-vlm"

    monkeypatch.setattr(endpoint_activation, "resolve_vllm_served_model", _resolve)

    result = await probe_chat_completions_endpoint("local", _chat_endpoint(), DaemonConfig())

    assert result.endpoint.probed_model == "vision-vlm"
    assert modalities_for_served_model(result.endpoint, "vision-vlm") == ["text", "image"]
    assert modalities_for_served_model(result.endpoint, "text-llm") is None
    text_binding = next(
        binding
        for binding in build_daemon_ai_capability_registry(
            DaemonConfig(
                ai={"generation": {"endpoints": {"local": result.endpoint}}},
            ),
            provider_installed=lambda _entry: True,
        )
        .status(AICapability.TEXT_GENERATE)
        .bindings
        if binding.provider == "endpoint:local"
    )
    assert image_candidate_eligible(text_binding, model="vision-vlm") is True
    assert image_candidate_eligible(text_binding, model="text-llm") is False


@pytest.mark.asyncio
async def test_identity_change_invalidates_modalities() -> None:
    desired, stored, prefix = _probed_chat_config()
    snapshot = _snapshot(
        4,
        desired=desired,
        desired_values=stored,
        desired_secrets={f"{prefix}.api_key": "local-secret"},
    )
    values_runtime = _ValuesRuntime(snapshot)
    values_mutations = _ValuesMutations()
    values_service = ConfigValuesService(
        runtime=values_runtime,
        mutations=values_mutations,
        run_blocking=_inline,
    )
    identity_patch = await values_service.patch_flat(
        expected_revision=4,
        values={
            f"{prefix}.protocol": "vllm",
            f"{prefix}.wire_api": "chat-completions",
            f"{prefix}.api_base": "http://127.0.0.1:8000/v1",
            f"{prefix}.model": "other-vlm",
            f"{prefix}.api_key": MASKED_SECRET,
            f"{prefix}.probed_model": "vision-vlm",
            f"{prefix}.input_modalities": ["text", "image"],
            f"{prefix}.probed_json": True,
            f"{prefix}.probed_tools": True,
        },
    )
    del identity_patch
    assert _evidence_cleared(values_mutations.calls[0][1], prefix)

    same_runtime = _ValuesRuntime(snapshot)
    same_mutations = _ValuesMutations()
    same_service = ConfigValuesService(
        runtime=same_runtime,
        mutations=same_mutations,
        run_blocking=_inline,
    )
    await same_service.patch_flat(
        expected_revision=4,
        values={
            f"{prefix}.protocol": "vllm",
            f"{prefix}.wire_api": "chat-completions",
            f"{prefix}.api_base": "http://127.0.0.1:8000/v1",
            f"{prefix}.model": "vision-vlm",
            f"{prefix}.api_key": MASKED_SECRET,
            f"{prefix}.tool_chat": True,
            f"{prefix}.probed_model": "vision-vlm",
            f"{prefix}.input_modalities": ["text", "image"],
            f"{prefix}.probed_json": True,
            f"{prefix}.probed_tools": True,
        },
    )
    same_patch = same_mutations.calls[0][1]
    assert same_patch.values.get(f"{prefix}.probed_model") == "vision-vlm"
    assert same_patch.values.get(f"{prefix}.input_modalities") == ["text", "image"]
    assert f"{prefix}.probed_model" not in same_patch.unset

    unset_runtime = _ValuesRuntime(snapshot)
    unset_mutations = _ValuesMutations()
    unset_service = ConfigValuesService(
        runtime=unset_runtime,
        mutations=unset_mutations,
        run_blocking=_inline,
    )
    await unset_service.patch_flat(
        expected_revision=4,
        values={
            f"{prefix}.protocol": "vllm",
            f"{prefix}.wire_api": "chat-completions",
            f"{prefix}.api_base": "http://127.0.0.1:8000/v1",
            f"{prefix}.model": "vision-vlm",
        },
        unset=frozenset({f"{prefix}.api_key"}),
    )
    assert _evidence_cleared(unset_mutations.calls[0][1], prefix)

    verified_runtime = _ValuesRuntime(snapshot)
    verified_mutations = _ValuesMutations()
    verified_service = ConfigValuesService(
        runtime=verified_runtime,
        mutations=verified_mutations,
        run_blocking=_inline,
    )
    await verified_service.patch_flat(
        expected_revision=4,
        values={
            f"{prefix}.protocol": "vllm",
            f"{prefix}.wire_api": "chat-completions",
            f"{prefix}.api_base": "http://127.0.0.1:8000/v1",
            f"{prefix}.model": "other-vlm",
            f"{prefix}.probed_model": "other-vlm",
            f"{prefix}.input_modalities": ["text", "image"],
            f"{prefix}.probed_json": True,
            f"{prefix}.probed_tools": False,
        },
        probe_verified=True,
    )
    verified_patch = verified_mutations.calls[0][1]
    assert verified_patch.values[f"{prefix}.probed_model"] == "other-vlm"
    assert verified_patch.values[f"{prefix}.input_modalities"] == ["text", "image"]

    failed_runtime = _ValuesRuntime(snapshot)
    failed_mutations = _ValuesMutations()
    failed_service = ConfigValuesService(
        runtime=failed_runtime,
        mutations=failed_mutations,
        run_blocking=_inline,
    )
    await failed_service.patch_flat(
        expected_revision=4,
        values={
            f"{prefix}.protocol": "vllm",
            f"{prefix}.wire_api": "chat-completions",
            f"{prefix}.api_base": "http://127.0.0.1:8000/v1",
            f"{prefix}.model": "other-vlm",
            f"{prefix}.probed_model": "other-vlm",
            f"{prefix}.input_modalities": ["text"],
            f"{prefix}.probed_json": False,
            f"{prefix}.probed_tools": False,
        },
        probe_verified=True,
    )
    failed_patch = failed_mutations.calls[0][1]
    failed_modalities = failed_patch.values[f"{prefix}.input_modalities"]
    assert failed_modalities == ["text"]
    assert isinstance(failed_modalities, list)
    assert "image" not in failed_modalities

    document_yaml = yaml.safe_dump(
        {
            "ai": {
                "generation": {
                    "endpoints": {
                        "local": {
                            "protocol": "vllm",
                            "wire_api": "chat-completions",
                            "api_base": "http://127.0.0.1:8000/v1",
                            "model": "edited-offline",
                            "api_key": MASKED_SECRET,
                            "tool_chat": True,
                            "probed_model": "vision-vlm",
                            "input_modalities": ["text", "image"],
                            "probed_json": True,
                            "probed_tools": True,
                        }
                    }
                }
            }
        }
    )
    doc_mutations = _DocumentMutations()
    documents = ConfigDocumentsService(
        runtime=_DocumentRuntime(snapshot),
        mutations=doc_mutations,
        runtime_candidate=lambda overrides: _CANDIDATE_REPOSITORY.runtime_candidate(overrides, {}),
        resolve_secret=lambda _name: "local-secret",
        run_blocking=_inline,
    )
    await documents.replace_yaml(expected_revision=4, content=document_yaml)
    assert _evidence_cleared(doc_mutations.calls[0][2], prefix)

    unchanged_yaml = yaml.safe_dump(
        {
            "ai": {
                "generation": {
                    "endpoints": {
                        "local": {
                            "protocol": "vllm",
                            "wire_api": "chat-completions",
                            "api_base": "http://127.0.0.1:8000/v1",
                            "model": "vision-vlm",
                            "api_key": MASKED_SECRET,
                            "tool_chat": True,
                            "probed_model": "vision-vlm",
                            "input_modalities": ["text", "image"],
                            "probed_json": True,
                            "probed_tools": True,
                        }
                    }
                }
            }
        }
    )
    preserve_mutations = _DocumentMutations()
    preserve_documents = ConfigDocumentsService(
        runtime=_DocumentRuntime(snapshot),
        mutations=preserve_mutations,
        runtime_candidate=lambda overrides: _CANDIDATE_REPOSITORY.runtime_candidate(overrides, {}),
        resolve_secret=lambda _name: "local-secret",
        run_blocking=_inline,
    )
    await preserve_documents.replace_yaml(expected_revision=4, content=unchanged_yaml)
    preserved = preserve_mutations.calls[0][2]
    assert preserved.values.get(f"{prefix}.probed_model") == "vision-vlm"
    assert preserved.values.get(f"{prefix}.input_modalities") == ["text", "image"]


def _endpoint_yaml(**overrides: object) -> str:
    endpoint: dict[str, object] = {
        "protocol": "vllm",
        "wire_api": "chat-completions",
        "api_base": "http://127.0.0.1:8000/v1",
        "model": "vision-vlm",
        "api_key": MASKED_SECRET,
        "tool_chat": True,
        "probed_model": "vision-vlm",
        "input_modalities": ["text", "image"],
        "probed_json": True,
        "probed_tools": True,
    }
    endpoint.update(overrides)
    return yaml.safe_dump({"ai": {"generation": {"endpoints": {"local": endpoint}}}})


def _documents_service(
    snapshot: ConfigSnapshot,
) -> tuple[ConfigDocumentsService, _DocumentMutations]:
    mutations = _DocumentMutations()
    service = ConfigDocumentsService(
        runtime=_DocumentRuntime(snapshot),
        mutations=mutations,
        runtime_candidate=lambda overrides: _CANDIDATE_REPOSITORY.runtime_candidate(overrides, {}),
        resolve_secret=lambda name: "local-secret" if name == "local_key" else None,
        run_blocking=_inline,
    )
    return service, mutations


def _values_service(snapshot: ConfigSnapshot) -> tuple[ConfigValuesService, _ValuesMutations]:
    mutations = _ValuesMutations()
    service = ConfigValuesService(
        runtime=_ValuesRuntime(snapshot),
        mutations=mutations,
        run_blocking=_inline,
    )
    return service, mutations


@pytest.mark.asyncio
async def test_unset_of_every_endpoint_key_deletes_the_endpoint() -> None:
    """Whole-endpoint deletion must not resurrect evidence keys as None writes (#20681)."""
    desired, stored, prefix = _probed_chat_config()
    snapshot = _snapshot(
        4,
        desired=desired,
        desired_values=stored,
        desired_secrets={f"{prefix}.api_key": "local-secret"},
    )
    service, mutations = _values_service(snapshot)
    await service.patch_flat(
        expected_revision=4,
        values={},
        unset=frozenset(stored),
    )
    expected_revision, patch = mutations.calls[0]
    assert expected_revision == 4
    assert patch.unset == frozenset(stored)
    assert not patch.values
    assert not patch.secrets


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("api_key", "expect_cleared"),
    [
        pytest.param(MASKED_SECRET, False, id="masked"),
        pytest.param("$secret:local_key", False, id="stored-reference"),
        pytest.param("local-secret", False, id="plaintext-equal"),
        pytest.param("rotated-secret", True, id="plaintext-different"),
        pytest.param(None, True, id="unset"),
    ],
)
async def test_yaml_import_api_key_identity(api_key: str | None, expect_cleared: bool) -> None:
    desired, stored, prefix = _probed_chat_config()
    snapshot = _snapshot(
        4,
        desired=desired,
        desired_values=stored,
        desired_secrets={f"{prefix}.api_key": "local-secret"},
    )
    service, mutations = _documents_service(snapshot)

    await service.replace_yaml(expected_revision=4, content=_endpoint_yaml(api_key=api_key))

    patch = mutations.calls[0][2]
    assert _evidence_cleared(patch, prefix) is expect_cleared
    if not expect_cleared:
        assert patch.values.get(f"{prefix}.probed_model") == "vision-vlm"


@pytest.mark.asyncio
async def test_patch_rejects_unverified_probe_evidence() -> None:
    desired, stored, prefix = _probed_chat_config()
    snapshot = _snapshot(4, desired=desired, desired_values=stored)
    service, mutations = _values_service(snapshot)
    text_only = _snapshot(
        4,
        desired=DaemonConfig(
            ai={
                "generation": {
                    "endpoints": {
                        "local": _chat_endpoint(
                            api_key="local-secret",
                            probed_model="vision-vlm",
                            input_modalities=["text"],
                            probed_json=True,
                            probed_tools=False,
                        )
                    }
                }
            }
        ),
        desired_values={
            **stored,
            f"{prefix}.input_modalities": ["text"],
            f"{prefix}.probed_tools": False,
        },
    )
    forging_service, forging_mutations = _values_service(text_only)

    for field, value in (
        ("input_modalities", ["text", "image"]),
        ("probed_tools", True),
        ("probed_model", "other-vlm"),
        ("probed_json", False),
    ):
        with pytest.raises(ConfigValuesError) as excinfo:
            await forging_service.patch_flat(
                expected_revision=4,
                values={f"{prefix}.{field}": value},
            )
        assert excinfo.value.code == "probe_required"
        assert excinfo.value.action == "/api/config/generation-endpoints/local/activate"
        assert excinfo.value.path == ("values", "ai", "generation", "endpoints", "local", field)
    assert forging_mutations.calls == []

    with pytest.raises(ConfigValuesError) as created:
        await service.patch_flat(
            expected_revision=4,
            values={
                f"{prefix.replace('local', 'fresh')}.protocol": "vllm",
                f"{prefix.replace('local', 'fresh')}.api_base": "http://127.0.0.1:8001/v1",
                f"{prefix.replace('local', 'fresh')}.model": "auto",
                f"{prefix.replace('local', 'fresh')}.input_modalities": ["text", "image"],
            },
        )
    assert created.value.code == "probe_required"

    await service.patch_flat(
        expected_revision=4,
        values={f"{prefix}.tool_chat": False, f"{prefix}.input_modalities": ["text", "image"]},
    )
    await service.patch_flat(
        expected_revision=4,
        values={f"{prefix}.input_modalities": None, f"{prefix}.probed_tools": None},
    )
    await service.patch_flat(
        expected_revision=4,
        values={f"{prefix}.probed_model": "other-vlm", f"{prefix}.input_modalities": ["text"]},
        probe_verified=True,
    )
    assert len(mutations.calls) == 3
    assert mutations.calls[0][1].values[f"{prefix}.input_modalities"] == ["text", "image"]
    assert mutations.calls[1][1].values[f"{prefix}.input_modalities"] is None
    assert mutations.calls[2][1].values[f"{prefix}.probed_model"] == "other-vlm"


@pytest.mark.asyncio
async def test_yaml_import_rejects_unverified_probe_evidence() -> None:
    desired, stored, prefix = _probed_chat_config()
    snapshot = _snapshot(
        4,
        desired=desired,
        desired_values={**stored, f"{prefix}.probed_tools": False},
        desired_secrets={f"{prefix}.api_key": "local-secret"},
    )
    service, mutations = _documents_service(snapshot)

    with pytest.raises(ConfigValuesError) as excinfo:
        await service.replace_yaml(expected_revision=4, content=_endpoint_yaml(probed_tools=True))
    assert excinfo.value.code == "probe_required"
    assert excinfo.value.path[0] == "content"
    assert "activate endpoint 'local'" in (excinfo.value.action or "")
    assert mutations.calls == []

    await service.replace_yaml(expected_revision=4, content=_endpoint_yaml(probed_tools=False))
    await service.replace_yaml(expected_revision=4, content=_endpoint_yaml(probed_tools=None))
    assert len(mutations.calls) == 2
    assert mutations.calls[0][2].values[f"{prefix}.probed_tools"] is False


@pytest.mark.asyncio
async def test_optional_credentials_activation(monkeypatch: pytest.MonkeyPatch) -> None:
    captured: list[_FakeChatAdapter] = []

    def _adapter(endpoint: GenerationEndpointConfig) -> _FakeChatAdapter:
        real_client = create_local_provider_adapter(endpoint).client
        assert real_client is not None
        adapter = _FakeChatAdapter(headers=dict(real_client.auth_headers))
        client, _completions = _tool_client()
        adapter.client = client
        captured.append(adapter)
        return adapter

    monkeypatch.setattr(endpoint_activation, "create_local_provider_adapter", _adapter)

    async def _resolve(_endpoint: GenerationEndpointConfig) -> str:
        return "vision-vlm"

    monkeypatch.setattr(endpoint_activation, "resolve_vllm_served_model", _resolve)

    keyless = await probe_chat_completions_endpoint(
        "local",
        _chat_endpoint(),
        DaemonConfig(),
    )
    keyed = await probe_chat_completions_endpoint(
        "local",
        _chat_endpoint(api_key="local-secret"),
        DaemonConfig(),
    )

    assert keyless.endpoint.probed_model == "vision-vlm"
    assert keyed.endpoint.probed_model == "vision-vlm"
    assert "Authorization" not in captured[0].headers
    assert captured[1].headers["Authorization"] == "Bearer local-secret"


@pytest.mark.asyncio
async def test_probe_outcome_table(monkeypatch: pytest.MonkeyPatch) -> None:
    async def _resolve(_endpoint: GenerationEndpointConfig) -> str:
        return "vision-vlm"

    monkeypatch.setattr(endpoint_activation, "resolve_vllm_served_model", _resolve)

    text_adapter = _FakeChatAdapter()
    text_adapter.text = "nope"
    monkeypatch.setattr(
        endpoint_activation,
        "create_local_provider_adapter",
        lambda _endpoint: text_adapter,
    )
    with pytest.raises(EndpointActivationError):
        await probe_chat_completions_endpoint("local", _chat_endpoint(), DaemonConfig())

    json_adapter = _FakeChatAdapter()
    json_adapter.json_error = RuntimeError("json_object rejected")
    json_adapter.vision_error = RuntimeError("image input unsupported")
    json_client, _json_completions = _tool_client()
    json_adapter.client = json_client
    monkeypatch.setattr(
        endpoint_activation,
        "create_local_provider_adapter",
        lambda _endpoint: json_adapter,
    )
    json_result = await probe_chat_completions_endpoint(
        "local",
        _chat_endpoint(),
        DaemonConfig(),
    )
    assert json_result.endpoint.probed_json is False
    assert json_adapter.json_calls[0]["allow_fallback"] is False
    assert json_result.diagnostics["json"] == "json_object rejected"
    assert json_result.diagnostics["vision"] == "image input unsupported"
    assert "tools" not in json_result.diagnostics

    tool_adapter = _FakeChatAdapter()
    tool_client, _tool_completions = _tool_client(error=RuntimeError(_VLLM_FLAGLESS_TOOLS_400))
    tool_adapter.client = tool_client
    monkeypatch.setattr(
        endpoint_activation,
        "create_local_provider_adapter",
        lambda _endpoint: tool_adapter,
    )
    tool_result = await probe_chat_completions_endpoint(
        "local",
        _chat_endpoint(),
        DaemonConfig(),
    )
    assert tool_result.endpoint.probed_tools is False
    assert "--enable-auto-tool-choice" in tool_result.diagnostics["tools"]
    assert set(tool_result.diagnostics) == {"tools"}

    skipped_adapter = _FakeChatAdapter()
    monkeypatch.setattr(
        endpoint_activation,
        "create_local_provider_adapter",
        lambda _endpoint: skipped_adapter,
    )
    skipped = await probe_chat_completions_endpoint(
        "local",
        _chat_endpoint(tool_chat=False),
        DaemonConfig(),
    )
    assert skipped.endpoint.probed_tools is None
    assert skipped_adapter.client is None
    assert skipped.diagnostics == {}

    restored_adapter = _FakeChatAdapter()
    restored_client, _restored_completions = _tool_client()
    restored_adapter.client = restored_client
    monkeypatch.setattr(
        endpoint_activation,
        "create_local_provider_adapter",
        lambda _endpoint: restored_adapter,
    )
    restored = await probe_chat_completions_endpoint(
        "local",
        _chat_endpoint(
            probed_model="vision-vlm",
            input_modalities=["text"],
            probed_json=False,
            probed_tools=False,
        ),
        DaemonConfig(),
    )
    assert restored.endpoint.probed_json is True
    assert restored.endpoint.probed_tools is True
    assert restored.endpoint.input_modalities == ["text", "image"]
    assert restored.diagnostics == {}


@pytest.mark.asyncio
async def test_degraded_tool_probe_warning_is_redacted(
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
) -> None:
    async def _resolve(_endpoint: GenerationEndpointConfig) -> str:
        return "vision-vlm"

    monkeypatch.setattr(endpoint_activation, "resolve_vllm_served_model", _resolve)

    adapter = _FakeChatAdapter()
    client, _completions = _tool_client(error=RuntimeError("400 rejected credential local-secret"))
    adapter.client = client
    monkeypatch.setattr(
        endpoint_activation,
        "create_local_provider_adapter",
        lambda _endpoint: adapter,
    )

    with caplog.at_level(logging.WARNING, logger="gobby.ai.endpoint_activation"):
        result = await probe_chat_completions_endpoint(
            "local",
            _chat_endpoint(api_key="local-secret"),
            DaemonConfig(),
        )

    assert result.endpoint.probed_tools is False
    assert result.diagnostics["tools"] == "400 rejected credential [REDACTED]"
    warnings = [record for record in caplog.records if record.levelno == logging.WARNING]
    assert len(warnings) == 1
    assert "local-secret" not in caplog.text
    assert "[REDACTED]" in caplog.text
    assert "activation continues without it" in caplog.text


@pytest.mark.asyncio
async def test_chat_text_probe_failure_names_chat_transport(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    async def _resolve(_endpoint: GenerationEndpointConfig) -> str:
        return "vision-vlm"

    monkeypatch.setattr(endpoint_activation, "resolve_vllm_served_model", _resolve)

    adapter = _FakeChatAdapter()
    adapter.text = "nope"
    monkeypatch.setattr(
        endpoint_activation,
        "create_local_provider_adapter",
        lambda _endpoint: adapter,
    )

    with pytest.raises(EndpointActivationError) as exc_info:
        await probe_chat_completions_endpoint("local", _chat_endpoint(), DaemonConfig())

    assert str(exc_info.value).startswith("Chat-completions endpoint activation failed")
    assert "Responses" not in str(exc_info.value)


@pytest.mark.asyncio
async def test_vision_probe_bootstrap(monkeypatch: pytest.MonkeyPatch) -> None:
    async def _resolve(_endpoint: GenerationEndpointConfig) -> str:
        return "vision-vlm"

    monkeypatch.setattr(endpoint_activation, "resolve_vllm_served_model", _resolve)

    image_adapter = _FakeChatAdapter()
    image_client, _image_completions = _tool_client()
    image_adapter.client = image_client
    monkeypatch.setattr(
        endpoint_activation,
        "create_local_provider_adapter",
        lambda _endpoint: image_adapter,
    )
    unknown = _chat_endpoint()
    assert unknown.input_modalities is None
    assert unknown.probed_model is None
    image_capable = await probe_chat_completions_endpoint("local", unknown, DaemonConfig())
    assert any(call.get("images") for call in image_adapter.generate_calls)
    assert image_capable.endpoint.input_modalities == ["text", "image"]
    assert image_capable.vision_enabled is True

    text_adapter = _FakeChatAdapter()
    text_adapter.vision_error = RuntimeError("no vision")
    text_client, _text_completions = _tool_client()
    text_adapter.client = text_client
    monkeypatch.setattr(
        endpoint_activation,
        "create_local_provider_adapter",
        lambda _endpoint: text_adapter,
    )
    text_only = await probe_chat_completions_endpoint(
        "local",
        _chat_endpoint(),
        DaemonConfig(),
    )
    assert text_only.endpoint.input_modalities == ["text"]
    assert text_only.vision_enabled is False


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("reply", "expect_image"),
    [
        pytest.param("red", True, id="exact"),
        pytest.param("The square is RED.", True, id="sentence"),
        pytest.param("blue", False, id="wrong-color"),
        pytest.param("It is red, or maybe green.", False, id="hedged"),
        pytest.param("I received an image.", False, id="image-blind"),
        pytest.param("I cannot see images.", False, id="refusal"),
        pytest.param("", False, id="empty"),
    ],
)
async def test_vision_probe_requires_the_shown_color(
    monkeypatch: pytest.MonkeyPatch, reply: str, expect_image: bool
) -> None:
    async def _resolve(_endpoint: GenerationEndpointConfig) -> str:
        return "vision-vlm"

    monkeypatch.setattr(endpoint_activation, "resolve_vllm_served_model", _resolve)
    adapter = _FakeChatAdapter()
    adapter.vision_text = reply
    client, _completions = _tool_client()
    adapter.client = client
    monkeypatch.setattr(
        endpoint_activation,
        "create_local_provider_adapter",
        lambda _endpoint: adapter,
    )

    result = await probe_chat_completions_endpoint("local", _chat_endpoint(), DaemonConfig())

    assert result.vision_enabled is expect_image
    assert ("image" in (result.endpoint.input_modalities or [])) is expect_image
    vision_call = next(call for call in adapter.generate_calls if call.get("images"))
    assert "red, green, or blue" in str(vision_call["prompt"])


def test_probe_color_renders_a_valid_solid_png(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.undo()  # drop the autouse color pin; exercise the real picker
    seen: set[str] = set()
    for _ in range(60):
        color, png = endpoint_activation._probe_color()
        seen.add(color)
        assert png.startswith(b"\x89PNG\r\n\x1a\n")
        width, height, depth, color_type = struct.unpack(">IIBB", png[16:26])
        assert (width, height, depth, color_type) == (64, 64, 8, 2)
        assert len(png) < 2048
    assert seen == {"red", "green", "blue"}


@pytest.mark.asyncio
async def test_responses_path_evidence_migration(monkeypatch: pytest.MonkeyPatch) -> None:
    async def pass_probe(*_args: object) -> None:
        return None

    monkeypatch.setattr(endpoint_activation, "_probe_text", pass_probe)
    monkeypatch.setattr(endpoint_activation, "_probe_json", pass_probe)
    monkeypatch.setattr(endpoint_activation, "_probe_tool_context_and_resume", pass_probe)
    monkeypatch.setattr(endpoint_activation, "_probe_vision", pass_probe)

    endpoint = GenerationEndpointConfig(
        wire_api="responses",
        api_base="https://openrouter.ai/api/v1",
        api_key="super-secret-key",
        model="moonshotai/kimi-k3",
        tool_chat=True,
    )
    result = await probe_responses_endpoint("openrouter", endpoint, DaemonConfig())

    assert result.endpoint.probed_model == "moonshotai/kimi-k3"
    assert result.endpoint.input_modalities == ["text", "image"]
    assert result.endpoint.probed_json is True
    assert result.endpoint.probed_tools is True
    assert not hasattr(result.endpoint, "vision_extract")

    unknown = GenerationEndpointConfig(
        wire_api="responses",
        api_base="https://openrouter.ai/api/v1",
        api_key="super-secret-key",
        model="moonshotai/kimi-k3",
        tool_chat=True,
    )
    registry = build_daemon_ai_capability_registry(
        DaemonConfig(ai={"generation": {"endpoints": {"openrouter": unknown}}}),
        provider_installed=lambda _entry: True,
    )
    assert registry.binding(AICapability.VISION_EXTRACT, "endpoint:openrouter") is None


def test_endpoint_image_extraction_flag_is_rejected_on_load() -> None:
    with pytest.raises(ValidationError) as exc_info:
        GenerationEndpointConfig.model_validate(
            {
                "api_base": "http://127.0.0.1:1234/v1",
                "model": "llava",
                "vision_extract": True,
            }
        )

    assert [(error["type"], error["loc"]) for error in exc_info.value.errors()] == [
        ("extra_forbidden", ("vision_extract",))
    ]


@pytest.mark.asyncio
async def test_responses_image_probe_builds_no_extraction_adapter(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """The image probe still sets the image modality, using only the Responses turn."""

    async def pass_probe(*_args: object) -> None:
        return None

    class _FakeCodexClient:
        async def start(self) -> None:
            return None

        async def start_thread(self, **_kwargs: object) -> SimpleNamespace:
            return SimpleNamespace(id="probe-thread")

        async def stop(self) -> None:
            return None

    turns: list[list[str] | None] = []

    async def collect_turn(
        _client: object,
        _thread_id: str,
        _prompt: str,
        *,
        images: list[str] | None = None,
    ) -> tuple[str, bool, bool]:
        turns.append(images)
        return "Red.", False, False

    built_adapters: list[tuple[object, ...]] = []

    class _RecordingExtractionAdapter:
        def __init__(self, *args: object) -> None:
            built_adapters.append(args)

        async def extract(self, _request: object) -> str:
            return "red"

        async def stop(self) -> None:
            return None

    monkeypatch.setattr(endpoint_activation, "_probe_text", pass_probe)
    monkeypatch.setattr(endpoint_activation, "_probe_json", pass_probe)
    monkeypatch.setattr(endpoint_activation, "_probe_tool_context_and_resume", pass_probe)
    monkeypatch.setattr(endpoint_activation, "_client", lambda *_args: _FakeCodexClient())
    monkeypatch.setattr(endpoint_activation, "_collect_turn", collect_turn)
    # Absent once the extraction leg is gone; the recorder then stays unused.
    monkeypatch.setattr(
        endpoint_activation,
        "CodexEndpointVisionExtractAdapter",
        _RecordingExtractionAdapter,
        raising=False,
    )

    result = await probe_responses_endpoint("openrouter", _endpoint(), DaemonConfig())

    assert result.endpoint.input_modalities == ["text", "image"]
    assert "vision" not in result.diagnostics
    assert len(turns) == 1
    assert turns[0] is not None and len(turns[0]) == 1
    assert built_adapters == []


def test_activate_request_accepts_chat_completions_protocols() -> None:
    from gobby.servers.routes.configuration_generation_endpoints import (
        ActivateGenerationEndpointRequest,
    )

    request = ActivateGenerationEndpointRequest.model_validate(
        {
            "expected_revision": 1,
            "protocol": "vllm",
            "wire_api": "chat-completions",
            "api_base": "http://127.0.0.1:8000/v1",
            "model": "vision-vlm",
        }
    )
    assert request.protocol == "vllm"
    assert request.wire_api == "chat-completions"
    assert not hasattr(request, "vision_extract")
