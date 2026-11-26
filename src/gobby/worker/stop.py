"""Worker stop: Python's SIGTERM shutdown, armed when a marked worker reaches READY.

Before READY, SIGTERM keeps Python's default action, as in Python mode's create window. At
READY, ``serve_worker`` arms the stop: Python's signal handlers, one shutdown task and the event
that worker ops race their work against. This module is imported only by a marked worker.
"""

from __future__ import annotations

import asyncio
from collections.abc import Callable

__all__ = ["arm_stop", "shutdown_requested_event"]


def arm_stop(runner: object, frame_lock: asyncio.Lock, close_channel: Callable[[], None]) -> None:
    """Arm Python's SIGTERM shutdown for ``runner``; ``frame_lock`` guards each served frame.

    Signature only: the handler, the shutdown task and ``close_channel``'s call are not wired.
    """


def shutdown_requested_event(runner: object) -> asyncio.Event:
    """The event the armed SIGTERM handler sets for ``runner``.

    Signature only: the event is a fresh one that no handler sets.
    """
    return asyncio.Event()
