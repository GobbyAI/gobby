"""Restart exit status against an isolated supervisor/backend HTTP boundary."""

import json
from collections.abc import Iterator
from contextlib import nullcontext
from dataclasses import dataclass, field
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from threading import Thread
from types import SimpleNamespace
from unittest.mock import MagicMock

import httpx
import pytest
from click.testing import CliRunner

from gobby.cli import daemon_lifecycle as lifecycle
from gobby.cli import daemon_start
from gobby.cli.runtime import CliRuntime
from gobby.config.app import DaemonConfig
from gobby.utils.env import E2E_ISOLATED_HOME_ENV

STARTUP_PROGRESS_CORPUS = (
    Path(__file__).resolve().parents[1] / "contracts" / "startup_progress.json"
)


def recorded_response(name: str) -> httpx.Response:
    """Serve one recorded startup-progress response byte for byte."""
    cases = json.loads(STARTUP_PROGRESS_CORPUS.read_text(encoding="utf-8"))["cases"]
    response = next(case["response"] for case in cases if case["name"] == name)
    headers = {"content-type": response["content_type"]}
    if "retry_after" in response:
        headers["retry-after"] = response["retry_after"]
    return httpx.Response(
        response["status"], content=response["body_bytes"].encode("utf-8"), headers=headers
    )


@pytest.fixture
def fake_clock(monkeypatch: pytest.MonkeyPatch) -> None:
    """Replace the poll's clock: sleeping advances monotonic time instead of waiting."""
    elapsed = 0.0

    def advance(seconds: float) -> None:
        nonlocal elapsed
        elapsed += seconds

    monkeypatch.setattr(
        daemon_start, "time", SimpleNamespace(monotonic=lambda: elapsed, sleep=advance)
    )


@dataclass
class RestartDaemon:
    port: int = 0
    becomes_ready: bool = True
    progress_requests: int = 0
    restart_requests: list[str] = field(default_factory=list)
    initial_wait: str | None = None


@pytest.fixture
def restart_daemon(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, fake_clock: None
) -> Iterator[RestartDaemon]:
    state = RestartDaemon()

    class Handler(BaseHTTPRequestHandler):
        def respond(self, status: int, payload: dict[str, object]) -> None:
            body = json.dumps(payload).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_GET(self) -> None:
            if self.path == "/api/health":
                self.respond(200, {"status": "healthy"})
                return
            if self.path != "/api/admin/startup-progress":
                self.respond(404, {})
                return
            state.progress_requests += 1
            if state.progress_requests == 1 or not state.becomes_ready:
                backend: dict[str, object] = {"state": "starting", "target": "test"}
                if state.progress_requests == 1 and state.initial_wait is not None:
                    backend["wait"] = state.initial_wait
                self.respond(
                    503,
                    {"status": "unavailable", "backend": backend},
                )
                return
            self.respond(
                200,
                {"done": state.progress_requests >= 3, "restart_recovery_pending": True},
            )

        def do_POST(self) -> None:
            state.restart_requests.append(self.path)
            self.respond(200, {"status": "restarting", "backend_pid": 42})

        def log_message(self, format: str, *args: object) -> None:
            """Keep the isolated server quiet; assertions inspect its recorded requests."""

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    state.port = server.server_port
    thread = Thread(target=server.serve_forever, daemon=True)
    thread.start()
    runtime = MagicMock(spec=CliRuntime)
    runtime.read_only_operational_config.return_value = DaemonConfig(daemon_port=state.port)
    monkeypatch.setenv(E2E_ISOLATED_HOME_ENV, str(tmp_path))
    monkeypatch.setattr(lifecycle, "get_gobby_home", lambda: tmp_path)
    monkeypatch.setattr("gobby.cli.runtime.get_cli_runtime", lambda _ctx: runtime)
    monkeypatch.setattr(lifecycle, "restart_start_refusal", lambda *_args, **_kwargs: None)
    monkeypatch.setattr(lifecycle, "clear_protected_runs", lambda *_args, **_kwargs: True)
    monkeypatch.setattr(
        lifecycle, "protect_pending_handoffs", lambda *_args, **_kwargs: nullcontext()
    )
    monkeypatch.setattr(lifecycle, "daemon_auth_headers", lambda: {})
    monkeypatch.setattr(lifecycle, "_is_process_alive", lambda _pid: False)
    poll = daemon_start._poll_startup_progress
    monkeypatch.setattr(
        daemon_start,
        "_poll_startup_progress",
        lambda port, max_wait: poll(port, max_wait=min(max_wait, 2)),
    )
    try:
        yield state
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)


