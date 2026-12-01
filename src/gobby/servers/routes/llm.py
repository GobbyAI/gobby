"""Routes for daemon-owned AI capability execution."""

from __future__ import annotations

import logging
from typing import TYPE_CHECKING, Any, Literal
from uuid import UUID

from fastapi import APIRouter, HTTPException, Request
from pydantic import UUID4, AliasChoices, BaseModel, ConfigDict, Field, field_validator

from gobby.ai import (
    AICapability,
    CapabilityUnavailableError,
    TextGenerationRequest,
    ToolChatRequest,
    ToolLoopLimits,
    ToolPolicy,
    build_daemon_ai_capability_registry,
)
from gobby.config.app import DaemonConfig
from gobby.config.feature_base import (
    FeatureCandidateInput,
    FeatureProfile,
)
from gobby.llm.image_payloads import prepare_image_inputs
from gobby.servers.responses import JSONResponse
from gobby.sessions.clear_run_lineage import current_run_session_id

if TYPE_CHECKING:
    from gobby.servers.http import HTTPServer


logger = logging.getLogger(__name__)


def _server_operation(server: HTTPServer, name: str) -> tuple[DaemonConfig | None, Any]:
    from gobby.runner_init.services import AIServiceBundle
    from gobby.servers.http import HTTPServer as RuntimeHTTPServer

    if isinstance(server, RuntimeHTTPServer):
        bundle = server.capture_runtime_bundle()
        config = bundle.snapshot.active if bundle else server.startup_config
        if bundle is not None:
            ai_services = bundle.services.get("ai_services")
            if isinstance(ai_services, AIServiceBundle):
                return config, getattr(ai_services, name)
        return config, getattr(server.services, name, None)
    return server.config, getattr(server.services, name, None)


DEFAULT_TEXT_GENERATE_PROFILE = FeatureProfile.LOW.value
DEFAULT_CHAT_COMPLETIONS_PROFILE = FeatureProfile.HIGH.value


class TextGeneratePayload(BaseModel):
    """Request body for one-shot text_generate execution."""

    prompt: str = Field(min_length=1)
    provider: str | None = None
    profile: str | None = None
    candidates: tuple[FeatureCandidateInput, ...] = ()
    system_prompt: str | None = Field(
        default=None,
        validation_alias=AliasChoices("system_prompt", "system"),
    )
    model: str | None = None
    max_tokens: int | None = Field(default=None, gt=0)
    reasoning_effort: str | None = None
    cwd: str | None = None
    candidate_timeout_seconds: float | None = Field(default=None, gt=0.0)
    cli_candidate_timeout_seconds: float | None = Field(default=None, gt=0.0)
    total_timeout_seconds: float | None = Field(default=None, gt=0.0)
    images: list[str] | None = None

    @property
    def effective_profile(self) -> str | None:
        """Default generic generation to the daemon's LOW feature profile."""
        if self.provider or self.model or self.profile or self.candidates:
            return self.profile
        return DEFAULT_TEXT_GENERATE_PROFILE


def _generation_timeout_overrides(
    payload: TextGeneratePayload,
    *,
    configured_candidate: float,
    configured_cli_candidate: float,
    configured_total: float,
) -> tuple[float | None, float | None, float | None]:
    """Resolve per-request timeout overrides against the configured budgets.

    Payload-supplied per-candidate timeouts are capped at the total attempt
    budget only — a caller that declares a long-running aggregate generation may
    raise its candidate budget above the
    tight configured per-candidate defaults, which exist for fast failover on
    short per-file generations (#17710) and still apply when the payload omits
    them.
    """
    total = (
        min(payload.total_timeout_seconds, configured_total)
        if payload.total_timeout_seconds is not None
        else None
    )
    total_cap = total if total is not None else configured_total
    candidate = (
        min(payload.candidate_timeout_seconds, total_cap)
        if payload.candidate_timeout_seconds is not None
        else (min(configured_candidate, total_cap) if total is not None else None)
    )
    cli_candidate = (
        min(payload.cli_candidate_timeout_seconds, total_cap)
        if payload.cli_candidate_timeout_seconds is not None
        else (min(configured_cli_candidate, total_cap) if total is not None else None)
    )
    return candidate, cli_candidate, total


class ChatMessage(BaseModel):
    """One OpenAI-style chat message."""

    role: Literal["system", "user", "assistant"]
    content: str


class ToolPolicyPayload(BaseModel):
    """Caller-declared tool policy for a tool_chat request."""

    cli: Literal["gcode"]
    tools: tuple[str, ...] = Field(min_length=1)
    allow_mutation: Literal[False] = False


