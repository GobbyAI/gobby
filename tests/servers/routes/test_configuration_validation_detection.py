"""Validation-detection preview validates a supplied config as PATCH does."""

from __future__ import annotations

from types import SimpleNamespace
from typing import Any, cast

import pytest
from fastapi import APIRouter, FastAPI
from fastapi.testclient import TestClient

from gobby.config.app import DaemonConfig
from gobby.servers.routes.configuration_validation_detection import (
    register_validation_detection_routes,
)
from gobby.storage.config_mutations import ConfigMutations, ConfigPatch, ConfigValidationError
from gobby.storage.config_repository import ConfigRepository
from gobby.storage.hub.protocol import HubDatabase

pytestmark = pytest.mark.unit

# JSON values that lax pydantic coerces to a bool but PATCH's strict JSON
# validation refuses.
_PATCH_REFUSED_FIELDS: tuple[tuple[str, object], ...] = (
    ("enabled", "false"),
    ("builtin_matchers_enabled", 1),
)


def _preview_client() -> TestClient:
    context = cast(
        Any,
        SimpleNamespace(
            get_config_snapshot=lambda: SimpleNamespace(active=DaemonConfig()),
        ),
    )
    router = APIRouter(prefix="/api/config")
    register_validation_detection_routes(router, context)
    app = FastAPI()
    app.include_router(router)
    return TestClient(app)


def test_preview_supplied_config_validates_as_patch(hub_db: HubDatabase) -> None:
    mutations = ConfigMutations(hub_db)
    revision = ConfigRepository(hub_db).current_revision()
    client = _preview_client()

    for field_name, value in _PATCH_REFUSED_FIELDS:
        key = f"validation_detection.{field_name}"
        with pytest.raises(
            ConfigValidationError, match=f"Invalid value for configuration key '{key}'"
        ):
            mutations.patch(expected_revision=revision, patch=ConfigPatch(values={key: value}))

    statuses = {
        field_name: client.post(
            "/api/config/validation-detection/preview",
            json={"command": "pytest", "config": {field_name: value}},
        ).status_code
        for field_name, value in _PATCH_REFUSED_FIELDS
    }

    assert statuses == dict.fromkeys(statuses, 400)
