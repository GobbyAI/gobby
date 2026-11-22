"""Stop a harness daemon's process tree, front door first.

The native front door signals its backend group itself and keeps the backend runner unreaped
through its grace, so the stop signals the root only, waits for the runner to exit (gone or a
zombie), and then hard-kills the root and any recorded descendant still alive.
"""

from __future__ import annotations

DEFAULT_TIMEOUT_SECONDS = 20.0


def stop_daemon_tree(pid: int, *, timeout: float = DEFAULT_TIMEOUT_SECONDS) -> None:
    """Stop the process tree rooted at ``pid`` within about ``timeout`` seconds."""
    from tests.e2e import conftest as e2e

    e2e.terminate_process_tree(pid, timeout=timeout)