@pytest.mark.parametrize("wait", [False, True], ids=["restart", "restart-wait"])
@pytest.mark.parametrize("becomes_ready", [True, False], ids=["recovers", "never-ready"])
def test_restart_waits_through_native_unavailability(
    restart_daemon: RestartDaemon, wait: bool, becomes_ready: bool
) -> None:
    restart_daemon.becomes_ready = becomes_ready
    result = CliRunner().invoke(lifecycle.restart, ["--wait"] if wait else [])

    assert result.exit_code == (0 if becomes_ready else 1), result.output
    assert restart_daemon.restart_requests == ["/api/admin/restart?force=true&terminals=false"]
    assert restart_daemon.progress_requests == (3 if becomes_ready else 4)
    if becomes_ready:
        assert "Backend did not finish startup readiness" not in result.output
    else:
        assert "Backend did not finish startup readiness" in result.output


def test_restart_wait_names_the_backend_state_it_was_waiting_on(
    restart_daemon: RestartDaemon,
) -> None:
    """A backend that never leaves 'starting' fails the wait and names the state it reports."""
    restart_daemon.becomes_ready = False
    result = CliRunner().invoke(lifecycle.restart, ["--wait"])

    assert result.exit_code == 1, result.output
    assert "Backend did not finish startup readiness" in result.output
    assert "backend state 'starting' at test" in result.output


def test_restart_timeout_retains_holder_after_state_only_responses(
    restart_daemon: RestartDaemon,
) -> None:
    restart_daemon.becomes_ready = False
    restart_daemon.initial_wait = "lease lock held by test lease holder"
    result = CliRunner().invoke(lifecycle.restart, ["--wait"])
    assert result.exit_code != 0
    assert restart_daemon.progress_requests > 1
    timeout_lines = [line for line in result.output.splitlines() if "timed out" in line]
    assert len(timeout_lines) == 1
    assert "test lease holder" in timeout_lines[0]


@pytest.mark.parametrize(
    ("payload", "reason"),
    [
        (
            {
                "error": "backend_refused",
                "status": "unavailable",
                "backend": {
                    "state": "refused",
                    "refusal": "schema mismatch",
                    "target": "http://127.0.0.1:60888",
                },
            },
            "schema mismatch",
        ),
        (
            {
                "error": "standby",
                "status": "unavailable",
                "state": "standby",
                "backend": {"state": "standby", "target": "http://127.0.0.1:60888"},
            },
            "standby",
        ),
    ],
    ids=["refused", "standby"],
)
def test_startup_poll_fails_fast_on_native_refusal(
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
    payload: dict[str, object],
    reason: str,
) -> None:
    get = MagicMock(return_value=httpx.Response(503, json=payload))
    monkeypatch.setattr(httpx, "get", get)

    assert daemon_start._poll_startup_progress(1, max_wait=1) is False
    get.assert_called_once()
    captured = capsys.readouterr()
    assert f"Backend unavailable: {reason}" in captured.out + captured.err


