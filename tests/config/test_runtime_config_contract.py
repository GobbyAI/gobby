"""Cross-language runtime configuration contract generation tests."""

from __future__ import annotations

import json
import subprocess
import sys
from pathlib import Path

import pytest
from pydantic import ValidationError

from gobby.config.app import DaemonConfig
from gobby.config.cron import CronConfig
from gobby.config.registry import (
    CONFIG_REGISTRY,
    ConfigKeySpec,
    ConfigRegistry,
    ConfigVisibility,
    config_structured_identity_field,
    config_structured_reference_fields,
    is_removed_config_store_key,
)
from gobby.config.tasks import load_project_task_protection_policy
from gobby.hooks.grok_pending_context import P2P_MAX_PER_SELECTION
from gobby.hooks.pending_messages import (
    PENDING_MESSAGE_CONTEXT_BUDGET,
    PENDING_MESSAGE_INLINE_LIMIT,
)
from gobby.storage.config_mutations import ConfigMutations, ConfigValidationError
from scripts import generate_runtime_config_contract as generator

REPOSITORY_ROOT = Path(__file__).resolve().parents[2]
GENERATOR = REPOSITORY_ROOT / "scripts" / "generate_runtime_config_contract.py"
CONTRACT = (
    REPOSITORY_ROOT / "crates" / "gcore" / "assets" / "config" / "runtime_config_contract.json"
)
WEB_VECTORS = REPOSITORY_ROOT / "web" / "src" / "api" / "runtimeConfigCodecVectors.gen.ts"
POLICY_VECTORS = (
    REPOSITORY_ROOT
    / "crates"
    / "gcore"
    / "src"
    / "config"
    / "tests"
    / "fixtures"
    / "contract_policy_vectors.json"
)
VALIDATION_CARRIER = (
    REPOSITORY_ROOT / "crates" / "gruntime" / "assets" / "runtime_config_validation.json"
)
PRIVATE_ENTRY_FIELDS = ("key", "daemonKey", "identityField")
PYTHON_ROWS: tuple[dict[str, object], ...] = (
    {"key": "first", "seq": 0},
    {"key": "second", "seq": 1},
)
RUST_ONLY_ROW: dict[str, object] = {
    "key": "rust.timeout",
    "seq": 2,
    "rustOnly": True,
    "pattern": False,
    "type": "integer",
    "default": 7,
    "description": "Rust-only timeout.",
    "namespace": "rust",
    "visibility": "public",
    "activation": "live",
    "secrecy": "none",
    "machineExport": False,
    "sourcePath": "rust.timeout",
    "schema": {"type": "int", "ge": 1},
    "fields": [],
}


def _generated(flag: str) -> bytes:
    result = subprocess.run(
        [sys.executable, str(GENERATOR), flag],
        cwd=REPOSITORY_ROOT,
        check=False,
        capture_output=True,
    )
    assert result.returncode == 0, result.stderr.decode()
    return result.stdout


def test_checked_in_contract_matches_registry() -> None:
    """The checked-in Rust contract must equal fresh output, Rust-only rows included."""
    assert _generated("--stdout") == CONTRACT.read_bytes()


def test_cron_shell_pipe_drain_grace_contract() -> None:
    field = "shell_pipe_drain_grace_ms"
    key = f"cron.{field}"
    entry = next(entry for entry in _entries(_contract()) if entry["key"] == key)
    assert entry["activation"] == "live"
    assert entry["default"] == CronConfig().shell_pipe_drain_grace_ms == 50
    for value in (0, 250):
        assert CronConfig.model_validate({field: value}).shell_pipe_drain_grace_ms == value
    for invalid in (-1, 251, "50", 50.0, True, None):
        with pytest.raises(ValidationError, match=field):
            CronConfig.model_validate({field: invalid})


def test_native_hook_mailbox_defaults_match_python() -> None:
    expected = {
        "hooks.pending_message_context_budget": PENDING_MESSAGE_CONTEXT_BUDGET,
        "hooks.pending_message_inline_limit": PENDING_MESSAGE_INLINE_LIMIT,
        "hooks.grok_pending_message_selection": P2P_MAX_PER_SELECTION,
    }
    defaults = {
        entry["key"]: entry["default"]
        for entry in _entries(_contract())
        if entry.get("key") in expected
    }
    assert defaults == expected


