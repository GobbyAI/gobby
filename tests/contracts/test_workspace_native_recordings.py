"""Require a Python recording for each workspace row before porting it."""

from __future__ import annotations

from collections import defaultdict

import pytest

from gobby.terminals.ws_protocol import decode_message, encode_message
from tests.contracts import pilot_family, pilot_policy, pilot_scan
from tests.contracts import terminal_ws_gaps_inprocess as gaps
from tests.servers.test_terminal_ws_golden import GOLDEN_DIR

MCP_PREFIX = "MCP gobby-workspaces:"
WS_PREFIX = "WS message workspace_"
WS_GOLDENS = (
    "workspace_attach",
    "workspace_op",
    "workspace_snapshot",
    "workspace_error",
    "workspace_event",
)


@pytest.mark.asyncio
async def test_workspace_corpus_covers_all_registered_rows() -> None:
    rows = {row for row in pilot_family.ledger_keys() if row.startswith((MCP_PREFIX, WS_PREFIX))}
    assert len(rows) == 21, f"expected 21 workspace ledger rows, found {sorted(rows)}"

    coverage: dict[str, set[str]] = defaultdict(set)
    policy = pilot_policy.load_policy()
    for case in pilot_family.family_cases("workspace_gap"):
        name = case["name"]
        invocation = case["invocation"]
        row = f"MCP {invocation['server']}:{invocation['tool']}"
        assert case["ledger_key"] == row, name
        assert not (problems := pilot_scan.lint_pilot_case(case, policy=policy)), (name, problems)
        coverage[row].add(name)

    workspace_gaps = {
        name: row for name, row in gaps.LEDGER_KEYS.items() if row.startswith(WS_PREFIX)
    }
    recorded = gaps.recorded_cases()
    for name, row in workspace_gaps.items():
        assert name in recorded, f"missing WebSocket recording for {name}"
        assert recorded[name]["ledger_key"] == row, name
        assert await gaps.record_case(name) == recorded[name], name
        coverage[row].add(name)

    for name in WS_GOLDENS:
        raw = (GOLDEN_DIR / f"{name}.json").read_bytes()
        assert encode_message(decode_message(raw)) == raw, name

    missing = rows - coverage.keys()
    unexpected = coverage.keys() - rows
    assert not missing, f"workspace rows with no recording: {sorted(missing)}"
    assert not unexpected, f"workspace recordings off ledger: {sorted(unexpected)}"
