"""Replay target for the local embedding service startup reason when its CLI is missing.

``ensure_ready`` runs ``ensure_local_embedding_service_ready`` with ``PATH`` set to an empty
directory for the call only, so no CLI can be found, and answers whether the service was
made ready plus the failure reason the startup progress reports. The LM Studio branch is
chosen by the loopback port in ``api_base`` and fails before any network or process call.
"""

from __future__ import annotations

import os
import tempfile
from typing import Any

from gobby.cli import services


async def ensure_ready(*, model: str, api_base: str) -> dict[str, Any]:
    """Whether the service became ready with no CLI on ``PATH``, and the reason it reports."""
    saved = os.environ.get("PATH")
    with tempfile.TemporaryDirectory() as empty:
        os.environ["PATH"] = empty
        try:
            ready = await services.ensure_local_embedding_service_ready(model, api_base)
            reason = services.get_local_embedding_service_failure_reason()
        finally:
            if saved is None:
                os.environ.pop("PATH", None)
            else:
                os.environ["PATH"] = saved
    return {"ready": ready, "reason": reason}
