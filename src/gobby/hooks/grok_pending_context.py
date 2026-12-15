"""Durable context delivery for Grok's active hook channels."""

from __future__ import annotations

import json
import logging
import time
from collections.abc import Callable, Sequence
from dataclasses import dataclass, field
from pathlib import Path
from typing import TYPE_CHECKING, Any, Literal, NotRequired, Protocol, TypedDict

from gobby.cli.utils import get_gobby_home
from gobby.hooks.envelope_dedupe import envelope_terminal_response
from gobby.hooks.events import (
    CONTEXT_SEPARATOR,
    ContextPart,
    HookEvent,
    HookEventType,
    HookResponse,
    SessionSource,
    provider_session_id,
)
from gobby.hooks.pending_messages import render_pending_messages
from gobby.hooks.receipt_effects import (
    STAGED_EFFECTS_FIELD,
    merge_staged_payloads,
    peek_worker_staging,
    record_worker_staging,
    take_worker_staging,
)
from gobby.hooks.session_types import HookSessionManager, has_prior_session_activity
from gobby.skills.formatting import skill_fetch_directive
from gobby.workflows.state_manager import SessionVariableManager

if TYPE_CHECKING:
    from gobby.storage.inter_session_messages import InterSessionMessageManager

logger = logging.getLogger(__name__)

BRIEFING_VARIABLE = "grok_pending_briefing"
TURN_CONTEXT_VARIABLE = "grok_pending_turn_context"
DELIVERY_VARIABLE = "grok_pending_delivery"
PLAN_DELIVERED = "plan_skill_directive_delivered"

BRIEFING_MAX_COMPONENTS = 64
P2P_MAX_PER_SELECTION = 16
TURN_CONTEXT_MAX_COMPONENTS = 32
TURN_CONTEXT_MAX_TOTAL_BYTES = 16_384
TURN_CONTEXT_MAX_COMPONENT_BYTES = 8_192
GROK_DELIVERY_RETENTION_SECONDS = 3_600.0


class PendingContextComponent(TypedDict):
    """One independently deduplicated pending context fragment."""

    id: str
    text: str
    message_ids: list[str]
    staged_effects: NotRequired[dict[str, Any]]
    plan_directive: NotRequired[str]
    # Labeled contributors whose separator join equals ``text``.
    parts: NotRequired[list[ContextPart]]


class PendingContextHandler(Protocol):
    """Hook-manager surface required by pending-context operations."""

    _session_manager: HookSessionManager
    _inter_session_msg_manager: InterSessionMessageManager | None


class PendingDelivery(TypedDict):
    """Briefing components claimed by one durable hook envelope."""

    envelope_id: str
    components: list[PendingContextComponent]


@dataclass(frozen=True)
class _FlushPlan:
    kind: Literal["pretool_context", "stop_briefing", "stop_turn", "drop"]
    context_parts: list[ContextPart] = field(default_factory=list)
    staged_effects: dict[str, Any] | None = None


def _platform_session_id(event: HookEvent) -> str | None:
    value = event.metadata.get("_platform_session_id")
    return value if isinstance(value, str) and value else None


def _source_envelope_id(event: HookEvent) -> str | None:
    value = event.data.get("source_event_id")
    return value if isinstance(value, str) and value else None


def _response_parts(response: HookResponse) -> list[ContextPart]:
    parts = [(label, text.strip()) for label, text in response.context_contributors()]
    if isinstance(response.system_message, str):
        parts.append(("system_message", response.system_message.strip()))
    return [(label, text) for label, text in parts if text]


def _stored_parts(value: object, text: str) -> list[ContextPart] | None:
    if not isinstance(value, list):
        return None
    parts: list[ContextPart] = []
    for item in value:
        if not (
            isinstance(item, list | tuple)
            and len(item) == 2
            and isinstance(item[0], str)
            and isinstance(item[1], str)
        ):
            return None
        parts.append((item[0], item[1]))
    return parts if CONTEXT_SEPARATOR.join(part for _, part in parts) == text else None


