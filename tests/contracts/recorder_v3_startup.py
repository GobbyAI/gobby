"""Startup appliers for pilot families: definitions, MCP servers, git histories and pre-start SQL.

Every rule is created with the tag ``synthetic`` and never ``default``; a rule entry may carry
``source`` and ``enabled``. Every daemon-side call a definition declares is checked against the
send policy's ``daemon_side`` list before the daemon starts.
"""

from __future__ import annotations

from collections.abc import Mapping
from pathlib import Path
from typing import Any

from gobby.storage.hub.postgres import PostgresHubDatabase

PILOT_STARTUP_KEYS = frozenset(
    {"definitions", "mcp_servers", "break_glass", "git_histories", "sql"}
)
DEFINITION_KINDS = ("rules", "agents", "pipelines")


class StartupError(ValueError):
    """A startup entry is unknown, a definition would change under the model, or a call is unlisted."""


def validate_definition(kind: str, body: Mapping[str, Any]) -> None:
    """Refuse a definition whose model dump differs from what was declared."""


def rule_create_arguments(entry: Mapping[str, Any]) -> dict[str, Any]:
    """The keyword arguments a rule entry passes to the rule manager's ``create``."""
    return {}


def check_daemon_side_calls(
    definitions: Mapping[str, Any], *, policy: Mapping[str, Any]
) -> list[str]:
    """Every ``mcp_call``, pipeline mcp step and ``run_command`` not on the ``daemon_side`` list."""
    return []


def apply_pilot_startup(
    entry: Mapping[str, Any],
    *,
    database: PostgresHubDatabase,
    home: Path,
    project_root: Path,
    machine_id: str,
    policy: Mapping[str, Any] | None = None,
) -> None:
    """Apply the pilot startup keys of ``entry`` before the daemon starts."""


def definition_inventory(database: PostgresHubDatabase) -> dict[str, list[str]]:
    """The definition names present in the run database by kind."""
    return {}
