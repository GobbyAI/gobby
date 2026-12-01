"""Automated memory surfacing tool registration."""

from __future__ import annotations

import asyncio
import logging
import time
from typing import TYPE_CHECKING, Any, Literal

from gobby.mcp_proxy.tools.internal import InternalToolRegistry
from gobby.mcp_proxy.tools.memory_session import resolve_session
from gobby.memory import stage_timing
from gobby.memory.prompt_triage import is_substantive_prompt
from gobby.memory.push_exclusion import PUSH_EXCLUDED_TAGS
from gobby.utils.assistant_text import assistant_text_tail

if TYPE_CHECKING:
    from collections.abc import Callable

    from gobby.memory.manager import MemoryManager
    from gobby.storage.sessions import SessionManager

logger = logging.getLogger(__name__)

# Equal to ``surface_min_score`` in tests/memory/fixtures/ranking_cohort.json:
# the floor on undecayed similarity the graded ranking cohort settled on.
SURFACE_MIN_SCORE = 0.65
# Five lines is what an unasked-for index can spend of an agent's attention.
SURFACE_LIMIT = 5
# The whole text reaches the vector leg verbatim; the cap only keeps a runaway
# payload out of the embedding request.
MAX_QUERY_CHARS = 2000
# A turn prompt shorter than this (a daemon wake, "go ahead") carries no intent
# worth an unasked-for index, so the turn trigger skips the search entirely.
TURN_MIN_PROMPT_WORDS = 6
SURFACE_CALLER = "memory.surface"

SurfaceTrigger = Literal["turn", "spawn_agent", "task", "handoff"]
# A recall at or over this wall time is logged at INFO with its stage breakdown;
# faster recalls log the same line at DEBUG.
_SLOW_RECALL_SECONDS = 1.0


def _empty(trigger: str) -> dict[str, Any]:
    return {"trigger": trigger, "count": 0, "memories": []}


def _log_recall_stages(
    trigger: str,
    total_seconds: float,
    timings: stage_timing.StageTimings,
) -> None:
    level = logging.INFO if total_seconds >= _SLOW_RECALL_SECONDS else logging.DEBUG
    logger.log(
        level,
        "memory recall trigger=%s total=%.0fms stages: %s",
        trigger,
        total_seconds * 1000,
        timings.render(),
    )


def _serialize(memory: Any) -> dict[str, Any]:
    memory_type = getattr(memory, "memory_type", None)
    return {
        "id": memory.id,
        "type": str(memory_type) if memory_type is not None else None,
        "search_via": getattr(memory, "search_via", None),
        "updated_at": getattr(memory, "updated_at", None),
        "content": memory.content,
        "rationale": getattr(memory, "rationale", None),
    }


def register_memory_surface_tools(
    registry: InternalToolRegistry,
    memory_manager: Callable[[], MemoryManager],
    *,
    session_manager: SessionManager | None,
) -> None:
    """Register automated memory surfacing without granting memory writes."""

    @registry.tool(
        name="surface_memories",
        description=(
            "Search project/global memories related to a block of text and return the ranked "
            "hits as a compact index. Built for rule-driven surfacing at a turn, an agent "
            "spawn, a task claim, or a handoff; review lessons are excluded because they have "
            "their own injection path. The turn trigger skips prompts under six words and "
            "searches the session's last assistant message instead when the prompt is "
            "missing or a longer prompt states no work. Never writes memories, and returns "
            "an empty result rather than failing the caller."
        ),
    )
    async def surface_memories(
        text: str,
        trigger: SurfaceTrigger,
        session_id: str,
    ) -> dict[str, Any]:
        started = time.perf_counter()
        with stage_timing.recording() as timings:
            try:
                return await _surface_memories(text, trigger, session_id)
            finally:
                _log_recall_stages(trigger, time.perf_counter() - started, timings)

    async def _surface_memories(
        text: str,
        trigger: SurfaceTrigger,
        session_id: str,
    ) -> dict[str, Any]:
        try:
            # Truncation is the only edit the text takes: the search service
            # embeds it verbatim, so trimming here would change the vector.
            query = text[:MAX_QUERY_CHARS]
            words = len(text.split())
            # The floor applies to short prompts only. A missing prompt (an
            # unreadable transcript yields "") still takes the fallback below.
            if trigger == "turn" and 0 < words < TURN_MIN_PROMPT_WORDS:
                return _empty(trigger)
            # A missing or non-substantive turn prompt still has an intent: the
            # one the agent stated in its own last message. That fallback needs
            # the session row, so the empty-text exit waits for it.
            fall_back = trigger == "turn" and not is_substantive_prompt(text)
            if session_manager is None or (not fall_back and not query.strip()):
                return _empty(trigger)

            resolved = await stage_timing.timed_await(
                "session_resolve", asyncio.to_thread(resolve_session, session_manager, session_id)
            )
            if resolved is None:
                return _empty(trigger)
            resolved_session_id, session = resolved
            project_id = getattr(session, "project_id", None)
            if not isinstance(project_id, str) or not project_id:
                return _empty(trigger)

            if fall_back:
                assistant_text = assistant_text_tail(
                    getattr(session, "last_assistant_content", None)
                )
                query = assistant_text[:MAX_QUERY_CHARS] if isinstance(assistant_text, str) else ""
                if not query.strip():
                    return _empty(trigger)

            manager = memory_manager()
            with stage_timing.timed("search"):
                memories = await manager.search_memories(
                    # The search service embeds ``embed_text`` and hands ``query``
                    # to the keyword leg; passing the same text keeps both verbatim.
                    query=query,
                    embed_text=query,
                    project_id=project_id,
                    limit=SURFACE_LIMIT,
                    tags_none=list(PUSH_EXCLUDED_TAGS),
                    min_score=SURFACE_MIN_SCORE,
                    session_id=resolved_session_id,
                    caller=SURFACE_CALLER,
                )
        except Exception:
            # Surfacing is unasked-for context; it never fails the caller's turn.
            logger.warning(
                "surface_memories failed for trigger %s, returning no memories",
                trigger,
                exc_info=True,
            )
            return _empty(trigger)

        serialized = [_serialize(memory) for memory in memories]
        return {
            "trigger": trigger,
            "count": len(serialized),
            "memories": serialized,
            # The delivery formatter owns the re-show horizon but has no config access.
            "reshow_after_injections": manager.config.index_reshow_after_injections,
        }