def _components(value: object) -> list[PendingContextComponent]:
    if not isinstance(value, list):
        return []
    result: list[PendingContextComponent] = []
    for item in value:
        if not isinstance(item, dict):
            continue
        component_id = item.get("id")
        text = item.get("text")
        raw_message_ids = item.get("message_ids", [])
        if not isinstance(component_id, str) or not isinstance(text, str):
            continue
        if not isinstance(raw_message_ids, list) or not all(
            isinstance(message_id, str) for message_id in raw_message_ids
        ):
            continue
        result.append(
            {
                "id": component_id,
                "text": text,
                "message_ids": list(raw_message_ids),
            }
        )
        staged = item.get("staged_effects")
        if isinstance(staged, dict) and staged:
            result[-1]["staged_effects"] = staged
        directive = item.get("plan_directive")
        if isinstance(directive, str) and directive:
            result[-1]["plan_directive"] = directive
        parts = _stored_parts(item.get("parts"), text)
        if parts:
            result[-1]["parts"] = parts
    return result


def _delivery(value: object) -> PendingDelivery | None:
    if not isinstance(value, dict):
        return None
    envelope_id = value.get("envelope_id")
    components = _components(value.get("components"))
    if not isinstance(envelope_id, str) or not envelope_id or not components:
        return None
    return {"envelope_id": envelope_id, "components": components}


def _serialized_size(value: object) -> int:
    return len(json.dumps(value, ensure_ascii=False, separators=(",", ":")).encode("utf-8"))


def _budget_view(component: PendingContextComponent) -> dict[str, Any]:
    # ``parts`` repeats ``text`` with labels; budgets count the text once.
    return {key: value for key, value in component.items() if key != "parts"}


def _next_context_id(components: list[PendingContextComponent], envelope_id: str) -> str:
    prefix = f"ctx:{envelope_id}:"
    indices = [
        int(component["id"][len(prefix) :])
        for component in components
        if component["id"].startswith(prefix) and component["id"][len(prefix) :].isdigit()
    ]
    return f"{prefix}{max(indices, default=0) + 1}"


def _briefing_component_id(event: HookEvent, session_id: str) -> str:
    envelope_id = _source_envelope_id(event) or "direct"
    if event.metadata.get("_session_just_materialized"):
        return f"startup:{session_id}"
    if event.event_type == HookEventType.SESSION_START:
        return f"session_start:{envelope_id}"
    return f"turn:{envelope_id}"


def _component_parts(components: Sequence[PendingContextComponent]) -> list[ContextPart]:
    parts: list[ContextPart] = []
    for component in components:
        if component["text"]:
            parts.extend(component.get("parts") or [(component["id"], component["text"])])
    return parts


def _keep_first_directive(text: str, directive: str, keep: bool) -> str:
    before, _, after = text.partition(directive)
    return before + (directive if keep else "") + after.replace(directive, "")


def _plan_directive() -> str:
    return skill_fetch_directive("gobby:references/plan/overview.md")


def _is_plan_contributor(label: str, text: str, directive: str) -> bool:
    return label.startswith("skill:") and text == directive


def _plan_origin(component_id: str) -> str:
    if not component_id.startswith("page:"):
        return component_id
    length, _, tail = component_id[5:].encode().partition(b":")
    try:
        end = int(length)
        number, total = tail[end + 1 :].split(b":", 1)
        if end >= 0 and tail[end : end + 1] == b":" and 1 <= int(number) <= int(total) > 1:
            return tail[:end].decode()
    except ValueError:
        pass
    return component_id


def _clear_staged_plan_flag(component: PendingContextComponent) -> None:
    effects = component.get("staged_effects", {})
    updates = effects.get("session_variables")
    if isinstance(updates, dict) and PLAN_DELIVERED in updates:
        updated_effects = dict(effects)
        updates = dict(updates)
        updates.pop(PLAN_DELIVERED)
        if updates:
            updated_effects["session_variables"] = updates
        else:
            updated_effects.pop("session_variables")
        component["staged_effects"] = updated_effects


