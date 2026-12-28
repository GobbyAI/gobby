"""Live-wake orchestration for committed mailbox messages."""

from __future__ import annotations

import asyncio
import logging
import time
from typing import TYPE_CHECKING, Any, Protocol

if TYPE_CHECKING:
    from gobby.storage.inter_session_messages import InterSessionMessage
    from gobby.storage.sessions import SessionManager

logger = logging.getLogger(__name__)


class WakeDispatcherProtocol(Protocol):
    async def dispatch_live_wake(self, session_id: str) -> dict[str, Any]: ...


def _normalize_wake_result(
    session_manager: SessionManager,
    session_id: str,
    result: Any,
) -> dict[str, Any]:
    if isinstance(result, dict):
        normalized = dict(result)
    elif isinstance(result, BaseException):
        detail = str(result) or type(result).__name__
        normalized = {
            "session_id": session_id,
            "delivered": False,
            "method": None,
            "error": detail,
            "error_code": "wake_dispatch_failed",
            "error_message": detail,
        }
    else:
        normalized = {"session_id": session_id, "delivered": False, "method": None}
    session = session_manager.get(session_id)
    normalized.setdefault("session_id", session_id)
    normalized.setdefault("session_status", getattr(session, "status", None))
    return normalized


async def _wake_one(
    dispatcher: WakeDispatcherProtocol | None,
    session_id: str,
) -> dict[str, Any]:
    if dispatcher is None:
        return {
            "session_id": session_id,
            "delivered": False,
            "method": None,
            "error": "wake_dispatcher_unavailable",
            "error_code": "wake_dispatcher_unavailable",
            "error_message": "Wake dispatcher is unavailable",
        }
    try:
        from gobby.events.wake_batch import dispatch_mailbox_wake

        result = await dispatch_mailbox_wake(dispatcher, session_id)
    except asyncio.CancelledError:
        raise
    except Exception as exc:
        logger.warning(
            "Mailbox wake dispatch failed for session %s: %s",
            session_id,
            exc,
            exc_info=True,
        )
        return {
            "session_id": session_id,
            "delivered": False,
            "method": None,
            "error": str(exc),
            "error_code": "wake_dispatch_failed",
            "error_message": str(exc),
        }
    if isinstance(result, dict):
        return result
    return {"session_id": session_id, "delivered": False, "method": None}


async def _wake_many(
    dispatcher: WakeDispatcherProtocol | None,
    session_manager: SessionManager,
    session_ids: list[str],
) -> list[dict[str, Any]]:
    batch_wake = getattr(dispatcher, "dispatch_live_wakes", None)
    if len(session_ids) > 1 and callable(batch_wake):
        try:
            raw_results = await batch_wake(session_ids)
        except asyncio.CancelledError:
            raise
        except Exception as exc:
            logger.warning("Mailbox batch wake dispatch failed: %s", exc, exc_info=True)
            raw_results = [
                {
                    "session_id": session_id,
                    "delivered": False,
                    "method": None,
                    "error": str(exc),
                    "error_code": "wake_dispatch_failed",
                    "error_message": str(exc),
                }
                for session_id in session_ids
            ]
        if not isinstance(raw_results, list):
            raw_results = []
        by_session = {
            str(result.get("session_id")): result
            for result in raw_results
            if isinstance(result, dict) and result.get("session_id") is not None
        }
        return [
            _normalize_wake_result(
                session_manager,
                session_id,
                by_session.get(
                    session_id,
                    {
                        "session_id": session_id,
                        "delivered": False,
                        "method": None,
                        "error_code": "wake_result_missing",
                        "error_message": "Wake dispatcher returned no result",
                    },
                ),
            )
            for session_id in session_ids
        ]

    async with asyncio.TaskGroup() as group:
        wakes = [group.create_task(_wake_one(dispatcher, session_id)) for session_id in session_ids]
    return [
        _normalize_wake_result(session_manager, session_id, wake.result())
        for session_id, wake in zip(session_ids, wakes, strict=True)
    ]


async def dispatch_mailbox_wakes(
    dispatcher: WakeDispatcherProtocol | None,
    session_manager: SessionManager,
    messages: list[InterSessionMessage],
    session_ids: list[str],
) -> list[dict[str, Any]]:
    """Dispatch and correlate one live-wake outcome per committed message."""
    if len(messages) != len(session_ids):
        raise RuntimeError("Committed mailbox messages do not match resolved recipients")
    started = time.monotonic()
    logger.debug("Mailbox wake dispatch started: recipients=%d", len(session_ids))
    try:
        outcomes = await _wake_many(
            dispatcher,
            session_manager,
            session_ids,
        )
    except asyncio.CancelledError:
        logger.warning(
            "Mailbox wake dispatch cancelled: recipients=%d duration_ms=%.1f",
            len(session_ids),
            (time.monotonic() - started) * 1000,
        )
        raise
    duration_ms = (time.monotonic() - started) * 1000
    correlated: list[dict[str, Any]] = []
    for message, session_id, outcome in zip(messages, session_ids, outcomes, strict=True):
        item = {**outcome, "message_id": message.id}
        logger.info(
            "Mailbox wake dispatch: session=%s message=%s delivered=%s method=%s "
            "skipped=%s error_code=%s duration_ms=%.1f",
            session_id,
            message.id,
            item.get("delivered"),
            item.get("method"),
            item.get("skipped"),
            item.get("error_code"),
            duration_ms,
        )
        decline_reason = item.get("decline_reason")
        if isinstance(decline_reason, str) and decline_reason:
            level = logging.DEBUG if decline_reason == "session_active" else logging.INFO
            # A target gate refusal shares one code across several pane conditions;
            # its reason is the only record of which one withheld the wake.
            detail = item.get("reason")
            suffix = f" ({detail})" if isinstance(detail, str) and detail else ""
            logger.log(
                level,
                "mailbox wake declined for session %s message %s: %s%s",
                session_id,
                message.id,
                decline_reason,
                suffix,
            )
        correlated.append(item)
    return correlated
