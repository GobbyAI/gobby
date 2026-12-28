"""Refresh paths for a native landing while the Python worker owns Code Index."""

from __future__ import annotations

import asyncio
import json
import re
from pathlib import Path, PurePath
from typing import TYPE_CHECKING
from uuid import UUID

from gobby.releases.activation import project_checkout_root
from gobby.tasks.land_commit import queue_landed_paths, refresh_landed_paths
from gobby.worker.gate import current_owner

if TYPE_CHECKING:
    from gobby.code_index.context import CodeIndexContext

# Match the daemon's per-batch bounds below the worker transport limit.
_MAX_PATHS = 512
_MAX_PATH_BYTES = 64 * 1024


def _relative(path: str) -> bool:
    parsed = PurePath(path)
    return (
        bool(parsed.parts) and not parsed.anchor and ".." not in parsed.parts and "\0" not in path
    )


async def refresh_landed_index(
    *, project_id: str, commit: str, paths: tuple[str, ...]
) -> dict[str, bool]:
    """Validate the daemon's batch and resolve the checkout from the local project registry."""
    project = str(UUID(project_id))
    if not re.fullmatch(r"[0-9a-f]{40}(?:[0-9a-f]{24})?", commit):
        raise ValueError("invalid landed commit")
    if not paths or len(paths) > _MAX_PATHS:
        raise ValueError("invalid landed path count")
    wire_bytes = len(json.dumps(paths, ensure_ascii=False, separators=(",", ":")).encode())
    if wire_bytes > _MAX_PATH_BYTES or not all(map(_relative, paths)):
        raise ValueError("invalid landed paths")

    runner = current_owner()
    code_index: CodeIndexContext | None = runner.code_indexer
    if code_index is None:
        return {"indexed": False}
    root = Path(await asyncio.to_thread(project_checkout_root, runner.database, project))
    landed_paths = set(paths)
    if code_index.launch_factory is None:
        queue_landed_paths(code_index, root, project, landed_paths)
        return {"indexed": False}
    return {"indexed": await refresh_landed_paths(root, project, landed_paths, code_index)}