def _filter_plan_directives(
    briefing: list[PendingContextComponent], variables: dict[str, Any]
) -> None:
    needs_plan = bool(variables.get("plan_mode")) and not variables.get(PLAN_DELIVERED)
    keep_origin = None
    kept_contributor = False
    legacy_directive = _plan_directive()
    for component in briefing:
        directive = component.get("plan_directive")
        if directive:
            origin = _plan_origin(component["id"])
            if needs_plan:
                keep_origin = origin
                needs_plan = False
            keep = keep_origin == origin
            rewritten = []
            for label, part in component.get("parts", []):
                if _is_plan_contributor(label, part, directive):
                    if not keep or kept_contributor:
                        continue
                    kept_contributor = True
                rewritten.append((label, part))
            if "parts" in component:
                component["parts"] = rewritten
                component["text"] = CONTEXT_SEPARATOR.join(part for _, part in rewritten)
            if not keep:
                component.pop("plan_directive")
                _clear_staged_plan_flag(component)
            continue

        # Pending rows created before the marker was added still use the Python
        # flush path until the activation check confirms that they are drained.
        effects = component.get("staged_effects", {})
        updates = effects.get("session_variables", {})
        if not isinstance(updates, dict) or not updates.get(PLAN_DELIVERED):
            continue
        if legacy_directive not in component["text"]:
            continue
        if "parts" in component:
            keep = needs_plan
            rewritten = []
            for label, part in component["parts"]:
                if legacy_directive in part:
                    part = _keep_first_directive(part, legacy_directive, keep)
                    keep = False
                if part.strip():
                    rewritten.append((label, part))
            component["parts"] = rewritten
            component["text"] = CONTEXT_SEPARATOR.join(part for _, part in rewritten)
        else:
            component["text"] = _keep_first_directive(
                component["text"], legacy_directive, needs_plan
            )
        if not needs_plan:
            _clear_staged_plan_flag(component)
        needs_plan = False


def _inbox_path(envelope_id: str) -> Path:
    return get_gobby_home() / "hooks" / "inbox" / f"{envelope_id}.json"


def mark_briefing_turn(handler: PendingContextHandler, event: HookEvent) -> None:
    """Classify first and continuation Grok prompts before rules render context."""
    if event.source != SessionSource.GROK or event.event_type != HookEventType.BEFORE_AGENT:
        return
    session_id = _platform_session_id(event)
    if session_id is None:
        return
    session = handler._session_manager.get(session_id)
    if not has_prior_session_activity(session):
        event.metadata["_grok_briefing_turn"] = True


def clear_queued_context(session_manager: object | None, session_id: str | None) -> None:
    """Drop undelivered Grok briefing, turn-context, and in-flight delivery.

    Compact and session-start start a new context epoch. Stale injects — especially
    strong compact-pressure copy queued before occupancy dropped — must not flush
    as PreToolUse denies on the continuation.
    """
    if session_manager is None or not session_id:
        return
    db = getattr(session_manager, "db", None)
    if db is None:
        return

    def mutate(variables: dict[str, Any]) -> tuple[None, bool]:
        changed = False
        if _components(variables.get(BRIEFING_VARIABLE)):
            variables[BRIEFING_VARIABLE] = []
            changed = True
        if _components(variables.get(TURN_CONTEXT_VARIABLE)):
            variables[TURN_CONTEXT_VARIABLE] = []
            changed = True
        if _delivery(variables.get(DELIVERY_VARIABLE)) is not None:
            variables[DELIVERY_VARIABLE] = None
            changed = True
        return None, changed

    try:
        SessionVariableManager(db)._mutate_variables(
            session_id,
            mutate,
            keys=(BRIEFING_VARIABLE, TURN_CONTEXT_VARIABLE, DELIVERY_VARIABLE),
        )
    except Exception:
        logger.debug(
            "Skipping queued Grok context clear: session=%s",
            session_id,
            exc_info=True,
        )