@pytest.mark.usefixtures("fake_clock")
def test_poll_prints_steps_errors_and_background_tasks_from_recorded_rows(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    starting = recorded_response("steps_and_error")
    done = recorded_response("done_recovery_ready")
    get = MagicMock(side_effect=[starting, done])
    monkeypatch.setattr(httpx, "get", get)

    assert daemon_start._poll_startup_progress(1, max_wait=5) is True
    assert get.call_count == 2
    captured = capsys.readouterr()
    output = captured.out + captured.err
    starting_row, done_row = starting.json(), done.json()
    assert starting_row["errors"] and done_row["steps_scheduled"]
    for step in [*starting_row["steps_completed"], *done_row["steps_completed"]]:
        assert f"  + {step}" in output
    for error in starting_row["errors"]:
        assert f"  ! {error['subsystem']}: {error['error']}" in captured.err
    assert "Background tasks:" in captured.out
    for task in done_row["steps_scheduled"]:
        assert f"  ~ {task}" in captured.out


@pytest.mark.usefixtures("fake_clock")
def test_poll_fails_fast_on_recorded_native_refusal(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    refused = recorded_response("refused_503")
    get = MagicMock(return_value=refused)
    monkeypatch.setattr(httpx, "get", get)

    assert daemon_start._poll_startup_progress(1, max_wait=5) is False
    get.assert_called_once()
    reason = refused.json()["backend"]["refusal"]
    assert f"  ! Backend unavailable: {reason}" in capsys.readouterr().err


@pytest.mark.parametrize(
    "unavailable",
    [
        httpx.Response(503, json=None),
        httpx.Response(503, json={"status": "unavailable"}),
        httpx.Response(503, json={"status": "unavailable", "backend": {"state": "starting"}}),
        httpx.Response(503, json={"status": "error", "backend": {"state": 1}}),
        httpx.Response(503, text="Service Unavailable"),
        httpx.Response(502, text="Bad Gateway"),
        httpx.Response(200, text="partial"),
    ],
    ids=["null", "no-backend", "no-target", "bad-state", "text-503", "502", "non-json-200"],
)
def test_startup_poll_waits_through_transient_unavailability(
    monkeypatch: pytest.MonkeyPatch, unavailable: httpx.Response
) -> None:
    get = MagicMock(side_effect=[unavailable, httpx.Response(200, json={"done": True})])
    monkeypatch.setattr(httpx, "get", get)
    sleep = MagicMock()
    monkeypatch.setattr("gobby.cli.daemon_start.time.sleep", sleep)

    assert daemon_start._poll_startup_progress(1, max_wait=1) is True
    assert get.call_count == 2
    sleep.assert_called_once_with(0.5)


def test_startup_poll_gives_up_at_the_deadline_while_the_backend_starts(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A backend still starting when the readiness budget runs out fails, not hangs (#23650)."""
    clock = {"now": 100.0}
    monkeypatch.setattr(
        daemon_start,
        "time",
        SimpleNamespace(
            monotonic=lambda: clock["now"],
            sleep=lambda seconds: clock.update(now=clock["now"] + seconds),
        ),
    )
    starting = {"status": "unavailable", "backend": {"state": "starting", "target": "test"}}
    get = MagicMock(return_value=httpx.Response(503, json=starting))
    monkeypatch.setattr(httpx, "get", get)

    assert daemon_start._poll_startup_progress(1, max_wait=3.0) is False
    assert get.call_count > 1
    assert all(call.kwargs["timeout"] <= 3.0 for call in get.call_args_list)


def test_startup_poll_bounds_each_request_by_the_remaining_deadline(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    clock = iter([100.0, 100.0, 220.0])
    monkeypatch.setattr(
        daemon_start, "time", SimpleNamespace(monotonic=lambda: next(clock), sleep=MagicMock())
    )
    get = MagicMock(
        side_effect=[httpx.ReadTimeout("loaded"), httpx.Response(200, json={"done": True})]
    )
    monkeypatch.setattr(httpx, "get", get)

    assert daemon_start._poll_startup_progress(1, max_wait=300.0) is True
    assert [call.kwargs["timeout"] for call in get.call_args_list] == [300.0, 180.0]


def test_startup_poll_waits_through_down_503(monkeypatch: pytest.MonkeyPatch) -> None:
    get = MagicMock(
        side_effect=[
            httpx.Response(
                503,
                json={"status": "unavailable", "backend": {"state": "down", "target": "test"}},
            ),
            httpx.Response(200, json={"done": True}),
        ]
    )
    monkeypatch.setattr(httpx, "get", get)
    sleep = MagicMock()
    monkeypatch.setattr("gobby.cli.daemon_start.time.sleep", sleep)

    assert daemon_start._poll_startup_progress(1, max_wait=1) is True
    assert get.call_count == 2
    sleep.assert_called_once_with(0.5)
