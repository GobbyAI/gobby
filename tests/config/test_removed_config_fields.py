"""Contract tests for config fields removed before the 0.5.0 release."""

from __future__ import annotations

import json
from unittest.mock import MagicMock

import pytest
from pydantic import BaseModel, ValidationError

from gobby.config.app import DaemonConfig
from gobby.config.code_index import CodeIndexConfig
from gobby.config.communications import CommunicationsConfig
from gobby.config.registry import is_removed_config_store_key
from gobby.config.tasks import TaskExpansionConfig
from gobby.storage.config_repository import ConfigRepository, UnknownStoredConfigKeyError
from gobby.storage.config_store import flatten_config
from gobby.storage.hub.protocol import HubDatabase, Row
from gobby.voice.providers import get_tts_provider_status

pytestmark = pytest.mark.unit

REMOVED_CODE_INDEX_FIELDS = {
    "auto_index_on_commit",
    "content_extensions",
    "exclude_patterns",
    "languages",
    "max_file_size_bytes",
    "qdrant_collection_prefix",
}
REMOVED_RESEARCH_FIELDS = {
    "codebase_research_enabled",
    "research_max_steps",
    "research_model",
    "research_system_prompt",
    "research_timeout",
    "web_research_enabled",
}
REMOVED_ACCESSORS = {
    "get_mcp_client_proxy_config",
    "get_memory_backup_config",
    "get_memory_config",
    "get_metrics_config",
    "get_project_verification_synthesis_config",
    "get_recommend_tools_config",
    "get_skills_config",
    "get_tool_summarizer_config",
}
REMOVED_CONFIG_STORE_ROWS = {
    "auth.api_token_hash": "retired-hash",
    "code_index.auto_index_on_commit": False,
    "code_index.content_extensions": [".txt"],
    "code_index.exclude_patterns": ["vendor"],
    "code_index.languages": ["python"],
    "code_index.max_file_size_bytes": 10,
    "code_index.qdrant_collection_prefix": "code_symbols_",
    "communications.inbound_enabled": False,
    "communications.outbound_enabled": False,
    "context_injection.enabled": False,
    "gobby-tasks.expansion.codebase_research_enabled": False,
    "gobby-tasks.expansion.research_max_steps": 3,
    "gobby-tasks.expansion.research_model": "claude/haiku",
    "gobby-tasks.expansion.research_system_prompt": "Research.",
    "gobby-tasks.expansion.research_timeout": 30,
    "gobby-tasks.expansion.web_research_enabled": False,
    "gobby_tasks.expansion.codebase_research_enabled": False,
    "gobby_tasks.expansion.research_max_steps": 3,
    "gobby_tasks.expansion.research_model": "claude/haiku",
    "gobby_tasks.expansion.research_system_prompt": "Research.",
    "gobby_tasks.expansion.research_timeout": 30,
    "gobby_tasks.expansion.web_research_enabled": False,
}


@pytest.mark.parametrize(
    ("model", "removed_fields"),
    [
        pytest.param(CodeIndexConfig, REMOVED_CODE_INDEX_FIELDS, id="code-index"),
        pytest.param(CommunicationsConfig, {"inbound_enabled", "outbound_enabled"}, id="comms"),
        pytest.param(TaskExpansionConfig, REMOVED_RESEARCH_FIELDS, id="task-expansion"),
    ],
)
def test_removed_fields_are_absent_from_config_models(
    model: type[BaseModel],
    removed_fields: set[str],
) -> None:
    assert removed_fields.isdisjoint(model.model_fields)


def test_context_injection_and_dead_accessors_are_absent_from_daemon_config() -> None:
    assert "context_injection" not in DaemonConfig.model_fields
    assert all(not hasattr(DaemonConfig, accessor) for accessor in REMOVED_ACCESSORS)


@pytest.mark.parametrize("field_name", sorted(REMOVED_CODE_INDEX_FIELDS))
def test_code_index_rejects_removed_fields(field_name: str) -> None:
    with pytest.raises(ValidationError, match="Extra inputs are not permitted"):
        CodeIndexConfig.model_validate({field_name: 1})


def test_flattened_defaults_emit_no_removed_config_paths() -> None:
    flattened = flatten_config(DaemonConfig().model_dump(mode="json", by_alias=True))

    assert all(not key.startswith("context_injection.") for key in flattened)
    assert REMOVED_CODE_INDEX_FIELDS.isdisjoint(
        key.removeprefix("code_index.") for key in flattened if key.startswith("code_index.")
    )
    assert {
        f"gobby-tasks.expansion.{field_name}" for field_name in REMOVED_RESEARCH_FIELDS
    }.isdisjoint(flattened)
    assert {
        "communications.inbound_enabled",
        "communications.outbound_enabled",
    }.isdisjoint(flattened)