def stash_response(
    handler: PendingContextHandler,
    event: HookEvent,
    response: HookResponse,
) -> None:
    """Move passive Grok response text into its durable pending buffers."""
    if event.source != SessionSource.GROK:
        return
    parts = _response_parts(response)
    text = CONTEXT_SEPARATOR.join(part for _, part in parts)
    session_id = _platform_session_id(event)
    if not text or session_id is None:
        return

    variable_manager = SessionVariableManager(handler._session_manager.db)
    staged = response.metadata.get(STAGED_EFFECTS_FIELD)
    staged = merge_staged_payloads(
        staged if isinstance(staged, dict) else {}, peek_worker_staging()
    )
    updates = staged.get("session_variables")
    directive = (
        _plan_directive() if isinstance(updates, dict) and updates.get(PLAN_DELIVERED) else ""
    )
    is_briefing = bool(
        event.event_type == HookEventType.SESSION_START
        or event.metadata.get("_session_just_materialized")
        or event.metadata.get("_grok_briefing_turn")
        or staged
    )

    def mutate(variables: dict[str, Any]) -> tuple[None, bool]:
        variable = BRIEFING_VARIABLE if is_briefing else TURN_CONTEXT_VARIABLE
        components = _components(variables.get(variable))
        if staged and any(
            component.get("staged_effects") == staged and component["text"] == text
            for component in components
        ):
            return None, False
        if is_briefing:
            component_id = _briefing_component_id(event, session_id)
        else:
            component_id = _next_context_id(
                components,
                _source_envelope_id(event) or "direct",
            )
        if any(component["id"] == component_id for component in components):
            return None, False

        component: PendingContextComponent = {
            "id": component_id,
            "text": text,
            "message_ids": [],
            "parts": parts,
        }
        if staged:
            component["staged_effects"] = staged
        if directive and any(_is_plan_contributor(label, part, directive) for label, part in parts):
            component["plan_directive"] = directive
        if is_briefing:
            if len(components) >= BRIEFING_MAX_COMPONENTS:
                logger.error(
                    "Dropping Grok briefing component after defensive cap: session=%s id=%s",
                    session_id,
                    component_id,
                )
                return None, False
            components.append(component)
        else:
            if _serialized_size(_budget_view(component)) > TURN_CONTEXT_MAX_COMPONENT_BYTES:
                logger.debug(
                    "Dropping oversized Grok turn-context component: session=%s id=%s",
                    session_id,
                    component_id,
                )
                return None, False
            components.append(component)
            while (
                len(components) > TURN_CONTEXT_MAX_COMPONENTS
                or _serialized_size([_budget_view(item) for item in components])
                > TURN_CONTEXT_MAX_TOTAL_BYTES
            ):
                dropped = components.pop(0)
                logger.debug(
                    "Dropping oldest Grok turn-context component: session=%s id=%s",
                    session_id,
                    dropped["id"],
                )
        variables[variable] = components
        return None, True

    variable_manager._mutate_variables(
        session_id,
        mutate,
        keys=(BRIEFING_VARIABLE if is_briefing else TURN_CONTEXT_VARIABLE,),
    )
    # Passive-hook stdout is discarded by Grok. Move the effects with its text
    # so the prompt receipt cannot acknowledge an undelivered directive.
    response.metadata.pop(STAGED_EFFECTS_FIELD, None)
    take_worker_staging()
    response.context = None
    response.system_message = None


def enqueue_pending_messages(
    session_manager: HookSessionManager,
    session_id: str,
    messages: Sequence[Any],
    resolve_sender: Callable[[str | None], str],
) -> None:
    """Queue bounded inter-session messages without acknowledging delivery."""
    # Storage order; the rest waits for the next selection after acknowledgment.
    messages = list(messages)[:P2P_MAX_PER_SELECTION]
    rendered = render_pending_messages(messages, resolve_sender=resolve_sender)
    represented_ids = set(rendered.represented_message_ids)
    if not represented_ids:
        return

    components: list[PendingContextComponent] = []
    for message in messages:
        message_id = str(getattr(message, "id", "") or "")
        if message_id not in represented_ids:
            continue
        single = render_pending_messages([message], resolve_sender=resolve_sender)
        if single.context:
            components.append(
                {
                    "id": f"p2p:{message_id}",
                    "text": single.context,
                    "message_ids": [message_id],
                }
            )
    if not components:
        return

    def mutate(variables: dict[str, Any]) -> tuple[None, bool]:
        queued = _components(variables.get(BRIEFING_VARIABLE))
        claimed = _delivery(variables.get(DELIVERY_VARIABLE))
        known_ids = {component["id"] for component in queued}
        if claimed:
            known_ids.update(component["id"] for component in claimed["components"])
        additions = [component for component in components if component["id"] not in known_ids]
        if not additions:
            return None, False
        available = BRIEFING_MAX_COMPONENTS - len(queued)
        if available <= 0:
            logger.error(
                "Dropping Grok message components after defensive briefing cap: session=%s",
                session_id,
            )
            return None, False
        if len(additions) > available:
            logger.error(
                "Dropping %s Grok message components after defensive briefing cap: session=%s",
                len(additions) - available,
                session_id,
            )
        queued.extend(additions[:available])
        variables[BRIEFING_VARIABLE] = queued
        return None, True

    SessionVariableManager(session_manager.db)._mutate_variables(
        session_id,
        mutate,
        keys=(BRIEFING_VARIABLE, DELIVERY_VARIABLE),
    )


