"""The CORS origins the app is built with under test mode.

Test mode replaces the configured origins with a wildcard. When the environment variable
``GOBBY_TEST_KEEP_CORS_ORIGINS`` is ``1`` the configured origins stay in force instead, so a test
daemon answers a preflight the way the product wiring does.
"""

from __future__ import annotations

from unittest.mock import MagicMock

import pytest
from fastapi.testclient import TestClient

from gobby.app_context import ServiceContainer
from gobby.config.app import DaemonConfig
from gobby.servers.http import HTTPServer
from gobby.storage.hub.protocol import HubDatabase

pytestmark = pytest.mark.unit

KEEP_VARIABLE = "GOBBY_TEST_KEEP_CORS_ORIGINS"
CONFIGURED = "https://app.example.test"
FOREIGN = "https://foreign.example.test"


def _preflight_answers(database: HubDatabase, *, test_mode: bool) -> dict[str, tuple[int, str]]:
    """The status and echoed origin of a preflight from the configured and a foreign origin."""
    services = ServiceContainer(
        database=database,
        session_manager=MagicMock(),
        task_manager=MagicMock(),
    )
    config = DaemonConfig(cors_origins=[CONFIGURED], test_mode=test_mode)
    client = TestClient(HTTPServer(services, test_mode=test_mode, startup_config=config).app)
    answers: dict[str, tuple[int, str]] = {}
    for label, origin in (("configured", CONFIGURED), ("foreign", FOREIGN)):
        response = client.options(
            "/api/tasks",
            headers={"Origin": origin, "Access-Control-Request-Method": "GET"},
        )
        echoed = response.headers.get("access-control-allow-origin", "")
        answers[label] = (response.status_code, echoed)
    return answers


def test_keep_variable_holds_configured_origins_under_test_mode(
    temp_db: HubDatabase, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.delenv(KEEP_VARIABLE, raising=False)
    wildcard = _preflight_answers(temp_db, test_mode=True)
    monkeypatch.setenv(KEEP_VARIABLE, "1")
    kept = _preflight_answers(temp_db, test_mode=True)
    product = _preflight_answers(temp_db, test_mode=False)

    assert wildcard["foreign"] == (200, FOREIGN), "test mode without the variable is no wildcard"
    assert product["foreign"][1] == "", "the product wiring echoes a foreign origin"
    assert kept == product, "the variable does not keep the configured origins under test mode"
