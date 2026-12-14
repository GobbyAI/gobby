"""The worker ops the native message processor calls for the transcript mirror.

Each op resolves the communications manager from the worker's current owner, so the wire
never names an owner, and keeps the manager's call shape. Without a manager every op is a
no-op with a neutral answer, as the Python processor skips the mirror without one.
"""

from __future__ import annotations

import asyncio
from typing import TYPE_CHECKING

from gobby.communications import transcript_order
from gobby.worker.gate import current_owner

if TYPE_CHECKING:
    from gobby.communications.manager import CommunicationsManager


def _manager() -> CommunicationsManager | None:
    manager: CommunicationsManager | None = getattr(current_owner(), "communications_manager", None)
    return manager


async def mirror_session_message(
    session_id: str,
    message_id: str,
    content: str,
    metadata: dict[str, object] | None,
) -> None:
    manager = _manager()
    if manager is None:
        return
    await manager.mirror_session_message(session_id, message_id, content, metadata)


async def retry_transcript_deliveries(session_id: str) -> None:
    manager = _manager()
    if manager is None:
        return
    await manager.retry_transcript_deliveries(session_id)


async def transcript_mirror_start_offset(session_id: str) -> int:
    manager = _manager()
    if manager is None:
        return 0
    return manager.transcript_mirror_start_offset(session_id)


async def hold_transcript_message(
    session_id: str,
    message_id: str,
    content: str,
    metadata: dict[str, object],
) -> None:
    manager = _manager()
    if manager is None:
        return
    await transcript_order.hold_transcript_message(
        manager, session_id, message_id, content, metadata
    )


async def get_transcript_delivery(session_id: str, message_id: str) -> bool:
    """Whether the reply has its delivery row; the store read runs off the event loop."""
    manager = _manager()
    if manager is None:
        return False
    delivery = await asyncio.to_thread(manager.get_transcript_delivery, session_id, message_id)
    return delivery is not None
