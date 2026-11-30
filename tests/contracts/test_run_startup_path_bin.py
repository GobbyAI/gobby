"""Run startup declares the files it installs on the isolated daemon's PATH."""

import os
from collections.abc import Callable
from functools import partial
from pathlib import Path

import pytest

from gobby.storage.hub.postgres import PostgresHubDatabase
from tests.contracts.recorder_v3_agents import FAKE_AGENTS_KEY, apply_run_startup
from tests.contracts.recorder_v3_isolation import (
    PATH_BIN_NAME,
    PathBinReusedError,
    isolated_daemon_env,
)
from tests.contracts.recorder_v3_mcp_fixtures import MCP_FIXTURES_KEY

FAKE_AGENT_STARTUP = {FAKE_AGENTS_KEY: {"codex": "agents/chat_ws_codex.json"}}
MCP_STARTUP = {
    MCP_FIXTURES_KEY: [{"name": "mux-stdio", "transport": "stdio", "script": "mux_stdio.json"}]
}


@pytest.mark.integration
@pytest.mark.parametrize(
    "startup",
    [
        pytest.param(FAKE_AGENT_STARTUP, id="fake-agent"),
        pytest.param(MCP_STARTUP, id="mcp-launcher"),
        pytest.param(FAKE_AGENT_STARTUP | MCP_STARTUP, id="both"),
        pytest.param({}, id="empty"),
    ],
)
def test_run_startup_reports_exactly_the_files_isolated_daemon_env_admits(
    tmp_path: Path, postgres_db: PostgresHubDatabase, startup: dict[str, object]
) -> None:
    home = tmp_path / "home"
    path_bin = tmp_path / PATH_BIN_NAME
    path_bin.mkdir()

    run_startup: Callable[[], tuple[str, ...] | None] = partial(
        apply_run_startup,
        startup,
        database=postgres_db,
        home=home,
        project_root=tmp_path,
        machine_id="test-machine",
    )
    written = run_startup()
    expected = tuple(sorted(path.name for path in path_bin.iterdir()))

    assert written is not None and written == expected, (
        "startup must report every installed PATH file and only those files"
    )
    env = isolated_daemon_env(home, audit_root=home, path_bin_entries=written)
    assert env["PATH"].split(os.pathsep)[0] == str(path_bin), (
        "the isolated daemon must use the directory containing the startup files"
    )


def test_isolated_daemon_env_rejects_an_unreported_file(tmp_path: Path) -> None:
    path_bin = tmp_path / PATH_BIN_NAME
    path_bin.mkdir()
    (path_bin / "declared-launcher").touch()
    (path_bin / "foreign-launcher").touch()
    home = tmp_path / "home"

    with pytest.raises(PathBinReusedError, match=r"already holds foreign-launcher$"):
        isolated_daemon_env(home, audit_root=home, path_bin_entries=("declared-launcher",))
