"""The worker op that relays a status transition Rust committed to Python's listeners.

Communications and the held-wake replay are notified. The session manager's own notifier
stays silent, because the native side already dispatched the transition to the others.
"""

from __future__ import annotations

import logging
from datetime import datetime

logger = logging.getLogger(__name__)


async def session_status_transition(
    session_id: str,
    project_id: str,
    agent_run_id: str | None,
    status: str,
    transitioned_at: str,
    seq_num: int | None,
    source: str,
    session_ref: str | None,
) -> None:
    """Rebuild the committed transition and hand it once to replay and communications.

    The replay dispatches only after ``recovery.wake_replay_open`` has opened it. A native
    replay owner suppresses that op, so the two never replay the same wake.

    A manager failure reaches the caller as ``op_failed``; the session row is already
    committed, so nothing here can undo it. A replay failure is logged and does not
    withhold the communications notice.
    """
    from gobby.sessions.status_events import SessionStatusTransition
    from gobby.worker.gate import current_owner

    owner = current_owner()
    transition = SessionStatusTransition(
        session_id=session_id,
        project_id=project_id,
        agent_run_id=agent_run_id,
        status=status,
        transitioned_at=datetime.fromisoformat(transitioned_at),
        seq_num=seq_num,
        source=source,
        session_ref=session_ref,
    )
    replay = getattr(owner, "wake_replay_coordinator", None)
    if replay is not None:
        try:
            replay.on_status_transition(transition)
        except Exception:
            logger.warning("Wake replay failed for session %s", session_id, exc_info=True)
    manager = getattr(owner, "communications_manager", None)
    if manager is not None:
        await manager.handle_session_status_transition(transition)
