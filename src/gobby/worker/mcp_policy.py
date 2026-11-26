"""The ``mcp_tool_policy`` worker op: the gateway's before and after phases (GW-2 plan 3.4).

The before phase runs Python's pre-dispatch steps and the before pass for one call and
never dispatches it. The after phase runs the after pass and the outcome tracker for a
call the gateway already dispatched. Both phases read only the typed ``authority`` and
the decided pair as scope.

This module is the red stub of plan commit 17: every phase answers ``{}`` and the
context accessor is unbound.
"""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass
from typing import TYPE_CHECKING, Any

if TYPE_CHECKING:
    from gobby.hooks.hook_manager import HookManager
    from gobby.mcp_proxy.services.tool_proxy import ToolProxyService

# The channel's 16 MiB frame bound less 1 MiB of frame headroom (worker/channel.py).
OP_REPLY_MAX_BYTES = 15 * 1024 * 1024


@dataclass(frozen=True)
class PolicyContext:
    """What one phase runs against: the tool proxy service, its hook manager and hub."""

    service: ToolProxyService
    hook_manager: HookManager
    database: Any


async def run_before(ctx: PolicyContext, req: Mapping[str, object]) -> dict[str, object]:
    """Run the before phase for one call."""
    return {}


async def run_after(ctx: PolicyContext, req: Mapping[str, object]) -> dict[str, object]:
    """Run the after phase for one dispatched call."""
    return {}


async def mcp_tool_policy(request: dict[str, object]) -> dict[str, object]:
    """The registered op: route ``request`` to its phase under the worker's context."""
    return {}


def _context() -> PolicyContext:
    """Return the worker's policy context."""
    raise RuntimeError("mcp_tool_policy context unbound")
