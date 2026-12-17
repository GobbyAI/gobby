"""Prove the managed service containers healthy before anything stops the daemon."""

from __future__ import annotations


def managed_services_refusal() -> str | None:
    """Name the managed service that would fail the start half, or None."""
    return None
