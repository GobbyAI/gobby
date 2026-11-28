"""A fixture URL token is refused when a case has no daemon to resolve it.

``expand`` reads the run root from the daemon's home, so with no daemon there is no run root to
resolve the token against. A case holding a token is refused before anything is sent, and a case
with no token has nothing to resolve and passes through unchanged.
"""

from __future__ import annotations

import pytest

from tests.contracts.recorder_v3_mcp_fixtures import McpFixturesError, expand

TOKEN_CASE = {"request": {"url": "@mcp_fixture_url:mux-http@/mcp"}}
PLAIN_CASE = {"request": {"path": "/api/mcp/status"}}


def test_a_fixture_url_token_with_no_daemon_is_refused() -> None:
    with pytest.raises(McpFixturesError, match="needs the run's daemon to resolve it"):
        expand(TOKEN_CASE, daemon=None)


def test_a_case_with_no_token_passes_through_with_no_daemon() -> None:
    assert expand(PLAIN_CASE, daemon=None) is PLAIN_CASE
