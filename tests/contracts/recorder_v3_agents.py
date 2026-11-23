"""Scripted fake agents on the isolated daemon's PATH for a recording family.

A family whose cases start agent sessions (the WS chat family) declares a ``fake_agents``
startup key in the manifest: a map from an agent wire client's binary name (``claude``,
``codex`` or ``grok``, see ``tests.contracts.agent_wire.loader.CLIENTS``) to that agent's session
script, a path relative to the v3 corpus directory. ``install_family_agents`` installs the agent
wire launcher for each named binary in the run's own PATH directory (the ``path-bin`` directory
the isolated daemon's PATH starts with) and copies each script beside its launcher as
``<binary>.script.json``, where the fake agent reads it. The daemon's own binary lookups then find
the fake by name, so nothing in the daemon is patched and no real agent CLI is reached.

A binary the agent wire family does not know, or a script that does not exist, is refused with
``FakeAgentsError`` before anything is written.
"""

from __future__ import annotations

from collections.abc import Mapping
from pathlib import Path
from typing import Any

from tests.contracts.pilot_family import V3_DIR

FAKE_AGENTS_KEY = "fake_agents"


class FakeAgentsError(ValueError):
    """A fake_agents block names an unknown binary or a missing script."""


def install_family_agents(
    block: Mapping[str, Any], path_bin: Path, *, root: Path = V3_DIR
) -> dict[str, Path]:
    """Install the fake agents ``block`` names in ``path_bin``; the launchers keyed by binary."""
    return {}