class ToolLoopLimitsPayload(BaseModel):
    """Complete version-1 tool-loop limits override."""

    model_config = ConfigDict(extra="forbid")

    max_turns: int | None = Field(gt=0)
    max_tool_calls: int = Field(gt=0)
    max_bytes_per_tool_result: int = Field(gt=0)
    tool_timeout_seconds: float = Field(gt=0)
    loop_timeout_seconds: int = Field(gt=0)


class ChatCompletionsPayload(BaseModel):
    """Request body for daemon-side provider-agnostic tool_chat generation."""

    model_config = ConfigDict(extra="forbid")

    messages: list[ChatMessage] = Field(min_length=1)
    project_path: str = Field(min_length=1)
    tool_policy: ToolPolicyPayload
    caller: str
    request_id: UUID4
    profile: str | None = None
    provider: str | None = None
    model: str | None = None
    candidates: tuple[FeatureCandidateInput, ...] = ()
    limits: ToolLoopLimitsPayload | None = None
    reasoning_effort: str | None = None

    @field_validator("caller")
    @classmethod
    def validate_caller(cls, value: str) -> str:
        caller = value.strip()
        if not caller:
            raise ValueError("caller must not be blank")
        return caller

    @property
    def effective_profile(self) -> str | None:
        """Default to the daemon HIGH feature profile unless routing is explicit."""
        if self.provider or self.model or self.profile or self.candidates:
            return self.profile
        return DEFAULT_CHAT_COMPLETIONS_PROFILE


def _split_chat_messages(messages: list[ChatMessage]) -> tuple[str | None, str]:
    """Split chat messages into a joined system prompt and a user prompt.

    System messages become the agent ``system_prompt``; the remaining user and
    assistant messages are joined into the investigation prompt. Raises
    ``ValueError`` when no non-empty user/assistant content is present.
    """
    system_parts = [m.content for m in messages if m.role == "system" and m.content.strip()]
    prompt_parts = [
        f"{m.role.capitalize()}:\n{m.content}"
        for m in messages
        if m.role != "system" and m.content.strip()
    ]
    user_prompt = "\n\n".join(prompt_parts)
    if not user_prompt.strip():
        raise ValueError(
            "chat completion requires at least one non-empty user or assistant message"
        )
    system_prompt = "\n\n".join(system_parts) or None
    return system_prompt, user_prompt


def _finish_reason_from_stop_reason(stop_reason: str | None) -> str:
    if stop_reason is None:
        return "stop"
    if stop_reason in ("", "completed", "stop"):
        return "stop"
    if stop_reason in {"max_turns", "max_tool_calls"}:
        return "length"
    return stop_reason