def settle_delivery(handler: PendingContextHandler, event: HookEvent) -> None:
    """Settle a previous envelope claim before processing the current hook."""
    if event.source != SessionSource.GROK:
        return
    session_id = _platform_session_id(event)
    if session_id is None:
        return
    current_envelope_id = _source_envelope_id(event)

    def mutate(variables: dict[str, Any]) -> tuple[list[str], bool]:
        delivery = _delivery(variables.get(DELIVERY_VARIABLE))
        if delivery is None or delivery["envelope_id"] == current_envelope_id:
            return [], False

        claimed = delivery["components"]
        path = _inbox_path(delivery["envelope_id"])
        try:
            path.unlink()
        except FileNotFoundError:
            variables.pop(DELIVERY_VARIABLE, None)
            message_ids = [
                message_id for component in claimed for message_id in component["message_ids"]
            ]
            return message_ids, True
        except OSError:
            logger.warning(
                "Failed to reclaim undelivered Grok envelope %s",
                path,
                exc_info=True,
            )
            return [], False

        queued = _components(variables.get(BRIEFING_VARIABLE))
        claimed_ids = {component["id"] for component in claimed}
        variables[BRIEFING_VARIABLE] = claimed + [
            component for component in queued if component["id"] not in claimed_ids
        ]
        variables.pop(DELIVERY_VARIABLE, None)
        return [], True

    message_ids = SessionVariableManager(handler._session_manager.db)._mutate_variables(
        session_id,
        mutate,
        keys=(BRIEFING_VARIABLE, DELIVERY_VARIABLE),
    )
    if not message_ids or handler._inter_session_msg_manager is None:
        return
    try:
        handler._inter_session_msg_manager.mark_delivered_batch(message_ids, session_id)
    except Exception:
        logger.warning(
            "Failed to acknowledge Grok inter-session messages; they remain selectable",
            exc_info=True,
        )


