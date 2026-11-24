"""Locked, strict read-merge-publish for ``.gobby/project.json`` policy writers."""

from __future__ import annotations

import json
import os
import stat
from collections.abc import Callable, Iterator
from contextlib import ExitStack, contextmanager
from pathlib import Path
from typing import Any

from gobby.utils.durable_file import durable_replace_text, exclusive_file_lock

LOCK_TIMEOUT_SECONDS = 2.0
NEW_FILE_MODE = 0o644


class ProjectMetadataInvalidError(ValueError):
    """Existing project metadata is not a UTF-8 JSON object."""


class ProjectMetadataUnavailableError(OSError):
    """Project metadata could not be read, or its lock was not taken in time."""


@contextmanager
def project_metadata_lock(path: Path, *, timeout_seconds: float | None = None) -> Iterator[None]:
    """Hold the project.json sidecar lock within ``timeout_seconds``.

    ``None`` reads ``LOCK_TIMEOUT_SECONDS`` at call time. Only a failure to take
    the lock becomes ``ProjectMetadataUnavailableError``; errors raised while the
    lock is held propagate unchanged.
    """
    deadline = LOCK_TIMEOUT_SECONDS if timeout_seconds is None else timeout_seconds
    with ExitStack() as stack:
        try:
            stack.enter_context(exclusive_file_lock(path, timeout_seconds=deadline))
        except OSError as exc:
            raise ProjectMetadataUnavailableError(
                f"Project metadata lock for {path} was not acquired: {exc}"
            ) from exc
        yield


def read_strict(path: Path) -> tuple[dict[str, Any], int]:
    """Return the payload and permission bits of ``path``; call with the lock held."""
    try:
        with path.open("rb") as handle:
            mode = stat.S_IMODE(os.fstat(handle.fileno()).st_mode)
            content = handle.read()
    except OSError as exc:
        raise ProjectMetadataUnavailableError(
            f"Project metadata at {path} could not be read: {exc}"
        ) from exc
    try:
        payload = json.loads(content.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError, RecursionError) as exc:
        raise ProjectMetadataInvalidError(
            f"Project metadata at {path} is not valid UTF-8 JSON: {exc}"
        ) from exc
    if not isinstance(payload, dict):
        raise ProjectMetadataInvalidError(
            f"Project metadata at {path} is not a JSON object (found {type(payload).__name__})"
        )
    return payload, mode


def update(
    path: Path,
    mutate: Callable[[dict[str, Any]], dict[str, Any] | None],
    *,
    serialize: Callable[[dict[str, Any]], str],
    create: bool,
) -> dict[str, Any] | None:
    """Lock, strictly read, mutate and durably publish ``path``.

    Returns the published payload, or ``None`` when ``path`` is missing and
    ``create`` is false, or when ``mutate`` returns ``None`` (nothing to publish).
    An existing file keeps its permission bits; a created one gets ``NEW_FILE_MODE``.
    """
    if not create and not path.exists():
        return None
    with project_metadata_lock(path):
        if path.exists() or path.is_symlink():
            payload, mode = read_strict(path)
        elif create:
            payload, mode = {}, NEW_FILE_MODE
        else:
            return None
        updated = mutate(payload)
        if updated is None:
            return None
        durable_replace_text(path, serialize(updated), mode=mode)
        return updated


def sorted_json_lines(payload: dict[str, Any]) -> str:
    """Serialize a policy payload the way the library savers always have."""
    return f"{json.dumps(payload, indent=2, sort_keys=True)}\n"


__all__ = [
    "LOCK_TIMEOUT_SECONDS",
    "NEW_FILE_MODE",
    "ProjectMetadataInvalidError",
    "ProjectMetadataUnavailableError",
    "project_metadata_lock",
    "read_strict",
    "sorted_json_lines",
    "update",
]
