"""Record every policy op and every before-tool pass of the genuine runner, for the gateway tests.

The full-daemon harness runs this script in the backend argv in place of
``readiness_bootstrap.py``, which it then runs unchanged. Before the runner starts it wraps the
worker's ``mcp_tool_policy`` op and the proxy service's before-tool pass, and appends one JSON
line per event to ``<home>/gw2-policy.jsonl``:

- ``{"event": "op", "phase", "resolve", "server_name", "tool_name"}`` when the op is invoked;
- ``{"event": "pass", "in_op"}`` when a before-tool pass runs, with ``in_op`` true only for a
  pass the op itself runs, so any other pass (for example one Python's own ``/mcp`` or the
  compatibility endpoint runs) is visible as ``in_op`` false.
"""

from __future__ import annotations

import contextvars
import functools
import json
import os
import sys
from pathlib import Path
from typing import Any
from unittest.mock import patch

REPO = Path(__file__).resolve().parents[2]
LOG = "gw2-policy.jsonl"

_IN_OP: contextvars.ContextVar[bool] = contextvars.ContextVar("gw2_in_op", default=False)


def _append(home: Path, record: dict[str, Any]) -> None:
    with (home / LOG).open("a", encoding="utf-8") as log:
        log.write(json.dumps(record) + "\n")


def install(home: Path) -> None:
    """Wrap the op and the before-tool pass so each call is recorded."""
    from gobby.mcp_proxy.services.tool_proxy import ToolProxyService
    from gobby.worker import mcp_policy

    original_op = mcp_policy.mcp_tool_policy

    @functools.wraps(original_op)
    async def recorded_op(request: dict[str, object]) -> dict[str, object]:
        _append(
            home,
            {
                "event": "op",
                "phase": request.get("phase"),
                "resolve": request.get("resolve"),
                "server_name": request.get("server_name"),
                "tool_name": request.get("tool_name"),
            },
        )
        token = _IN_OP.set(True)
        try:
            return await original_op(request)
        finally:
            _IN_OP.reset(token)

    patch.object(mcp_policy, "mcp_tool_policy", recorded_op).start()

    original_pass = ToolProxyService._apply_before_tool_enforcement

    @functools.wraps(original_pass)
    async def recorded_pass(self: Any, *args: Any, **kwargs: Any) -> Any:
        _append(home, {"event": "pass", "in_op": _IN_OP.get()})
        return await original_pass(self, *args, **kwargs)

    patch.object(ToolProxyService, "_apply_before_tool_enforcement", recorded_pass).start()


def main() -> None:
    if os.environ.get("GOBBY_TEST_PROTECT") != "1":
        raise RuntimeError("The policy probe bootstrap requires an isolated test process")
    sys.path.insert(0, str(REPO))
    install(Path(os.environ["GOBBY_HOME"]))
    from tests.e2e import readiness_bootstrap

    readiness_bootstrap.main()


if __name__ == "__main__":
    main()
