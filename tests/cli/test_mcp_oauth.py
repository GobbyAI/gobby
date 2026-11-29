"""CLI OAuth command scope, success, and failure behavior."""

import subprocess
import sys
from types import SimpleNamespace
from unittest.mock import AsyncMock, MagicMock, patch

import click
import pytest
from click.testing import CliRunner

from gobby.cli.mcp_proxy import mcp_proxy

pytestmark = pytest.mark.unit


def test_add_server_oauth_flag_reaches_api() -> None:
    with (
        patch("gobby.cli.mcp_proxy.get_daemon_client"),
        patch("gobby.cli.mcp_proxy.check_daemon_running", return_value=True),
        patch(
            "gobby.cli.mcp_proxy.resolve_cli_mcp_project", return_value=("project-id", "project")
        ),
        patch(
            "gobby.cli.mcp_proxy.call_mcp_api",
            return_value={
                "success": True,
                "needs_configuration": True,
                "configure": ["gobby mcp-proxy auth fieldy"],
            },
        ) as api,
    ):
        result = CliRunner().invoke(
            mcp_proxy,
            [
                "add-server",
                "fieldy",
                "--transport",
                "http",
                "--url",
                "https://api.fieldy.ai/mcp",
                "--oauth",
            ],
        )
    assert result.exit_code == 0, result.output
    assert api.call_args.kwargs["json_data"]["requires_oauth"] is True
    assert "gobby mcp-proxy auth fieldy" in result.output


@pytest.mark.parametrize("global_scope", [False, True])
def test_auth_enables_oauth_only_after_success(global_scope: bool) -> None:
    row = SimpleNamespace(
        name="fieldy",
        id="instance-id",
        project_id="project-id",
        transport="http",
        url="https://api.fieldy.ai/mcp",
        headers=None,
    )
    scope = "global" if global_scope else "project"
    project_id = None if global_scope else "project-id"
    database = MagicMock()
    with (
        patch("gobby.cli.mcp_oauth.get_daemon_client"),
        patch("gobby.cli.mcp_oauth.check_daemon_running", return_value=True),
        patch("gobby.cli.mcp_oauth.resolve_cli_mcp_project", return_value=(project_id, scope)),
        patch("gobby.cli.mcp_oauth.require_cli_database", return_value=database),
        patch("gobby.cli.mcp_oauth.LocalMCPManager") as registry,
        patch("gobby.cli.mcp_oauth.SecretStore"),
        patch("gobby.cli.mcp_oauth.authorize_server", new_callable=AsyncMock) as authorize,
        patch("gobby.cli.mcp_oauth.call_mcp_api", return_value={"success": True}) as api,
    ):
        registry.return_value.get_server.return_value = row
        result = CliRunner().invoke(
            mcp_proxy, ["auth", "fieldy"] + (["--global"] if global_scope else [])
        )
    assert result.exit_code == 0, result.output
    assert "Authorized MCP server: fieldy" in result.output
    assert authorize.await_args is not None
    assert authorize.await_args.args[0].id == "instance-id"
    payload = api.call_args.kwargs["json_data"]
    assert payload["requires_oauth"] is True and payload["scope"] == scope
    assert payload.get("project_id") == project_id


@pytest.mark.parametrize(
    ("error", "message"),
    [
        (RuntimeError("private-token-response"), "OAuth authorization failed (RuntimeError)"),
        (ValueError("private-token-response"), "OAuth authorization failed (ValueError)"),
        (click.ClickException("The MCP server did not request OAuth"), "did not request OAuth"),
    ],
)
def test_auth_failure_does_not_enable_oauth_or_expose_error_body(
    error: Exception, message: str
) -> None:
    row = SimpleNamespace(
        name="fieldy",
        id="instance-id",
        project_id="project-id",
        transport="http",
        url="https://api.fieldy.ai/mcp",
        headers=None,
    )
    with (
        patch("gobby.cli.mcp_oauth.get_daemon_client"),
        patch("gobby.cli.mcp_oauth.check_daemon_running", return_value=True),
        patch(
            "gobby.cli.mcp_oauth.resolve_cli_mcp_project", return_value=("project-id", "project")
        ),
        patch("gobby.cli.mcp_oauth.require_cli_database"),
        patch("gobby.cli.mcp_oauth.LocalMCPManager") as registry,
        patch("gobby.cli.mcp_oauth.SecretStore"),
        patch("gobby.cli.mcp_oauth.authorize_server", new_callable=AsyncMock) as authorize,
        patch("gobby.cli.mcp_oauth.call_mcp_api") as api,
    ):
        registry.return_value.get_server.return_value = row
        authorize.side_effect = error
        result = CliRunner().invoke(mcp_proxy, ["auth", "fieldy"])
    assert result.exit_code == 1
    assert "private-token-response" not in result.output
    assert message in result.output
    api.assert_not_called()


def test_loading_the_proxy_commands_does_not_import_the_oauth_client() -> None:
    probe = (
        "import sys; import gobby.cli.mcp_proxy; "
        "print(sorted(name for name in ('gobby.mcp_proxy.oauth', 'mcp.client.auth') "
        "if name in sys.modules))"
    )
    result = subprocess.run(
        [sys.executable, "-c", probe], capture_output=True, text=True, check=True, timeout=240
    )
    assert result.stdout.strip() == "[]", "the proxy command group imports the OAuth client"