def test_spawn_cap_default_and_minimum() -> None:
    assert DaemonConfig().max_active_agents == 20
    assert DaemonConfig(max_active_agents=1).max_active_agents == 1
    assert DaemonConfig(max_active_agents=1000).max_active_agents == 1000
    with pytest.raises(ValidationError, match="max_active_agents"):
        DaemonConfig(max_active_agents=1001)
    with pytest.raises(ValidationError, match="max_active_agents"):
        DaemonConfig(max_active_agents=0)


@pytest.mark.parametrize("limit", ["description_prompt_bytes", "description_output_bytes"])
def test_mcp_description_limits_require_positive_bytes(limit: str) -> None:
    key = f"mcp_client_proxy.{limit}"
    spec = CONFIG_REGISTRY.resolve(key)
    assert ConfigMutations._validate_value(spec, key, 1) == 1
    for invalid in (0, -1):
        with pytest.raises(ConfigValidationError, match=limit):
            ConfigMutations._validate_value(spec, key, invalid)


def test_workflow_tdd_skill_default_matches_native_contract() -> None:
    default = DaemonConfig().workflow.model_dump().get("tdd_skill")
    assert isinstance(default, str) and default
    entries = [entry for entry in _entries(_contract()) if entry.get("key") == "workflow.tdd_skill"]
    assert [entry["default"] for entry in entries] == [default]


@pytest.mark.parametrize("declaration", ["fixture-check", None], ids=["override", "null"])
def test_workflow_tdd_skill_accepts_override_and_null(declaration: str | None) -> None:
    config = DaemonConfig.model_validate({"workflow": {"tdd_skill": declaration}})
    values = config.workflow.model_dump()
    assert "tdd_skill" in values
    assert values["tdd_skill"] == declaration


@pytest.mark.parametrize(
    ("field", "default"),
    [
        pytest.param("ownership_release_lock_timeout_ms", 1000, id="lock"),
        pytest.param("ownership_release_statement_timeout_ms", 5000, id="statement"),
    ],
)
def test_workflow_ownership_release_timeout_contract(field: str, default: int) -> None:
    assert DaemonConfig().workflow.model_dump().get(field) == default
    entries = [entry for entry in _entries(_contract()) if entry.get("key") == f"workflow.{field}"]
    assert [(entry["type"], entry["default"]) for entry in entries] == [("integer", default)]

    configured = DaemonConfig.model_validate({"workflow": {field: 250}})
    assert configured.workflow.model_dump()[field] == 250
    for invalid in (0, -1, 2.5, "250", None, True):
        with pytest.raises(ValidationError, match=field):
            DaemonConfig.model_validate({"workflow": {field: invalid}})


def test_workflow_checkout_root_cache_contract() -> None:
    field = "checkout_root_cache_max_entries"
    assert DaemonConfig().workflow.model_dump().get(field) == 1024
    entries = [entry for entry in _entries(_contract()) if entry.get("key") == f"workflow.{field}"]
    assert [(entry["type"], entry["default"]) for entry in entries] == [("integer", 1024)]

    configured = DaemonConfig.model_validate({"workflow": {field: 3}})
    assert configured.workflow.model_dump()[field] == 3
    for invalid in (0, -1, 2.5, "3", None, True):
        with pytest.raises(ValidationError, match=field):
            DaemonConfig.model_validate({"workflow": {field: invalid}})


def test_checked_in_web_codec_vectors_match_registry() -> None:
    """The generated web codec-vector fixture must equal fresh registry output."""
    assert _generated("--stdout-web") == WEB_VECTORS.read_bytes()


def _contract() -> dict[str, object]:
    loaded: dict[str, object] = json.loads(CONTRACT.read_bytes())
    return loaded


def _python_contract() -> dict[str, object]:
    contract = _contract()
    python_keys = {spec.key for spec in CONFIG_REGISTRY.specs}
    for section, name_field in (("exactKeys", "key"), ("patterns", "pattern")):
        entries = contract[section]
        assert isinstance(entries, list)
        contract[section] = [entry for entry in entries if entry[name_field] in python_keys]
    return contract


