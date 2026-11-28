from unittest.mock import patch

import click
import httpx
import pytest
from click.testing import CliRunner

from gobby.cli.daemon_health import report_managed_health


@pytest.mark.parametrize("status_code", [200, 503])
def test_managed_status_reports_admission_from_health(status_code: int) -> None:
    payload = {
        "status": "ok" if status_code == 200 else "unavailable",
        "gdaemon": {
            "admission": {
                "generation": 7,
                "state": "sealed",
                "failing_slot": "hook_barrier_classification",
                "incomplete_generations": 2,
            },
        },
    }
    response = httpx.Response(status_code, json=payload)
    ctx = click.Context(click.Command("status"))

    with (
        patch("gobby.cli.runtime.get_cli_runtime"),
        patch("gobby.cli.daemon_health.resolve_daemon_url", return_value="http://test"),
        patch("gobby.cli.daemon_health.DaemonClient") as client,
        CliRunner().isolation() as (stdout, _, _),
    ):
        client.return_value.call_http_api.return_value = response
        with pytest.raises(click.exceptions.Exit) as result:
            report_managed_health(ctx)

    output = stdout.getvalue().decode()
    assert result.value.exit_code == (0 if status_code == 200 else 1)
    assert "sealed" in output
    assert "generation 7" in output
    assert "hook_barrier_classification" in output
    assert "2 incomplete" in output


def test_managed_status_omits_admission_for_python_mode() -> None:
    response = httpx.Response(200, json={"status": "ok"})
    ctx = click.Context(click.Command("status"))

    with (
        patch("gobby.cli.runtime.get_cli_runtime"),
        patch("gobby.cli.daemon_health.resolve_daemon_url", return_value="http://test"),
        patch("gobby.cli.daemon_health.DaemonClient") as client,
        CliRunner().isolation() as (stdout, _, _),
    ):
        client.return_value.call_http_api.return_value = response
        with pytest.raises(click.exceptions.Exit) as result:
            report_managed_health(ctx)

    assert result.value.exit_code == 0
    assert "admission" not in stdout.getvalue().decode().lower()
