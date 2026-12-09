"""The worker op that tells communications about a status transition Rust committed.

Only communications is notified. The session manager's own notifier stays silent, because
the native side already dispatched the transition to every other listener.
"""

from __future__ import annotations

from datetime import datetime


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
    """Rebuild the committed transition and hand it to the communications manager once.

    A manager failure reaches the caller as ``op_failed``; the session row is already
    committed, so nothing here can undo it.
    """
    from gobby.sessions.status_events import SessionStatusTransition
    from gobby.worker.gate import current_owner

    manager = getattr(current_owner(), "communications_manager", None)
    if manager is None:
        return
    await manager.handle_session_status_transition(
        SessionStatusTransition(
            session_id=session_id,
            project_id=project_id,
            agent_run_id=agent_run_id,
            status=status,
            transitioned_at=datetime.fromisoformat(transitioned_at),
            seq_num=seq_num,
            source=source,
            session_ref=session_ref,
        )
    )