def test_runtime_candidate_rejects_removed_config_fields() -> None:
    repository = ConfigRepository(MagicMock())

    with pytest.raises(UnknownStoredConfigKeyError):
        repository.runtime_candidate(dict(REMOVED_CONFIG_STORE_ROWS), {})


def test_endpoint_image_extraction_flag_row_is_not_swept() -> None:
    """The retired endpoint flag has no sweep entry, so a stored row fails closed."""
    key = "ai.generation.endpoints.lm-studio.vision_extract"

    assert is_removed_config_store_key(key) is False
    with pytest.raises(UnknownStoredConfigKeyError, match="vision_extract"):
        ConfigRepository(MagicMock()).runtime_candidate({key: True}, {})


def test_read_only_snapshot_skips_removed_rows_and_names_them() -> None:
    repository = ConfigRepository(MagicMock())
    rows: list[Row] = [
        {"key": key, "value": json.dumps(value), "revision": 1}
        for key, value in REMOVED_CONFIG_STORE_ROWS.items()
    ]

    with pytest.raises(UnknownStoredConfigKeyError):
        repository.snapshot_from_rows(MagicMock(), 1, rows)

    snapshot = repository.snapshot_from_rows(MagicMock(), 1, rows, unknown_keys="skip")

    assert snapshot.unknown_keys == tuple(REMOVED_CONFIG_STORE_ROWS)
    assert dict(snapshot.overrides) == {}


@pytest.mark.integration
def test_retired_auth_token_hash_row_is_deleted(hub_db: HubDatabase) -> None:
    repository = ConfigRepository(hub_db)
    with hub_db.transaction() as transaction:
        transaction.execute(
            "INSERT INTO config_store (key, value, is_secret, revision) VALUES (%s, %s, %s, %s)",
            (
                "auth.api_token_hash",
                json.dumps("retired-hash"),
                True,
                repository.current_revision(),
            ),
        )
    repository.reconcile_registry()
    assert (
        hub_db.fetchone("SELECT key FROM config_store WHERE key = %s", ("auth.api_token_hash",))
        is None
    )

    unknown = "unexpected.operator_auth_field"
    with hub_db.transaction() as transaction:
        transaction.execute(
            "INSERT INTO config_store (key, value, is_secret, revision) VALUES (%s, %s, %s, %s)",
            (unknown, json.dumps("unrecognized"), False, repository.current_revision()),
        )
    with pytest.raises(UnknownStoredConfigKeyError, match=unknown):
        repository.reconcile_registry()
    assert hub_db.fetchone("SELECT key FROM config_store WHERE key = %s", (unknown,)) is not None


@pytest.mark.integration
def test_retired_voice_config_rows_are_deleted(hub_db: HubDatabase) -> None:
    repository = ConfigRepository(hub_db)
    retired_values = {
        "voice.tts_chatterbox_max_generation_tokens": 100,
        "voice.tts_mps_memory_limit_gb": 4.0,
        "voice.tts_temperature": 0.5,
    }
    revision = repository.current_revision()
    with hub_db.transaction() as transaction:
        for key, value in {**retired_values, "voice.tts_device": "cpu"}.items():
            transaction.execute(
                "INSERT INTO config_store (key, value, is_secret, revision) VALUES (%s, %s, %s, %s)",
                (key, json.dumps(value), False, revision),
            )

    repository.reconcile_registry()

    row = hub_db.fetchone(
        "SELECT key FROM config_store WHERE key = ANY(%s)", (list(retired_values),)
    )
    assert row is None
    assert repository.read().overrides["voice.tts_device"] == "cpu"


@pytest.mark.integration
def test_stored_retired_tts_provider_reports_unknown(hub_db: HubDatabase) -> None:
    repository = ConfigRepository(hub_db)
    provider = "unknown-test-provider"
    key = "voice.tts_provider"
    revision = repository.current_revision()
    with hub_db.transaction() as transaction:
        transaction.execute(
            "INSERT INTO config_store (key, value, is_secret, revision) VALUES (%s, %s, %s, %s)",
            (key, json.dumps(provider), False, revision),
        )

    repository.reconcile_registry()
    snapshot = repository.read()
    config = repository.runtime_candidate(dict(snapshot.overrides), snapshot.secret_bindings)

    assert snapshot.overrides[key] == provider
    assert get_tts_provider_status(config.voice).reason == f"Unknown TTS provider: {provider}"
