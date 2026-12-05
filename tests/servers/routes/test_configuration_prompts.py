"""Prompt route writes reach long-lived Python loaders without a restart."""

from __future__ import annotations

from typing import Any

import pytest
from starlette.testclient import TestClient

from gobby.config.app import DaemonConfig
from gobby.prompts.loader import PromptLoader
from gobby.prompts.sync import sync_bundled_prompts
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.prompts import LocalPromptManager
from gobby.storage.tasks import LocalTaskManager
from tests.servers.conftest import TEST_FRONT_DOOR_IDENTITY, create_http_server

pytestmark = pytest.mark.unit


@pytest.fixture
def client(hub_db: HubDatabase) -> TestClient:
    sync_bundled_prompts(hub_db)
    server: Any = create_http_server(
        config=DaemonConfig(),
        database=hub_db,
        task_manager=LocalTaskManager(hub_db),
    )
    return TestClient(server.app, headers=TEST_FRONT_DOOR_IDENTITY)


def test_route_override_reaches_a_long_lived_loader(
    client: TestClient,
    hub_db: HubDatabase,
) -> None:
    path = client.get("/api/config/prompts?limit=1").json()["prompts"][0]["path"]
    loader = PromptLoader(db=hub_db)
    bundled = loader.load(path).content

    response = client.put(f"/api/config/prompts/{path}", json={"content": "Overridden body"})

    assert response.status_code == 200
    assert bundled != "Overridden body"
    assert loader.load(path).content == "Overridden body"


_SYNTHETIC_PATH = "synthetic/area/inherit"
_SYNTHETIC_VARIABLES = {"topic": {"type": "str", "required": True, "default": None}}


def _stored_override(hub_db: HubDatabase) -> tuple[str, str, str, dict[str, Any] | None]:
    record = LocalPromptManager(hub_db).get_override(_SYNTHETIC_PATH)
    assert record is not None
    return (record.content, record.description, record.version, record.variables)


def test_body_only_save_inherits_override_metadata(
    client: TestClient,
    hub_db: HubDatabase,
) -> None:
    first = client.put(
        f"/api/config/prompts/{_SYNTHETIC_PATH}",
        json={
            "content": (
                "---\n"
                "description: Synthetic override description\n"
                "version: '2.5'\n"
                "variables:\n"
                "  topic:\n"
                "    type: str\n"
                "    required: true\n"
                "    default: null\n"
                "---\n"
                "First body {{ topic }}"
            )
        },
    )
    assert first.status_code == 200

    response = client.put(
        f"/api/config/prompts/{_SYNTHETIC_PATH}",
        json={"content": "Second body {{ topic }}"},
    )

    assert response.status_code == 200
    assert response.json() == {"ok": True}
    assert _stored_override(hub_db) == (
        "Second body {{ topic }}",
        "Synthetic override description",
        "2.5",
        _SYNTHETIC_VARIABLES,
    )


def test_body_only_save_inherits_effective_metadata(
    client: TestClient,
    hub_db: HubDatabase,
) -> None:
    LocalPromptManager(hub_db).create_prompt(
        name=_SYNTHETIC_PATH,
        content="Bundled body {{ topic }}",
        description="Synthetic bundled description",
        version="3.1",
        variables=_SYNTHETIC_VARIABLES,
        scope="bundled",
    )

    response = client.put(
        f"/api/config/prompts/{_SYNTHETIC_PATH}",
        json={"content": "Edited body {{ topic }}"},
    )

    assert response.status_code == 200
    assert response.json() == {"ok": True}
    assert _stored_override(hub_db) == (
        "Edited body {{ topic }}",
        "Synthetic bundled description",
        "3.1",
        _SYNTHETIC_VARIABLES,
    )