def _flush_plan(
    variables: dict[str, Any],
    event: HookEvent,
    response: HookResponse,
) -> tuple[_FlushPlan | None, bool]:
    if _delivery(variables.get(DELIVERY_VARIABLE)) is not None:
        return None, False

    briefing = _components(variables.get(BRIEFING_VARIABLE))
    turn_context = _components(variables.get(TURN_CONTEXT_VARIABLE))
    _filter_plan_directives(briefing, variables)
    remaining = [
        component
        for component in briefing
        if component["text"].strip()
        or component["message_ids"]
        or any(
            value
            for key, value in component.get("staged_effects", {}).items()
            if key != "session_id"
        )
    ]
    changed = remaining != _components(variables.get(BRIEFING_VARIABLE))
    if changed:
        variables[BRIEFING_VARIABLE] = remaining
    briefing = remaining
    staged: dict[str, Any] = {}
    for component in briefing:
        staged = merge_staged_payloads(staged, component.get("staged_effects", {}))
    is_pretool = event.event_type == HookEventType.BEFORE_TOOL
    is_stop = event.event_type in {HookEventType.STOP, HookEventType.SUBAGENT_STOP}
    if not is_pretool and not is_stop:
        return None, changed

    # Grok reads only the top-level decision; a bare permission_decision is not a gate.
    real_gate = response.decision in {"block", "deny"}
    envelope_id = _source_envelope_id(event)
    if is_pretool:
        # Grok clips a denied call's reason to ~256 characters and drops its
        # additionalContext, so pending text waits for an allowed call.
        denied = real_gate or response.permission_decision == "deny"
        if denied or not (briefing or turn_context):
            return None, changed
        if envelope_id and envelope_id.startswith("live-"):
            components = [*briefing, *turn_context]
            staged["grok_context_ids"] = [item["id"] for item in components]
            messages = [mid for item in briefing for mid in item["message_ids"]]
            if messages:
                staged = merge_staged_payloads(
                    staged,
                    {
                        "pending_message_ids": messages,
                        "pending_message_session_id": _platform_session_id(event),
                    },
                )
            return _FlushPlan(
                "pretool_context", context_parts=_component_parts(components), staged_effects=staged
            ), changed
        if envelope_id is None or envelope_terminal_response(envelope_id) is not None:
            return None, changed
        if briefing:
            variables[DELIVERY_VARIABLE] = {
                "envelope_id": envelope_id,
                "components": briefing,
            }
            variables[BRIEFING_VARIABLE] = []
        variables[TURN_CONTEXT_VARIABLE] = []
        return (
            _FlushPlan(
                "pretool_context",
                context_parts=_component_parts([*briefing, *turn_context]),
                staged_effects=staged,
            ),
            True,
        )

    if briefing:
        if envelope_id is None or envelope_terminal_response(envelope_id) is not None:
            return None, changed
        variables[DELIVERY_VARIABLE] = {
            "envelope_id": envelope_id,
            "components": briefing,
        }
        variables[BRIEFING_VARIABLE] = []
        variables[TURN_CONTEXT_VARIABLE] = []
        return (
            _FlushPlan(
                "stop_briefing",
                context_parts=_component_parts([*briefing, *turn_context]),
                staged_effects=staged,
            ),
            True,
        )

    if not turn_context:
        return None, changed
    variables[TURN_CONTEXT_VARIABLE] = []
    if real_gate:
        return _FlushPlan("stop_turn", context_parts=_component_parts(turn_context)), True
    return _FlushPlan("drop"), True


def acknowledge_context(
    manager: SessionVariableManager, session_id: str, component_ids: set[str]
) -> None:
    """Remove only the Grok components represented in this acknowledged response."""

    def mutate(variables: dict[str, Any]) -> tuple[None, bool]:
        changed = False
        for key in (BRIEFING_VARIABLE, TURN_CONTEXT_VARIABLE):
            queued = _components(variables.get(key))
            retained = [item for item in queued if item["id"] not in component_ids]
            if len(retained) != len(queued):
                variables[key] = retained
                changed = True
        return None, changed

    manager._mutate_variables(session_id, mutate, keys=(BRIEFING_VARIABLE, TURN_CONTEXT_VARIABLE))


def flush_response(
    handler: PendingContextHandler,
    event: HookEvent,
    response: HookResponse,
) -> None:
    """Deliver pending Grok context through allowed PreToolUse calls or Stop gates."""
    if event.source != SessionSource.GROK:
        return
    session_id = _platform_session_id(event)
    if session_id is None:
        return
    if event.event_type == HookEventType.BEFORE_TOOL:
        # stash_response already queued this call's own text; only a flush plan
        # puts pending text on the wire.
        response.context = None
    plan = SessionVariableManager(handler._session_manager.db)._mutate_variables(
        session_id,
        lambda variables: _flush_plan(variables, event, response),
        keys=(
            BRIEFING_VARIABLE,
            TURN_CONTEXT_VARIABLE,
            DELIVERY_VARIABLE,
            "plan_mode",
            PLAN_DELIVERED,
        ),
    )
    if plan is None or plan.kind == "drop":
        if plan is not None:
            logger.debug("Dropping Grok turn-context on allowing Stop: session=%s", session_id)
        return

    if plan.staged_effects:
        existing = response.metadata.get(STAGED_EFFECTS_FIELD)
        response.metadata[STAGED_EFFECTS_FIELD] = merge_staged_payloads(
            existing if isinstance(existing, dict) else {}, plan.staged_effects
        )
        record_worker_staging(plan.staged_effects)

    response.context = None
    response.add_context(*plan.context_parts)


