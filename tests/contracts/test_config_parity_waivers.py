"""The config family's parity waivers, held here until its activation.

The activation commit moves them into ``docs/contracts/parity-waivers.json``.
"""

from __future__ import annotations

from pathlib import Path

import pytest

from scripts.generate_parity_ledger import load_statuses
from scripts.parity_waivers import load_waivers

WAIVERS_PATH = Path(__file__).resolve().parent / "a1_config_parity_waivers.json"


@pytest.mark.unit
def test_config_waivers_cite_config_routes_of_the_ledger() -> None:
    config_routes = {surface for surface in load_statuses() if " /api/config/" in surface}
    waivers = load_waivers(WAIVERS_PATH, surfaces=config_routes)
    assert {waiver.decision for waiver in waivers.values()} == {"#25968", "#27173"}
    assert [name for name, waiver in waivers.items() if waiver.decision == "#27173"] == [
        "a1-config.per-key.field-limits"
    ]
