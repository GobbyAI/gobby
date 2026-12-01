"""A recorder daemon whose family declares an http fixture MCP server tears down cleanly.

The http fixture runs with its working directory under the run root. When the daemon stops, the
start checks that no process of the run is left under that root, and it raises when one still
runs after its timeout. The fixture is a process of the run, so it must be stopped before that
check, inside the daemon's own scope. The test starts the smallest real daemon this needs: one
daemon on its own run database, with one http fixture and nothing else in its startup.
"""

from __future__ import annotations

from pathlib import Path

import psutil
import pytest

from tests.contracts import pilot_replay, recorder_v3, recorder_v3_isolation
from tests.contracts.recorder_v3_mcp_fixtures import MCP_FIXTURES_KEY, RUN_FIXTURE_DIR

HTTP_FIXTURE = {"name": "mux-http", "transport": "http", "script": "mux_http.json"}


def _running(process: psutil.Process) -> bool:
    """Whether ``process`` still runs: neither gone nor a zombie (identity-checked by psutil)."""
    try:
        return bool(process.is_running() and process.status() != psutil.STATUS_ZOMBIE)
    except psutil.NoSuchProcess:
        return False


@pytest.mark.integration
def test_a_recorder_daemon_with_an_http_fixture_tears_down_with_no_run_process_left(
    tmp_path: Path,
) -> None:
    run_root = tmp_path / "run"
    pid_file = run_root / RUN_FIXTURE_DIR / f"{HTTP_FIXTURE['name']}.pid"
    startup = {MCP_FIXTURES_KEY: [HTTP_FIXTURE]}
    fixture: psutil.Process | None = None
    running_in_scope = False
    teardown_error: RuntimeError | None = None
    with (
        pilot_replay.provider_edge(tmp_path / "edge") as edge,
        recorder_v3.open_run_database() as run,
    ):
        try:
            with recorder_v3_isolation.isolated_recorder_daemon(
                run,
                run_root=run_root,
                startup=startup,
                audit_root=run_root / recorder_v3_isolation.HOME_NAME,
                edge=edge,
            ) as daemon:
                assert daemon is not None, "the launcher started no daemon"
                fixture = psutil.Process(int(pid_file.read_text(encoding="utf-8")))
                running_in_scope = _running(fixture)
        except RuntimeError as error:
            # Only an error raised once the body has run is the teardown's; a start that
            # fails is not what this test checks, so it surfaces as it is.
            if fixture is None:
                raise
            teardown_error = error
    assert fixture is not None, "the daemon scope recorded no http fixture process"
    assert running_in_scope, "the http fixture was not running inside the daemon scope"
    assert teardown_error is None, (
        f"the daemon teardown raised while the http fixture ran under the run root: "
        f"{teardown_error}"
    )
    assert not _running(fixture), f"the http fixture {fixture.pid} outlived the daemon teardown"
