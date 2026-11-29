"""Pins of the schema 3 case files: the landed cases, then each pilot family's, in manifest order.

The family modules are written by the recorder's ``--pins``; ``ALL`` is the manifest's case list.
"""

from tests.contracts.v3_pins.callers import CALLERS as CALLERS
from tests.contracts.v3_pins.cli_v1a import CLI_V1A as CLI_V1A
from tests.contracts.v3_pins.cli_v1b import CLI_V1B as CLI_V1B
from tests.contracts.v3_pins.closure import CLOSURE as CLOSURE
from tests.contracts.v3_pins.gateway import GATEWAY as GATEWAY
from tests.contracts.v3_pins.hooks import HOOKS as HOOKS
from tests.contracts.v3_pins.landed import LANDED as LANDED
from tests.contracts.v3_pins.tasks_http import TASKS_HTTP as TASKS_HTTP
from tests.contracts.v3_pins.tasks_mcp import TASKS_MCP as TASKS_MCP

ALL: tuple[str, ...] = (
    *LANDED,
    *TASKS_HTTP,
    *TASKS_MCP,
    *HOOKS,
    *CLOSURE,
    *GATEWAY,
    *CALLERS,
    *CLI_V1A,
    *CLI_V1B,
)
