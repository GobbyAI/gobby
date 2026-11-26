"""Worker ops for the Rust-mode daemon lifecycle: the DAEMON BACK notice.

Each op races its work against the worker's shutdown request, so a SIGTERM frees the serial
facade's frame at once and Python's shutdown sequence keeps its whole budget. Domain imports
happen at call time inside each op.
"""

from __future__ import annotations

__all__ = ["restart_notice"]


async def restart_notice(notice: str, timeout_seconds: str) -> dict[str, bool] | None:
    """Send DAEMON BACK through Python's mailbox within the caller's budget, capped at 4.5 s.

    ``timeout_seconds`` arrives as decimal text, because the worker decoders have no float
    spec. Signature only: nothing is sent.
    """
    del notice, timeout_seconds
    return None
