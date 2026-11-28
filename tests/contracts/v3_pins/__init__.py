"""Pins of the schema 3 case files: the landed cases, then each pilot family's, in manifest order.

The family modules are written by the recorder's ``--pins``; ``ALL`` is the manifest's case list.
"""

from tests.contracts.v3_pins.a1 import A1 as A1
from tests.contracts.v3_pins.agents_http import AGENTS_HTTP as AGENTS_HTTP
from tests.contracts.v3_pins.agents_mcp import AGENTS_MCP as AGENTS_MCP
from tests.contracts.v3_pins.callers import CALLERS as CALLERS
from tests.contracts.v3_pins.closure import CLOSURE as CLOSURE
from tests.contracts.v3_pins.gateway import GATEWAY as GATEWAY
from tests.contracts.v3_pins.hooks import HOOKS as HOOKS
from tests.contracts.v3_pins.landed import LANDED as LANDED
from tests.contracts.v3_pins.sessions_http import SESSIONS_HTTP as SESSIONS_HTTP
from tests.contracts.v3_pins.sessions_mcp import SESSIONS_MCP as SESSIONS_MCP
from tests.contracts.v3_pins.tasks_http import TASKS_HTTP as TASKS_HTTP
from tests.contracts.v3_pins.tasks_mcp import TASKS_MCP as TASKS_MCP
from tests.contracts.v3_pins.worktrees import WORKTREES as WORKTREES

ALL: tuple[str, ...] = (
    *LANDED,
    *TASKS_HTTP,
    *TASKS_MCP,
    *HOOKS,
    *CLOSURE,
    *GATEWAY,
    *CALLERS,
    *SESSIONS_HTTP,
    *SESSIONS_MCP,
    *AGENTS_HTTP,
    *AGENTS_MCP,
    *WORKTREES,
    *A1,
)
