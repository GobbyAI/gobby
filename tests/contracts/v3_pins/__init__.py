"""Pins of the schema 3 case files: the landed cases, then each pilot family's, in manifest order.

The family modules are written by the recorder's ``--pins``; ``ALL`` is the manifest's case list.
"""

from tests.contracts.v3_pins.a1 import A1 as A1
from tests.contracts.v3_pins.callers import CALLERS as CALLERS
from tests.contracts.v3_pins.catalog_ai import CATALOG_AI as CATALOG_AI
from tests.contracts.v3_pins.catalog_cron import CATALOG_CRON as CATALOG_CRON
from tests.contracts.v3_pins.catalog_plans import CATALOG_PLANS as CATALOG_PLANS
from tests.contracts.v3_pins.catalog_skills import CATALOG_SKILLS as CATALOG_SKILLS
from tests.contracts.v3_pins.catalog_src import CATALOG_SRC as CATALOG_SRC
from tests.contracts.v3_pins.catalog_tpl import CATALOG_TPL as CATALOG_TPL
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
    *CATALOG_SKILLS,
    *CATALOG_PLANS,
    *CATALOG_AI,
    *A1,
    *CATALOG_TPL,
    *CATALOG_CRON,
    *CATALOG_SRC,
)