def _entries(contract: dict[str, object]) -> list[dict[str, object]]:
    entries: list[dict[str, object]] = []
    for section in ("exactKeys", "patterns"):
        value = contract[section]
        assert isinstance(value, list)
        entries.extend(value)
    return entries


def test_contract_carries_private_carrier_metadata() -> None:
    """Python-owned rows record daemonKey and the identity field where applicable."""
    contract = _python_contract()
    specs = {spec.key: spec for spec in CONFIG_REGISTRY.specs}
    for entry in _entries(contract):
        name = entry.get("key", entry.get("pattern"))
        assert isinstance(name, str)
        spec = specs[name]
        assert entry["daemonKey"] is (spec.source_path is not None), name
        if config_structured_reference_fields(spec):
            assert entry["identityField"] == config_structured_identity_field(spec).name
        else:
            assert "identityField" not in entry, name
    removed = contract["removedKeys"]
    assert isinstance(removed, dict)
    assert all(is_removed_config_store_key(key) for key in removed["keys"])
    assert all(is_removed_config_store_key(section) for section in removed["sections"])
    assert "memory_usefulness" in removed["sections"]


def test_public_schema_is_the_public_contract_projection() -> None:
    """Python's public schema omits carrier metadata and Rust-owned entries."""
    properties: dict[str, object] = {}
    for entry in _entries(_python_contract()):
        if entry["visibility"] != ConfigVisibility.PUBLIC.value:
            continue
        name = entry.get("key", entry.get("pattern"))
        assert isinstance(name, str)
        properties[name] = {
            field: value for field, value in entry.items() if field not in PRIVATE_ENTRY_FIELDS
        }
    schema = CONFIG_REGISTRY.json_schema(ConfigVisibility.PUBLIC)
    assert schema["properties"] == properties


def test_checked_in_policy_vectors_match_python() -> None:
    """The Rust policy vectors must equal fresh output from Python's own code paths."""
    assert _generated("--stdout-policy-vectors") == POLICY_VECTORS.read_bytes()


def test_checked_in_validation_carrier_matches_registry() -> None:
    """Rust's validator must equal fresh output, Rust-only rows and Python's schema included."""
    assert _generated("--stdout-validation-carrier") == VALIDATION_CARRIER.read_bytes()


