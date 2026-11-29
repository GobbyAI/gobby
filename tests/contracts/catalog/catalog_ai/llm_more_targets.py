"""In-process generation and switch observations that need explicit seam control."""

from __future__ import annotations

from dataclasses import asdict
from types import MappingProxyType, SimpleNamespace
from unittest.mock import AsyncMock, Mock, patch

from gobby.ai import decisions_wire, embedding_switch, embedding_switch_service
from gobby.ai._text_generation_adapters import AgyCLITextGenerateAdapter, ClaudeTextGenerateAdapter
from gobby.ai.embedding_switch_service import EmbeddingSwitchControl
from gobby.ai.registry import AIAdapterStyle, AICapability, AICapabilityRegistry, CapabilityBinding
from gobby.ai.text_generation import TextGenerationRequest, TextGenerationService
from gobby.config.app import DaemonConfig
from gobby.llm.base import LLMTextResult
from gobby.llm.claude_errors import ClaudeSDKRateLimited
from gobby.storage.config_mutations import (
    ConfigMutations,
    ConfigPatch,
    EmbeddingConfigMutationBlocked,
)
from gobby.storage.config_repository import ConfigReadSnapshot


async def generation_breaker(*, retry_after: bool) -> dict[str, object]:
    provider = "synthetic-provider"
    model = "synthetic-generation-model"
    registry = AICapabilityRegistry(
        [
            CapabilityBinding(
                capability=AICapability.TEXT_GENERATE,
                provider=provider,
                adapter_style=AIAdapterStyle.OPENAI_COMPATIBLE,
                available=True,
                models=(model,),
            )
        ]
    )
    error: RuntimeError = RuntimeError("Synthetic upstream failure.")
    if retry_after:
        error = ClaudeSDKRateLimited("Synthetic provider rate limit.", retry_after=60)
    adapter = Mock(generate=AsyncMock(side_effect=error))
    service = TextGenerationService(registry, adapters={provider: adapter})
    request = TextGenerationRequest(
        prompt="Inspect the synthetic fixture.", provider=provider, model=model
    )
    failures: list[str] = []
    for _ in range(2 if retry_after else 9):
        try:
            await service.generate_result(request)
        except RuntimeError as failure:
            failures.append(type(failure).__name__)
    return {"edge_calls": adapter.generate.await_count, "failures": failures}


async def generation_claude_usage() -> dict[str, object]:
    with patch("gobby.llm.claude.ClaudeLLMProvider") as provider:
        provider.return_value.generate_text_result = AsyncMock(
            return_value=LLMTextResult(
                text="A synthetic answer.",
                provider="claude",
                model="synthetic-claude-model",
                usage={"input_tokens": 6, "output_tokens": 4},
            )
        )
        adapter = ClaudeTextGenerateAdapter(DaemonConfig())
        result = await adapter.generate(
            TextGenerationRequest(
                prompt="Inspect the synthetic fixture.", model="synthetic-claude-model"
            )
        )
    return asdict(result)


def generation_agy_model_refusal() -> dict[str, object]:
    adapter = AgyCLITextGenerateAdapter(command_path="agy", timeout_seconds=16)
    default = adapter.build_command(TextGenerationRequest(prompt="Inspect the synthetic fixture."))
    try:
        adapter.build_command(
            TextGenerationRequest(
                prompt="Inspect the synthetic fixture.", model="synthetic-unknown-model"
            )
        )
    except ValueError as error:
        message, separator, supported = str(error).partition(" Supported models: ")
        assert separator and "claude-opus-4-6" in supported.split(", ")
        return {
            "default_argv": default,
            "invalid_model": message,
            "supported_models_listed": True,
        }
    raise AssertionError("The adapter accepted an unknown model")


def decision_workers_envelopes() -> dict[str, object]:
    response = {"model": "synthetic-workers-model", "answers": {"selection": {"type": "choice"}}}
    accepted = decisions_wire._unwrap({"success": True, "result": response}, "workers-ai")
    try:
        decisions_wire._unwrap({"success": False, "result": response}, "workers-ai")
    except decisions_wire.DecisionsUnavailable as error:
        return {"accepted": accepted, "reason": error.reason, "detail": error.detail}
    raise AssertionError("The decision wire accepted a failed Workers AI reply")


def switch_journal_round_trip() -> dict[str, object]:
    original = embedding_switch.SwitchJournal(
        run_id="1024-0a1b2c3d",
        catalog_key="qwen3-0.6b-q8",
        target_dim=1024,
        target_model="synthetic-switch-model",
        target_query_prefix=None,
        target_api_base=None,
        provider="vllm",
        phase="flipping",
        started_at="2026-01-01T00:00:00+00:00",
        updated_at="2026-01-01T00:00:00+00:00",
        old_physical_names={"memories": "synthetic-old"},
        physical_names={"memories": "synthetic-new"},
    )
    store = Mock()
    store.get_internal_lifecycle.return_value = original.to_dict()
    recovered = embedding_switch.get_switch_status(store)
    assert recovered is not None
    return {"key": store.get_internal_lifecycle.call_args.args[0], "journal": recovered.to_dict()}


async def switch_abort_running_staging() -> dict[str, object]:
    journal = SimpleNamespace(run_id="1024-0a1b2c3d", phase="staging", error=None)
    signals: list[str] = []

    def runner_factory(
        _store: object,
        _db: object,
        control: EmbeddingSwitchControl,
        _fence: object,
    ) -> Mock:
        async def run(_journal: object) -> None:
            signals.append("staging")
            await control.abort_requested.wait()
            signals.append("cleanup")

        return Mock(run=run)

    coordinator = embedding_switch_service.EmbeddingSwitchCoordinator(
        config_store=None,
        db=None,
        fence=None,
        load_journal=lambda: journal,
        runner_factory=runner_factory,
    )
    started = await coordinator.resume()
    duplicate = None
    try:
        await coordinator.resume()
    except embedding_switch_service.EmbeddingSwitchTaskActive as error:
        duplicate = str(error)
    result = await coordinator.abort()
    return {
        "started": asdict(started),
        "duplicate": duplicate,
        "result": asdict(result),
        "signals": signals,
    }


def config_switch_mutation_blocked() -> dict[str, str]:
    overrides: dict[str, object] = {"ai.embeddings.switch_run": {"run_id": "1024-0a1b2c3d"}}
    snapshot = ConfigReadSnapshot(
        revision=1,
        values=MappingProxyType(overrides),
        overrides=MappingProxyType(overrides),
        row_revisions=MappingProxyType({"ai.embeddings.switch_run": 1}),
        secret_bindings=MappingProxyType({}),
    )
    try:
        ConfigMutations._validate_embedding_admission(
            ConfigPatch(values={"ai.embeddings.model": "synthetic-switch-model"}),
            snapshot,
            source="user",
            embedding_run_id=None,
        )
    except EmbeddingConfigMutationBlocked as error:
        return {"error": type(error).__name__, "message": str(error)}
    raise AssertionError("The active embedding switch did not block the structural config change")
