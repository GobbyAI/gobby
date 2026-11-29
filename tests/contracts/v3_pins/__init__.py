"""Pins of the schema 3 case files: the landed cases, then each pilot family's, in manifest order.

The family modules are written by the recorder's ``--pins``; ``ALL`` is the manifest's case list.
"""

from tests.contracts.v3_pins.a1 import A1 as A1
from tests.contracts.v3_pins.callers import CALLERS as CALLERS
from tests.contracts.v3_pins.chat_history import CHAT_HISTORY as CHAT_HISTORY
from tests.contracts.v3_pins.chat_ws import CHAT_WS as CHAT_WS
from tests.contracts.v3_pins.closure import CLOSURE as CLOSURE
from tests.contracts.v3_pins.code_index import CODE_INDEX as CODE_INDEX
from tests.contracts.v3_pins.comms_ext import COMMS_EXT as COMMS_EXT
from tests.contracts.v3_pins.gateway import GATEWAY as GATEWAY
from tests.contracts.v3_pins.hooks import HOOKS as HOOKS
from tests.contracts.v3_pins.landed import LANDED as LANDED
from tests.contracts.v3_pins.memory import MEMORY as MEMORY
from tests.contracts.v3_pins.memory_engines import MEMORY_ENGINES as MEMORY_ENGINES
from tests.contracts.v3_pins.mux import MUX as MUX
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
    *A1,
    *MEMORY,
    *MEMORY_ENGINES,
    *CHAT_WS,
    *MUX,
    *CODE_INDEX,
    *COMMS_EXT,
    *CHAT_HISTORY,
)
