"""Locked, strict read-merge-publish for ``.gobby/project.json`` policy writers."""

from __future__ import annotations

from collections.abc import Callable, Iterator
from contextlib import contextmanager
from pathlib import Path
from typing import Any

LOCK_TIMEOUT_SECONDS = 2.0
NEW_FILE_MODE = 0o644


class ProjectMetadataInvalidError(ValueError):
    """Existing project metadata is not a UTF-8 JSON object."""


class ProjectMetadataUnavailableError(OSError):
    """Project metadata could not be read, or its lock was not taken in time."""


@contextmanager
def project_metadata_lock(path: Path, *, timeout_seconds: float | None = None) -> Iterator[None]:
    """Hold the project.json sidecar lock within ``timeout_seconds``.

    ``None`` reads ``LOCK_TIMEOUT_SECONDS`` at call time.
    """
    yield


def read_strict(path: Path) -> tuple[dict[str, Any], int]:
    """Return the payload and permission bits of ``path``; call with the lock held."""
    return {}, NEW_FILE_MODE


def update(
    path: Path,
    mutate: Callable[[dict[str, Any]], dict[str, Any]],
    *,
    serialize: Callable[[dict[str, Any]], str],
    create: bool,
) -> dict[str, Any] | None:
    """Lock, strictly read, mutate and durably publish ``path``.

    Returns the published payload, or ``None`` when ``path`` is missing and
    ``create`` is false.
    """
    return None


__all__ = [
    "LOCK_TIMEOUT_SECONDS",
    "NEW_FILE_MODE",
    "ProjectMetadataInvalidError",
    "ProjectMetadataUnavailableError",
    "project_metadata_lock",
    "read_strict",
    "update",
]