def process_response(
    handler: PendingContextHandler,
    event: HookEvent,
    response: HookResponse,
) -> None:
    """Settle, stash, and flush pending context for one Grok hook response."""
    if event.source != SessionSource.GROK:
        return
    try:
        settle_delivery(handler, event)
        stash_response(handler, event, response)
        flush_response(handler, event, response)
    finally:
        event.metadata.pop("_session_just_materialized", None)
        event.metadata.pop("_grok_briefing_turn", None)


def _envelope_session_id(
    handler: PendingContextHandler,
    envelope: dict[str, Any],
    *,
    machine_id: str | None = None,
) -> str | None:
    headers = envelope.get("headers")
    if isinstance(headers, dict):
        candidate = headers.get("X-Gobby-Session-Id")
        if isinstance(candidate, str) and candidate:
            session = handler._session_manager.get(candidate)
            if session is not None:
                return candidate if machine_id is None or session.machine_id == machine_id else None

    external_id = provider_session_id(envelope.get("input_data"))
    if not external_id:
        return None
    project_id = headers.get("X-Gobby-Project-Id") if isinstance(headers, dict) else None
    source = envelope.get("source")
    if source != "grok":
        return None
    session = handler._session_manager.find_by_external_id(
        external_id,
        project_id if isinstance(project_id, str) else None,
        source,
    )
    if session is None or (machine_id is not None and session.machine_id != machine_id):
        return None
    return str(session.id)


def decide_pending_inbox_envelope(
    handler: PendingContextHandler,
    envelope_id: str,
    envelope: dict[str, Any],
    *,
    age_seconds: float,
    machine_id: str | None = None,
) -> Literal["retain", "requeued"] | None:
    """Decide pending delivery from hub state without touching a spool file."""
    session_id = _envelope_session_id(handler, envelope, machine_id=machine_id)
    if session_id is None:
        return None
    variable_manager = SessionVariableManager(handler._session_manager.db)
    delivery = _delivery(
        variable_manager.get_variable_subset(session_id, (DELIVERY_VARIABLE,)).get(
            DELIVERY_VARIABLE
        )
    )
    if delivery is None or delivery["envelope_id"] != envelope_id:
        return None
    if age_seconds < GROK_DELIVERY_RETENTION_SECONDS:
        return "retain"

    def mutate(variables: dict[str, Any]) -> tuple[bool, bool]:
        current = _delivery(variables.get(DELIVERY_VARIABLE))
        if current is None or current["envelope_id"] != envelope_id:
            return False, False
        queued = _components(variables.get(BRIEFING_VARIABLE))
        claimed_ids = {component["id"] for component in current["components"]}
        variables[BRIEFING_VARIABLE] = current["components"] + [
            component for component in queued if component["id"] not in claimed_ids
        ]
        variables.pop(DELIVERY_VARIABLE, None)
        return True, True

    if not variable_manager._mutate_variables(
        session_id,
        mutate,
        keys=(BRIEFING_VARIABLE, DELIVERY_VARIABLE),
    ):
        return None
    logger.warning(
        "Requeued expired Grok pending delivery: session=%s envelope=%s",
        session_id,
        envelope_id,
    )
    return "requeued"


def handle_ack_pending_inbox_envelope(
    handler: PendingContextHandler,
    envelope_id: str,
    envelope: dict[str, Any],
    path: Path,
    *,
    remove_marker: Callable[[str], object],
    remove_file: Callable[[], None] | None = None,
) -> bool:
    """Apply the file effects of the shared hub pending-delivery decision."""
    try:
        age_seconds = max(0.0, time.time() - path.stat().st_mtime)
    except FileNotFoundError:
        age_seconds = 0.0
    decision = decide_pending_inbox_envelope(
        handler, envelope_id, envelope, age_seconds=age_seconds
    )
    if decision == "requeued":
        if remove_file is None:
            path.unlink(missing_ok=True)
        else:
            remove_file()
        remove_marker(envelope_id)
    return decision is not None
