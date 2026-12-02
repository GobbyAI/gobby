"""Pins of the schema 3 case files: the landed cases, then each pilot family's, in manifest order.

The family modules are written by the recorder's ``--pins``; ``ALL`` is the manifest's case list.
"""

from tests.contracts.v3_pins.a1 import A1 as A1
from tests.contracts.v3_pins.admin_lifecycle import ADMIN_LIFECYCLE as ADMIN_LIFECYCLE
from tests.contracts.v3_pins.agents_http import AGENTS_HTTP as AGENTS_HTTP
from tests.contracts.v3_pins.agents_mcp import AGENTS_MCP as AGENTS_MCP
from tests.contracts.v3_pins.auth import AUTH as AUTH
from tests.contracts.v3_pins.callers import CALLERS as CALLERS
from tests.contracts.v3_pins.catalog_ai import CATALOG_AI as CATALOG_AI
from tests.contracts.v3_pins.catalog_cron import CATALOG_CRON as CATALOG_CRON
from tests.contracts.v3_pins.catalog_plans import CATALOG_PLANS as CATALOG_PLANS
from tests.contracts.v3_pins.catalog_skills import CATALOG_SKILLS as CATALOG_SKILLS
from tests.contracts.v3_pins.catalog_src import CATALOG_SRC as CATALOG_SRC
from tests.contracts.v3_pins.catalog_tpl import CATALOG_TPL as CATALOG_TPL
from tests.contracts.v3_pins.chat_history import CHAT_HISTORY as CHAT_HISTORY
from tests.contracts.v3_pins.chat_ws import CHAT_WS as CHAT_WS
from tests.contracts.v3_pins.cli_v1a import CLI_V1A as CLI_V1A
from tests.contracts.v3_pins.cli_v1b import CLI_V1B as CLI_V1B
from tests.contracts.v3_pins.cli_v2 import CLI_V2 as CLI_V2
from tests.contracts.v3_pins.cli_v3 import CLI_V3 as CLI_V3
from tests.contracts.v3_pins.cli_v4 import CLI_V4 as CLI_V4
from tests.contracts.v3_pins.cli_v5a import CLI_V5A as CLI_V5A
from tests.contracts.v3_pins.cli_v5b import CLI_V5B as CLI_V5B
from tests.contracts.v3_pins.closure import CLOSURE as CLOSURE
from tests.contracts.v3_pins.code_index import CODE_INDEX as CODE_INDEX
from tests.contracts.v3_pins.comms_ext import COMMS_EXT as COMMS_EXT
from tests.contracts.v3_pins.files_hub import FILES_HUB as FILES_HUB
from tests.contracts.v3_pins.gateway import GATEWAY as GATEWAY
from tests.contracts.v3_pins.hooks import HOOKS as HOOKS
from tests.contracts.v3_pins.landed import LANDED as LANDED
from tests.contracts.v3_pins.mcp_cors import MCP_CORS as MCP_CORS
from tests.contracts.v3_pins.memory import MEMORY as MEMORY
from tests.contracts.v3_pins.memory_engines import MEMORY_ENGINES as MEMORY_ENGINES
from tests.contracts.v3_pins.mux import MUX as MUX
from tests.contracts.v3_pins.obs import OBS as OBS
from tests.contracts.v3_pins.obs_mcp import OBS_MCP as OBS_MCP
from tests.contracts.v3_pins.projects import PROJECTS as PROJECTS
from tests.contracts.v3_pins.sessions_http import SESSIONS_HTTP as SESSIONS_HTTP
from tests.contracts.v3_pins.sessions_mcp import SESSIONS_MCP as SESSIONS_MCP
from tests.contracts.v3_pins.tasks_http import TASKS_HTTP as TASKS_HTTP
from tests.contracts.v3_pins.tasks_mcp import TASKS_MCP as TASKS_MCP
from tests.contracts.v3_pins.terminal_gap import TERMINAL_GAP as TERMINAL_GAP
from tests.contracts.v3_pins.workspace_gap import WORKSPACE_GAP as WORKSPACE_GAP
from tests.contracts.v3_pins.worktrees import WORKTREES as WORKTREES

ALL: tuple[str, ...] = (
    *LANDED,
    *TASKS_HTTP,
    *TASKS_MCP,
    *HOOKS,
    *CLOSURE,
    *GATEWAY,
    *CALLERS,
    *CATALOG_SKILLS,
    *CATALOG_PLANS,
    *CATALOG_AI,
    *SESSIONS_HTTP,
    *SESSIONS_MCP,
    *AGENTS_HTTP,
    *AGENTS_MCP,
    *WORKTREES,
    *A1,
    *AUTH,
    *OBS,
    *OBS_MCP,
    *PROJECTS,
    *FILES_HUB,
    *TERMINAL_GAP,
    *WORKSPACE_GAP,
    *CLI_V2,
    *CLI_V3,
    *CLI_V4,
    *CLI_V1A,
    *CLI_V1B,
    *CLI_V5A,
    *CLI_V5B,
    *CATALOG_TPL,
    *CATALOG_CRON,
    *CATALOG_SRC,
    *MEMORY,
    *MEMORY_ENGINES,
    *CHAT_WS,
    *MUX,
    *CODE_INDEX,
    *COMMS_EXT,
    *CHAT_HISTORY,
    *MCP_CORS,
    *ADMIN_LIFECYCLE,
)
