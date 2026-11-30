"""A fixture URL token is refused when a case has no daemon to resolve it, and a stdio send binds
only a session credential.

``expand`` reads the run root from the daemon's home, so with no daemon there is no run root to
resolve the token against. A case holding a token is refused before anything is sent, and a case
with no token has nothing to resolve and passes through unchanged. ``bound_cli_session`` writes
the record a CLI's SessionStart writes, which names a session, so a recipe whose headers carry no
session is refused by name and nothing is bound.
"""

from __future__ import annotations

from pathlib import Path

import pytest

from tests.contracts.recorder_v3_credentials import (
    AUTHORIZATION,
    CALLER_PROJECT_HEADER,
    SESSION_HEADER,
)
from tests.contracts.recorder_v3_mcp_fixtures import McpFixturesError, bound_cli_session, expand

TOKEN_CASE = {"request": {"url": "@mcp_fixture_url:mux-http@/mcp"}}
PLAIN_CASE = {"request": {"path": "/api/mcp/status"}}


def test_a_fixture_url_token_with_no_daemon_is_refused() -> None:
    with pytest.raises(McpFixturesError, match="needs the run's daemon to resolve it"):
        expand(TOKEN_CASE, daemon=None)


def test_a_case_with_no_token_passes_through_with_no_daemon() -> None:
    assert expand(PLAIN_CASE, daemon=None) is PLAIN_CASE


def test_a_stdio_send_refuses_a_recipe_whose_headers_name_no_session(tmp_path: Path) -> None:
    with pytest.raises(McpFixturesError, match="binds a session credential only"):
        with bound_cli_session(tmp_path, {AUTHORIZATION: "Bearer gobby_minted"}):
            pass
    assert not any(tmp_path.rglob("*")), "a record was written for a credential with no session"


def test_a_stdio_send_binds_a_session_recipe_and_yields_its_project(tmp_path: Path) -> None:
    headers = {
        AUTHORIZATION: "Bearer gobby_session",
        SESSION_HEADER: "session-1",
        CALLER_PROJECT_HEADER: "project-1",
    }
    with bound_cli_session(tmp_path, headers) as project:
        assert project == "project-1", f"the bound session yields the project {project!r}"
        records = [path for path in tmp_path.rglob("*") if path.is_file()]
        assert len(records) == 1, f"{len(records)} session records were written"
    assert not any(path.is_file() for path in tmp_path.rglob("*")), "the record outlives the send"
