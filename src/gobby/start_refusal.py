"""The startup refusal, apart from the runner so a worker's boot can raise it unloaded."""

from __future__ import annotations


class StartRefusal(RuntimeError):
    """Deterministic startup refusal that needs operator recovery."""