@pytest.fixture
def carrier_registry_path(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Path:
    registry = ConfigRegistry(
        (ConfigKeySpec("first", int, 1), ConfigKeySpec("second", int, 2)),
        (),
    )
    path = tmp_path / "registry.json"
    monkeypatch.setattr(generator, "CONFIG_REGISTRY", registry)
    monkeypatch.setattr(generator, "AUTHORED_REGISTRY_PATH", path, raising=False)
    return path


def test_validation_carrier_uses_authored_sequence(carrier_registry_path: Path) -> None:
    carrier_registry_path.write_text(
        json.dumps({"entries": [{"key": "first", "seq": 580}, {"key": "second", "seq": 12}]}),
        encoding="utf-8",
    )
    specs = generator.build_validation_carrier()["specs"]
    assert isinstance(specs, list)
    assert [spec["key"] for spec in specs] == ["second", "first"]
    assert [spec["schema"] for spec in specs] == [{"type": "int"}] * 2


@pytest.mark.parametrize(
    ("entries", "message"),
    [
        ([{"key": "first", "seq": 1}, {"key": "first", "seq": 2}], "Duplicate registry key: first"),
        (
            [{"key": "first", "seq": 1}, {"key": "second", "seq": 1}],
            "Duplicate registry sequence: 1",
        ),
        ([{"key": "first", "seq": 1}], "missing authored keys: second"),
        (
            [{"key": "first", "seq": 1}, {"key": "second", "seq": 2}, {"key": "extra", "seq": 3}],
            "unexpected authored keys: extra",
        ),
        (
            [{"key": "first", "seq": 1, "rustOnly": True}, {"key": "second", "seq": 2}],
            "Rust-only registry key also defined by Python: first",
        ),
        (
            [*PYTHON_ROWS, {**RUST_ONLY_ROW, "rustOnly": False}],
            "rustOnly must be true: rust.timeout",
        ),
        (
            [*PYTHON_ROWS, {**RUST_ONLY_ROW, "pattern": True}],
            "Unsupported Rust-only pattern: rust.timeout",
        ),
        (
            [*PYTHON_ROWS, {**RUST_ONLY_ROW, "fields": [{"name": "id"}]}],
            "Unsupported Rust-only structured fields: rust.timeout",
        ),
        (
            [
                *PYTHON_ROWS,
                {
                    **RUST_ONLY_ROW,
                    "schema": {
                        "type": "nullable",
                        "schema": {"type": "function-after", "function": "f", "schema": {}},
                    },
                },
            ],
            "Unsupported Rust-only function schema: rust.timeout",
        ),
    ],
)
def test_validation_carrier_refuses_inconsistent_registry(
    carrier_registry_path: Path, entries: list[dict[str, object]], message: str
) -> None:
    carrier_registry_path.write_text(json.dumps({"entries": entries}), encoding="utf-8")
    with pytest.raises(ValueError, match=message):
        generator.build_validation_carrier()
    with pytest.raises(ValueError, match=message):
        generator.build_contract()


def test_rust_only_row_is_kept_in_both_generated_files(carrier_registry_path: Path) -> None:
    """A marked row comes from the authored registry, in order and without its mark."""
    entries = [{"key": "first", "seq": 3}, RUST_ONLY_ROW, {"key": "second", "seq": 1}]
    carrier_registry_path.write_text(json.dumps({"entries": entries}), encoding="utf-8")

    specs = generator.build_validation_carrier()["specs"]
    assert isinstance(specs, list)
    assert [spec["key"] for spec in specs] == ["second", "rust.timeout", "first"]
    assert specs[1] == {
        "key": "rust.timeout",
        "pattern": False,
        "visibility": "public",
        "activation": "live",
        "secrecy": "none",
        "sourcePath": "rust.timeout",
        "placeholders": [],
        "referenceFields": [],
        "schema": {"type": "int", "ge": 1},
        "fields": [],
    }

    exact_keys = generator.build_contract()["exactKeys"]
    assert isinstance(exact_keys, list)
    assert [entry["key"] for entry in exact_keys] == ["first", "rust.timeout", "second"]
    assert exact_keys[1] == {
        "key": "rust.timeout",
        "type": "integer",
        "default": 7,
        "description": "Rust-only timeout.",
        "namespace": "rust",
        "visibility": "public",
        "activation": "live",
        "secrecy": "none",
        "machineExport": False,
        "daemonKey": True,
    }


def test_restricted_rust_only_row_is_named_when_the_contract_omits_it(
    carrier_registry_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    """The contract holds no restricted rows, so the generator says which one it left out."""
    entries = [*PYTHON_ROWS, {**RUST_ONLY_ROW, "visibility": "restricted"}]
    carrier_registry_path.write_text(json.dumps({"entries": entries}), encoding="utf-8")

    exact_keys = generator.build_contract()["exactKeys"]
    assert isinstance(exact_keys, list)
    assert [entry["key"] for entry in exact_keys] == ["first", "second"]
    assert "rust.timeout" in capsys.readouterr().err


def test_task_protection_validate_roots_still_enforced_by_its_loader(tmp_path: Path) -> None:
    """validate_roots stays with its loader; DaemonConfig never reaches it (R16)."""
    marker = tmp_path / ".gobby" / "project.json"
    marker.parent.mkdir()
    marker.write_text(
        json.dumps({"task_protection_policy": {"subtree_roots": ["not-a-root"]}}),
        encoding="utf-8",
    )
    with pytest.raises(ValueError, match="Invalid task_protection_policy"):
        load_project_task_protection_policy(str(tmp_path))
    marker.write_text(
        json.dumps({"task_protection_policy": {"subtree_roots": ["#7"]}}), encoding="utf-8"
    )
    assert load_project_task_protection_policy(str(tmp_path)).subtree_roots == ["#7"]