def create_llm_router(server: HTTPServer) -> APIRouter:
    """Create daemon AI capability routes."""
    router = APIRouter(prefix="/api/llm", tags=["llm"])

    @router.get("/status")
    async def llm_status() -> dict[str, Any]:
        """Return daemon AI capability registry status."""
        registry = build_daemon_ai_capability_registry(server.config)
        return registry.status_snapshot()

    @router.post("/generate")
    async def generate_text(payload: TextGeneratePayload) -> Any:
        """Run one-shot text_generate through the daemon capability registry."""
        config, service = _server_operation(server, "text_generation_service")
        if config is None:
            raise HTTPException(status_code=503, detail="Daemon config not found")

        if service is None:
            raise HTTPException(status_code=503, detail="Text generation service not initialized")
        generation_config = config.ai.generation
        candidate_timeout, cli_candidate_timeout, total_timeout = _generation_timeout_overrides(
            payload,
            configured_candidate=generation_config.candidate_timeout_seconds,
            configured_cli_candidate=generation_config.cli_candidate_timeout_seconds,
            configured_total=generation_config.timeout_seconds,
        )
        try:
            images = payload.images or None
            if images:
                await prepare_image_inputs(images)
            result = await service.generate_result(
                TextGenerationRequest(
                    prompt=payload.prompt,
                    provider=payload.provider,
                    profile=payload.effective_profile,
                    candidates=payload.candidates,
                    system_prompt=payload.system_prompt,
                    model=payload.model,
                    max_tokens=payload.max_tokens,
                    reasoning_effort=payload.reasoning_effort,
                    caller="llm-generate-route",
                    cwd=payload.cwd,
                    candidate_timeout_seconds=candidate_timeout,
                    cli_candidate_timeout_seconds=cli_candidate_timeout,
                    total_timeout_seconds=total_timeout,
                    images=images,
                )
            )
            response: dict[str, Any] = {
                "text": result.text,
                "capability": AICapability.TEXT_GENERATE.value,
                "provider": result.provider,
                "model": result.model,
            }
            if result.usage is not None:
                response["usage"] = result.usage
            if result.applied_reasoning_effort is not None:
                response["applied_reasoning_effort"] = result.applied_reasoning_effort
            return response
        except CapabilityUnavailableError as e:
            logger.info("Text generation capability unavailable: %s", e)
            return JSONResponse(status_code=400, content=_capability_error_detail(e))
        except ValueError as e:
            logger.info("Text generation rejected: %s", e)
            raise HTTPException(status_code=400, detail=str(e)) from e
        except Exception as e:
            logger.exception("Text generation failed")
            raise HTTPException(status_code=500, detail="Text generation failed") from e

    @router.post("/chat/completions")
    async def chat_completions(payload: ChatCompletionsPayload, request: Request) -> Any:
        """Run daemon-side provider-agnostic agentic ``tool_chat`` generation.

        Resolves a ``tool_chat`` binding from the requested profile/candidates,
        dispatches on the binding's ``AIAdapterStyle``, and runs the agent under
        the caller's declared tool policy and directive. Returns an OpenAI-shaped
        completion plus an ``investigation`` provenance block. This route holds
        no provider names and performs no fallback — an unsatisfiable capability
        is reported as a 400.
        """
        claims = server.auth_service.verified_agent_claims(request)
        session_header: str | None
        if claims is None:
            session_header = request.headers.get("X-Gobby-Session-Id")
        elif server.session_manager is None:
            session_header = claims.session_id
        else:
            # The grant stays issued to the predecessor; a /clear successor
            # that now holds the run is the caller.
            session_header = current_run_session_id(
                server.session_manager.db,
                agent_run_id=claims.agent_run_id,
                session_id=claims.session_id,
                project_id=claims.project_id,
            )
        try:
            authenticated_session_id = UUID(session_header) if session_header else None
        except ValueError:
            authenticated_session_id = None
        if authenticated_session_id is None:
            raise HTTPException(
                status_code=401,
                detail="Authenticated session header is required",
            )

        config, service = _server_operation(server, "tool_chat_service")
        if config is None:
            raise HTTPException(status_code=503, detail="Daemon config not found")
        if service is None:
            raise HTTPException(status_code=503, detail="Tool chat service not initialized")
        try:
            system_prompt, user_prompt = _split_chat_messages(payload.messages)
            result = await service.chat_result(
                ToolChatRequest(
                    prompt=user_prompt,
                    system_prompt=system_prompt,
                    tool_policy=ToolPolicy(
                        cli=payload.tool_policy.cli,
                        tools=tuple(payload.tool_policy.tools),
                        allow_mutation=payload.tool_policy.allow_mutation,
                    ),
                    project_path=payload.project_path,
                    session_id=authenticated_session_id,
                    profile=payload.effective_profile,
                    provider=payload.provider,
                    candidates=payload.candidates,
                    model=payload.model,
                    limits=(
                        ToolLoopLimits(**payload.limits.model_dump())
                        if payload.limits is not None
                        else None
                    ),
                    reasoning_effort=payload.reasoning_effort,
                    caller=payload.caller,
                    request_id=str(payload.request_id),
                )
            )
            response: dict[str, Any] = {
                "choices": [
                    {
                        "message": {"role": "assistant", "content": result.text},
                        "finish_reason": _finish_reason_from_stop_reason(result.stop_reason),
                    }
                ],
                "model": result.model,
                "investigation": {
                    "caller": payload.caller,
                    "request_id": str(payload.request_id),
                    "tool_use_count": result.tool_use_count,
                    "turns": result.turns,
                    "tools": result.tools,
                    "adapter_style": result.adapter_style,
                    "stop_reason": result.stop_reason,
                },
            }
            if result.usage is not None:
                response["usage"] = result.usage
            if result.applied_reasoning_effort is not None:
                response["applied_reasoning_effort"] = result.applied_reasoning_effort
            return response
        except CapabilityUnavailableError as e:
            logger.info("tool_chat capability unavailable: %s", e)
            return JSONResponse(status_code=400, content=_capability_error_detail(e))
        except ValueError as e:
            logger.info("tool_chat rejected: %s", e)
            raise HTTPException(status_code=400, detail=str(e)) from e
        except Exception as e:
            logger.exception("tool_chat failed")
            raise HTTPException(status_code=500, detail="tool_chat failed") from e

    return router


def _capability_error_detail(error: CapabilityUnavailableError) -> dict[str, Any]:
    return {
        "code": "capability_unavailable",
        "capability": error.capability.value,
        "provider": error.provider,
        "model": error.model,
        "reason": error.reason or str(error),
    }


__all__ = ["create_llm_router"]
