"""Pins of the schema 3 case files: the landed cases, then each pilot family's, in manifest order.

The family modules are written by the recorder's ``--pins``; ``ALL`` is the manifest's case list.
"""

from tests.contracts.v3_pins.a1 import A1 as A1
from tests.contracts.v3_pins.auth import AUTH as AUTH
from tests.contracts.v3_pins.callers import CALLERS as CALLERS
from tests.contracts.v3_pins.cli_v5a import CLI_V5A as CLI_V5A
from tests.contracts.v3_pins.cli_v5b import CLI_V5B as CLI_V5B
from tests.contracts.v3_pins.closure import CLOSURE as CLOSURE
from tests.contracts.v3_pins.files_hub import FILES_HUB as FILES_HUB
from tests.contracts.v3_pins.gateway import GATEWAY as GATEWAY
from tests.contracts.v3_pins.hooks import HOOKS as HOOKS
from tests.contracts.v3_pins.landed import LANDED as LANDED
from tests.contracts.v3_pins.obs import OBS as OBS
from tests.contracts.v3_pins.obs_mcp import OBS_MCP as OBS_MCP
from tests.contracts.v3_pins.projects import PROJECTS as PROJECTS
from tests.contracts.v3_pins.tasks_http import TASKS_HTTP as TASKS_HTTP
from tests.contracts.v3_pins.tasks_mcp import TASKS_MCP as TASKS_MCP
from tests.contracts.v3_pins.terminal_gap import TERMINAL_GAP as TERMINAL_GAP
from tests.contracts.v3_pins.workspace_gap import WORKSPACE_GAP as WORKSPACE_GAP

ALL: tuple[str, ...] = (
    *LANDED,
    *TASKS_HTTP,
    *TASKS_MCP,
    *HOOKS,
    *CLOSURE,
    *GATEWAY,
    *CALLERS,
    *A1,
    *AUTH,
    *OBS,
    *OBS_MCP,
    *PROJECTS,
    *FILES_HUB,
    *TERMINAL_GAP,
    *WORKSPACE_GAP,
    *CLI_V5A,
    *CLI_V5B,
)
