"""Periodic groups of the family refresh loops.

The groups' shapes follow the loop list: model metadata refresh (fetch, replace, coverage
audit), provider capability refresh, the MCP OAuth keepalive and code-index maintenance. The
step bodies are not ported yet and do nothing.
"""

from __future__ import annotations

from gobby.worker.periodic.runtime import GroupDef, StepContext, StepDef
from gobby.worker.periodic.schedule import Immediate

MODEL_METADATA = "model-metadata-refresh"
CAPABILITY_REFRESH = "provider-capability-refresh"
OAUTH_KEEPALIVE = "mcp-oauth-keepalive"
CODE_INDEX = "code-index-maintenance"


async def _not_ported(context: StepContext) -> None:
    """A step whose body is not ported yet."""


async def _no_capture() -> object:
    return None


def _group(name: str, steps: tuple[StepDef, ...]) -> GroupDef:
    return GroupDef(
        name=name,
        steps=steps,
        first_run=Immediate(),
        capture=_no_capture,
        next_delay_ms=lambda captured: 0,
    )


def groups(owner: object) -> tuple[GroupDef, ...]:
    """This module's groups, bound to ``owner``'s long-lived instances."""
    return (
        _group(
            MODEL_METADATA,
            (
                StepDef(name="fetch-models", body=_not_ported, skip_rest_on_error=True),
                StepDef(name="replace-model-metadata", body=_not_ported, skip_rest_on_error=True),
                StepDef(name="coverage-audit", body=_not_ported),
            ),
        ),
        _group(
            CAPABILITY_REFRESH, (StepDef(name="provider-capability-refresh", body=_not_ported),)
        ),
        _group(OAUTH_KEEPALIVE, (StepDef(name="oauth-keepalive", body=_not_ported),)),
        _group(CODE_INDEX, (StepDef(name="code-index-maintenance", body=_not_ported),)),
    )
