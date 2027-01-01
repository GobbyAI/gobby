"""Python's per-key validation answers, recorded for gruntime's ``validate_value``.

``crates/gruntime/tests/fixtures/config_validation_corpus.json`` holds what
``ConfigMutations._validate_value`` stores or refuses for every function-free
per-key schema (validator ports add their own cases), plus the
``json.loads``/``json.dumps``, ``float.__repr__`` and ``==`` vectors gruntime's
``json.rs`` reproduces. ``casefold_python.json`` holds ``str.casefold`` and
``str.lower`` for every code point each changes. Running this file regenerates both from the product code
with no edit; the tests compare the checked-in bytes.

Python's validation message is ``str(ValidationError)``. gruntime answers the
``ConfigMutations._validation_detail`` form instead; those cases carry the
parity-waiver id that names the difference.

Python's per-key path validates the registry's bare field type, so it stores a
value the DaemonConfig field's own limits (ge, le, gt, ...) refuse. gruntime
refuses it. Each such case keeps Python's ``stored`` answer and adds the refusal
those limits derive, under the one-way field-limits waiver id.
"""

from __future__ import annotations

import json
import math
import platform
import sys
import unicodedata
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path
from typing import Literal, cast

import pydantic
import pydantic_core
import pytest
from pydantic import BaseModel, TypeAdapter, ValidationError
from pydantic_core import to_jsonable_python

from gobby.config.ai import (
    AIConfig,
    CascadeConsumerConfig,
    ChoiceConsumerConfig,
    DecisionEndpointConfig,
    DecisionOverrides,
    DecisionsConfig,
    GenerationConfig,
    GenerationEndpointConfig,
    ModelMetadataAlias,
    RerankConsumerConfig,
    ScoreConsumerConfig,
)
from gobby.config.app import DaemonConfig, McpExposureConfig
from gobby.config.bin_freshness import BinFreshnessConfig
from gobby.config.code_index import CodeIndexConfig
from gobby.config.communications import CommunicationsConfig
from gobby.config.cron import CronConfig
from gobby.config.database_concurrency import DatabaseConcurrencyConfig
from gobby.config.extensions import WebhookEndpointConfig
from gobby.config.feature_base import FeatureCandidateConfig
from gobby.config.features import (
    ChatConfig,
    MetricsConfig,
    ToolResultOffloadConfig,
)
from gobby.config.hooks import HookTimeoutConfig
from gobby.config.logging import LoggingSettings
from gobby.config.persistence import (
    EmbeddingsConfig,
    FalkorConfig,
    MemoryBackupConfig,
    MemoryConfig,
    MemoryDreamConfig,
    QdrantConfig,
)
from gobby.config.registry import (
    CONFIG_REGISTRY,
    ConfigFieldSpec,
    ConfigPatternSpec,
    RegistrySpec,
    UnknownConfigKeyError,
)
from gobby.config.servers import MCPClientProxyConfig, WebSocketSettings
from gobby.config.sessions import (
    ContextHandoffConfig,
    MessageTrackingConfig,
    SessionLifecycleConfig,
)
from gobby.config.skills import HubConfig, SkillsConfig
from gobby.config.system_loops import AutomationLoopConfig
from gobby.config.tasks import WorkflowConfig
from gobby.config.ui import UIConfig
from gobby.config.validation_detection import ValidationCommandWrapper
from gobby.config.validation_matchers import ValidationCommandMatcher
from gobby.config.voice import OpenAICompatibleAudioBindingConfig, VoiceConfig
from gobby.llm.sdk_utils import minimum_additional_context_limit
from gobby.storage.config_mutations import ConfigMutations, ConfigValidationError
from gobby.telemetry.config import TelemetrySettings
from scripts.generate_runtime_config_contract import _validated_annotation

pytestmark = pytest.mark.unit

REPOSITORY_ROOT = Path(__file__).resolve().parents[2]
FIXTURES = REPOSITORY_ROOT / "crates" / "gruntime" / "tests" / "fixtures"
CORPUS_PATH = FIXTURES / "config_validation_corpus.json"
CASEFOLD_PATH = FIXTURES / "casefold_python.json"
CARRIER_PATH = REPOSITORY_ROOT / "crates" / "gruntime" / "assets" / "runtime_config_validation.json"
REGISTRY_PATH = (
    REPOSITORY_ROOT / "crates" / "gcore" / "assets" / "config" / "runtime_config_registry.json"
)
DETAIL_WAIVER = "a1-config.patch.validation-detail"
FIELD_LIMIT_WAIVER = "a1-config.per-key.field-limits"
PROBE_SEGMENT = "probe"
BRANCHES = {"json-or-python": "json_schema", "lax-or-strict": "strict_schema"}
SKIPPED_NODE_KEYS = frozenset({"metadata", "serialization", "config", "function"})
FINGERPRINT_SKIPPED_KEYS = frozenset({"metadata", "serialization", "ref", "schema_ref", "cls"})
GENERIC_PROBES = (
    "null",
    "true",
    "false",
    "0",
    "1",
    "-1",
    "1.5",
    "0.0",
    "18446744073709551616",
    '""',
    '"x"',
    '"\\u00df"',
    "[]",
    '["x"]',
    "[1]",
    "{}",
    '{"a": 1}',
    '{"a": "x"}',
)
REPEAT_PROBES = ("null",)
NON_FINITE_PROBE = "1e400"
# D18 known-bad rows: code points ICU4X 2.1's Unicode 17.0 data folds and lowers and
# Python's Unicode 16.0 tables leave unassigned, measured by gruntime's case mapping test.
CASEFOLD_D18 = (
    *(f"{code:X}" for code in range(0x16EA0, 0x16EB9)),
    *("A7CE", "A7D2", "A7D4"),
)
JSON_TEXTS = (
    '{"b": 1, "a": 2}',
    '{"a": 1, "b": 2, "a": 3}',
    "-0",
    "-0.0",
    "123456789012345678901234567890",
    "-123456789012345678901234567890",
    "1E2",
    "1e-7",
    "0.1",
    "1e22",
    '"\\u00e9\\n\\t\\"\\\\\\u0001\\u007f"',
    '"\\ud83d\\ude00"',
    '"é\U0001f600"',
    '[1, 1.0, true, null, "x", {"k": []}]',
)
NATIVE_REJECTED_JSON = ("NaN", "Infinity", "-Infinity", '"\\ud800"', '["\\udfff"]')
FLOAT_REPR_TEXTS = (
    "1.0",
    "0.1",
    "-0.0",
    "1e16",
    "1e15",
    "1e22",
    "1.1805916207174113e+21",
    "1e-4",
    "1e-5",
    "5e-324",
    "1.7976931348623157e308",
    "123456789012345678.0",
    "0.30000000000000004",
)
PY_EQ_PAIRS = (
    ("1", "1.0"),
    ("true", "1"),
    ("false", "0"),
    ("0", "-0.0"),
    ("[1]", "[1.0]"),
    ('{"a": 1, "b": 2}', '{"b": 2, "a": 1}'),
    ('"1"', "1"),
    ("null", "false"),
    ("1e400", "1e400"),
    ("[true]", "[1]"),
    ("18446744073709551616", "1.8446744073709552e19"),
    ("18446744073709551617", "1.8446744073709552e19"),
    ('{"a": [1, {"b": null}]}', '{"a": [1.0, {"b": null}]}'),
    ("[1, 2]", "[2, 1]"),
)


@dataclass(frozen=True)
class ProbeKey:
    """One concrete storage key with the annotation and default it validates."""

    key: str
    annotation: object
    owner: RegistrySpec | ConfigFieldSpec


# "type": the field's type check refuses before the validator can run.
Expectation = Literal["accept", "reject", "effect", "type"]


@dataclass(frozen=True)
class PortCase:
    """One validator port case: a model-level input, or a per-key write when ``key`` is set.

    ``want`` maps a dotted path in the stored dump to the value an ``effect`` case
    must produce there. ``scope`` records only those top-level fields of the dump,
    which keeps whole-daemon cases small.
    """

    port: str
    function: str
    expect: Expectation
    value: object
    model: type[BaseModel] | None = None
    key: str | None = None
    want: tuple[tuple[str, object], ...] = ()
    scope: tuple[str, ...] = ()


AI = "gobby.config.ai"
FEATURE = "gobby.config.feature_base.FeatureCandidateConfig"
WRAPPER = "gobby.config.validation_detection.ValidationCommandWrapper"
MATCHER = "gobby.config.validation_matchers.ValidationCommandMatcher"
APP = "gobby.config.app"
FEATURES = "gobby.config.features"
PERSISTENCE = "gobby.config.persistence"
SERVERS = "gobby.config.servers"
SESSIONS = "gobby.config.sessions"
INJECTION_FORMAT = "gobby.config.skills.SkillsConfig.validate_injection_format"
PATH_VALIDATOR = (
    "pydantic._internal._generate_schema.GenerateSchema._path_schema.<locals>.path_validator"
)
# Each port file's rows (validators.md section 2, as corrected by the pair 23 ruling).
PORT_FUNCTIONS: dict[str, tuple[str, ...]] = {
    "urls": (
        f"{AI}.GenerationEndpointConfig.validate_api_base",
        f"{AI}.DecisionEndpointConfig.validate_api_base",
        "gobby.config.communications.CommunicationsConfig.validate_webhook_base_url",
        "gobby.config.extensions.WebhookEndpointConfig.validate_url",
        "gobby.config.persistence.QdrantConfig.validate_url",
        "gobby.config.persistence.EmbeddingsConfig.validate_api_base",
        "gobby.config.skills.HubConfig.validate_base_url",
        "gobby.config.voice.OpenAICompatibleAudioBindingConfig.validate_url",
    ),
    "ai": (
        f"{AI}.GenerationEndpointConfig.validate_endpoint",
        f"{AI}.GenerationConfig.reject_removed_local_config",
        f"{AI}.GenerationConfig.validate_endpoint_names",
        f"{AI}.GenerationConfig.clamp_candidate_timeouts",
        f"{AI}.GenerationConfig.validate_profile_defaults",
        f"{AI}.ModelMetadataAlias.normalize_source_key",
        f"{AI}.ModelMetadataAlias.validate_target",
        f"{AI}._DecisionConsumerConfig.require_evaluation_for_enforce",
        f"{AI}.CascadeConsumerConfig.validate_accept_band",
        f"{AI}.DecisionEndpointConfig.validate_decisions",
        f"{AI}.DecisionOverrides.drop_unset_entries",
        f"{AI}.DecisionsConfig.validate_routes",
        f"{AI}.AIConfig.validate_model_metadata_aliases",
        f"{FEATURE}.coerce_legacy_candidate",
        f"{FEATURE}.validate_candidate_label",
        f"{FEATURE}.normalize_reasoning_effort",
    ),
    "validation_detection": (
        f"{WRAPPER}.validate_id",
        f"{WRAPPER}.validate_label",
        f"{MATCHER}.validate_id",
        f"{MATCHER}.validate_label",
        f"{MATCHER}.validate_bounded_inputs",
    ),
    # Pair 25-26 also carries DaemonConfig's model validators (V17, V18, V22, V23):
    # every DaemonConfig case runs them (gobby#22918 ruling).
    "misc": (
        f"{APP}.McpExposureConfig._funnel_port_is_allowed",
        f"{APP}.DaemonConfig._ui_and_funnel_ports_differ",
        f"{APP}.DaemonConfig.apply_generation_profile_defaults",
        f"{APP}.DaemonConfig.validate_mcp_allowed_hosts",
        f"{APP}.DaemonConfig.validate_port",
        f"{APP}.DaemonConfig.validate_health_check_interval",
        f"{APP}.DaemonConfig.reject_removed_config_sections",
        f"{APP}.DaemonConfig.validate_hook_timeout_order",
        "gobby.config.bin_freshness.BinFreshnessConfig.validate_non_negative_seconds",
        "gobby.config.bin_freshness.BinFreshnessConfig.validate_positive_seconds",
        "gobby.config.cron.CronConfig.validate_check_interval",
        "gobby.config.cron.CronConfig.validate_max_concurrent",
        "gobby.config.cron.CronConfig.validate_running_timeout",
        "gobby.config.cron.CronConfig.validate_stale_run_grace",
        "gobby.config.database_concurrency.DatabaseConcurrencyConfig.validate_concurrency_value",
        "gobby.config.feature_base.FeatureDefaultConfig.populate_and_validate_candidates",
        f"{FEATURES}.ToolResultOffloadConfig.validate_size_relationships",
        f"{FEATURES}.MetricsConfig.validate_list_limit",
        f"{FEATURES}.ChatConfig.validate_default_mode",
        f"{FEATURES}.ChatConfig.cap_attachment_total_by_file_product",
        "gobby.config.logging.LoggingSettings.validate_positive",
        "gobby.config.logging.LoggingSettings.validate_positive_float",
        f"{PERSISTENCE}.FalkorConfig.validate_password",
        f"{PERSISTENCE}.FalkorConfig.validate_score",
        f"{PERSISTENCE}.EmbeddingsConfig.validate_dim",
        f"{PERSISTENCE}.MemoryDreamConfig.validate_positive_int",
        f"{PERSISTENCE}.MemoryDreamConfig.validate_positive_float",
        f"{PERSISTENCE}.MemoryDreamConfig.validate_confidence",
        f"{PERSISTENCE}.MemoryConfig.reject_removed_keys",
        f"{PERSISTENCE}.MemoryConfig.validate_probability",
        f"{PERSISTENCE}.MemoryConfig.validate_positive_links",
        f"{PERSISTENCE}.MemoryConfig.validate_half_life",
        f"{PERSISTENCE}.MemoryConfig.validate_edge_half_life",
        f"{PERSISTENCE}.MemoryConfig.validate_cluster_expansion",
        f"{PERSISTENCE}.MemoryConfig.validate_cluster_min_cluster_size",
        f"{PERSISTENCE}.MemoryConfig.validate_cluster_min_samples",
        f"{PERSISTENCE}.MemoryConfig.validate_backend",
        f"{SERVERS}.WebSocketSettings.validate_port",
        f"{SERVERS}.WebSocketSettings.validate_positive",
        f"{SERVERS}.MCPClientProxyConfig.validate_connect_timeout",
        f"{SERVERS}.MCPClientProxyConfig.validate_timeout",
        f"{SERVERS}.MCPClientProxyConfig.validate_min_similarity",
        f"{SERVERS}.MCPClientProxyConfig.validate_top_k",
        f"{SESSIONS}.MessageTrackingConfig.validate_positive",
        f"{SESSIONS}.SessionLifecycleConfig.validate_positive",
        f"{SESSIONS}.ContextHandoffConfig.validate_threshold_order",
        INJECTION_FORMAT,
        "gobby.config.system_loops.AutomationLoopConfig.validate_interval",
        "gobby.config.tasks.WorkflowConfig.validate_timeout",
        "gobby.config.ui.UIConfig.validate_port",
        "gobby.config.ui.UIConfig.validate_mode",
        "gobby.config.voice.VoiceConfig.validate_openai_compatible_audio_provider_ids",
        "gobby.telemetry.config.TelemetrySettings.validate_sample_rate",
        PATH_VALIDATOR,
    ),
    "hooks": ("gobby.config.hooks.HookTimeoutConfig.normalize_additional_context_limits",),
    "code_index": (
        "gobby.config.code_index.CodeIndexConfig.validate_nightly_repair_cron",
        "gobby.config.code_index.CodeIndexConfig.validate_nightly_repair_timezone",
    ),
    "hooks_floor": (
        "gobby.config.hooks.HookTimeoutConfig.require_context_limit_floor",
        "gobby.config.hooks.HookTimeoutConfig.normalize_additional_context_limits",
    ),
}
# Validators that never raise: their cases show the effect instead of a refusal.
# validate_profile_defaults only sees items FeatureCandidateConfig already accepted.
NEVER_RAISING = frozenset(
    {
        f"{AI}.GenerationConfig.clamp_candidate_timeouts",
        f"{AI}.GenerationConfig.validate_profile_defaults",
        f"{AI}.DecisionOverrides.drop_unset_entries",
        f"{FEATURE}.coerce_legacy_candidate",
        f"{APP}.DaemonConfig.apply_generation_profile_defaults",
        "gobby.config.cron.CronConfig.validate_check_interval",
        INJECTION_FORMAT,
        PATH_VALIDATOR,
    }
)
ENDPOINT = {"api_base": "https://example.com/v1", "model": "m"}
DECISION_ROUTE = {"api_base": "https://example.com", "model": "m"}
ALIAS = {"provider": "droid", "provider_model_id": "x", "openrouter_model_id": "a/b"}
QUOTED = 'it\'s "q"\x01\U0001f600'


def _url_cases() -> list[PortCase]:
    api_base = f"{AI}.GenerationEndpointConfig.validate_api_base"
    accepted = (
        "HTTPS://Example.com:443/v1",
        "\u3000https://example.com\x1c",
        "http://[::1]:8080",
        "https://example.com:",
        "https://ex\tample.com",
        # ``int`` reads at most 4300 digits, leading zeros included.
        f"https://example.com:{'443':0>4300}",
    )
    refused = (
        "",
        " ",
        "ftp://example.com",
        "example.com:80",
        "https://",
        "https:///path",
        "https://exa mple.com",
        "https://user:pw@example.com",
        "https://@example.com",
        "https://example.com:65536",
        "https://example.com:+80",
        "https://example.com:\u0663",
        "https://example.com:x",
        "https://[::1",
        "https://exa\uff0fmple.com",
        f"https://example.com:{'443':0>4301}",
    )
    cases = [
        PortCase(
            "urls", api_base, "accept", {**ENDPOINT, "api_base": url}, GenerationEndpointConfig
        )
        for url in accepted
    ]
    cases += [
        PortCase(
            "urls", api_base, "reject", {**ENDPOINT, "api_base": url}, GenerationEndpointConfig
        )
        for url in refused
    ]
    decision = f"{AI}.DecisionEndpointConfig.validate_api_base"
    webhook = "gobby.config.extensions.WebhookEndpointConfig.validate_url"
    audio = "gobby.config.voice.OpenAICompatibleAudioBindingConfig.validate_url"
    binding = {"provider": "p", "url": "https://example.com/v1", "model": "m"}
    cases += [
        PortCase("urls", decision, "accept", {"api_base": None}, DecisionEndpointConfig),
        PortCase("urls", decision, "accept", DECISION_ROUTE, DecisionEndpointConfig),
        PortCase(
            "urls",
            decision,
            "reject",
            {**DECISION_ROUTE, "api_base": "ws://h"},
            DecisionEndpointConfig,
        ),
        PortCase(
            "urls",
            "gobby.config.communications.CommunicationsConfig.validate_webhook_base_url",
            "accept",
            {"webhook_base_url": ""},
            CommunicationsConfig,
        ),
        PortCase(
            "urls",
            "gobby.config.communications.CommunicationsConfig.validate_webhook_base_url",
            "reject",
            {"webhook_base_url": "mailto:ops@example.com"},
            CommunicationsConfig,
        ),
        PortCase(
            "urls", webhook, "accept", {"name": "w", "url": " http://h/x "}, WebhookEndpointConfig
        ),
        PortCase("urls", webhook, "reject", {"name": "w", "url": "h/x"}, WebhookEndpointConfig),
        PortCase(
            "urls",
            webhook,
            "accept",
            [{"name": "w", "url": "https://h"}],
            key="hook_extensions.webhooks.endpoints",
        ),
        PortCase(
            "urls",
            webhook,
            "reject",
            [{"name": "w", "url": "https://:1"}],
            key="hook_extensions.webhooks.endpoints",
        ),
        PortCase(
            "urls",
            "gobby.config.persistence.QdrantConfig.validate_url",
            "accept",
            {"url": None},
            QdrantConfig,
        ),
        PortCase(
            "urls",
            "gobby.config.persistence.QdrantConfig.validate_url",
            "reject",
            {"url": "qdrant://h:6333"},
            QdrantConfig,
        ),
        PortCase(
            "urls",
            "gobby.config.persistence.EmbeddingsConfig.validate_api_base",
            "accept",
            {"api_base": "http://localhost:1234/v1"},
            EmbeddingsConfig,
        ),
        PortCase(
            "urls",
            "gobby.config.persistence.EmbeddingsConfig.validate_api_base",
            "reject",
            {"api_base": "localhost:1234"},
            EmbeddingsConfig,
        ),
        PortCase(
            "urls",
            "gobby.config.skills.HubConfig.validate_base_url",
            "accept",
            {"type": "skillsmp", "base_url": "https://hub.example"},
            HubConfig,
        ),
        PortCase(
            "urls",
            "gobby.config.skills.HubConfig.validate_base_url",
            "reject",
            {"type": "skillsmp", "base_url": "https://a:b@hub.example"},
            HubConfig,
        ),
        PortCase("urls", audio, "accept", binding, OpenAICompatibleAudioBindingConfig),
        PortCase(
            "urls",
            audio,
            "reject",
            {**binding, "url": "file:///x"},
            OpenAICompatibleAudioBindingConfig,
        ),
        PortCase("urls", audio, "accept", [binding], key="voice.openai_compatible_audio"),
        PortCase(
            "urls", audio, "reject", [{**binding, "url": "  "}], key="voice.openai_compatible_audio"
        ),
    ]
    return cases


def _generation_cases() -> list[PortCase]:
    endpoint = f"{AI}.GenerationEndpointConfig.validate_endpoint"
    generation = f"{AI}.GenerationConfig"
    return [
        PortCase(
            "ai",
            endpoint,
            "accept",
            {**ENDPOINT, "wire_api": "responses"},
            GenerationEndpointConfig,
        ),
        PortCase("ai", endpoint, "reject", {**ENDPOINT, "model": " \t"}, GenerationEndpointConfig),
        PortCase(
            "ai",
            endpoint,
            "reject",
            {**ENDPOINT, "wire_api": "responses", "protocol": "lmstudio"},
            GenerationEndpointConfig,
        ),
        # The field validator refuses first, so the model validator never runs.
        PortCase(
            "ai", endpoint, "reject", {"api_base": "ftp://h", "model": ""}, GenerationEndpointConfig
        ),
        PortCase("ai", f"{generation}.reject_removed_local_config", "accept", {}, GenerationConfig),
        PortCase(
            "ai",
            f"{generation}.reject_removed_local_config",
            "reject",
            {"local": {}, "timeout_seconds": "x", "bogus": 1},
            GenerationConfig,
        ),
        PortCase(
            "ai",
            f"{generation}.validate_endpoint_names",
            "accept",
            {"endpoints": {"lm-studio_2": ENDPOINT}},
            GenerationConfig,
        ),
        PortCase(
            "ai",
            f"{generation}.validate_endpoint_names",
            "reject",
            {
                "endpoints": {
                    "ok": ENDPOINT,
                    "Bad": ENDPOINT,
                    QUOTED: ENDPOINT,
                    "x\n": ENDPOINT,
                    "_x": ENDPOINT,
                }
            },
            GenerationConfig,
        ),
        PortCase(
            "ai",
            f"{generation}.validate_endpoint_names",
            "reject",
            {"endpoints": {"Bad": {**ENDPOINT, "api_base": "ftp://h"}}},
            GenerationConfig,
        ),
        PortCase(
            "ai",
            f"{generation}.clamp_candidate_timeouts",
            "effect",
            {"timeout_seconds": 10, "candidate_timeout_seconds": 30},
            GenerationConfig,
            want=(("candidate_timeout_seconds", 10.0), ("cli_candidate_timeout_seconds", 10.0)),
        ),
        PortCase(
            "ai",
            f"{generation}.clamp_candidate_timeouts",
            "accept",
            {
                "timeout_seconds": 30,
                "candidate_timeout_seconds": 30,
                "cli_candidate_timeout_seconds": 1,
            },
            GenerationConfig,
        ),
        PortCase(
            "ai",
            f"{generation}.validate_profile_defaults",
            "effect",
            {
                "profile_defaults": {
                    "feature_high": [
                        "claude/claude-sonnet-4-5",
                        "claude/Sonnet",
                        "codex/x",
                        "codex/x",
                    ],
                    "feature_low": [],
                }
            },
            GenerationConfig,
            want=(
                (
                    "profile_defaults.feature_high",
                    [
                        {"candidate": "claude/sonnet", "reasoning_effort": None},
                        {"candidate": "codex/x", "reasoning_effort": None},
                    ],
                ),
            ),
        ),
    ]


def _decision_cases() -> list[PortCase]:
    consumer = f"{AI}._DecisionConsumerConfig.require_evaluation_for_enforce"
    band = f"{AI}.CascadeConsumerConfig.validate_accept_band"
    decisions = f"{AI}.DecisionEndpointConfig.validate_decisions"
    drop = f"{AI}.DecisionOverrides.drop_unset_entries"
    routes = f"{AI}.DecisionsConfig.validate_routes"
    evaluated = {"mode": "enforce", "evaluated_model": "m", "evaluated_backend": "b"}
    refused_endpoints = (
        {"long_context": True, "wire_api": "workers-ai"},
        {"wire_api": "openrouter-decisions", "backend_max_state_tokens": 64001},
        {"wire_api": "openrouter-decisions", "backend_max_question_tokens": 32001},
        {"api_base": "https://example.com"},
        {"wire_api": "workers-ai", "model": "clef-pro"},
        {"max_input_tokens": 65536},
        {"long_context": True, "max_input_tokens": 300000},
        {"max_request_bytes": 32770},
        {"identity_contract": "model_card", "wire_api": "openrouter-decisions"},
    )
    return [
        PortCase("ai", consumer, "accept", evaluated, ChoiceConsumerConfig),
        PortCase("ai", consumer, "reject", {"mode": "enforce"}, ChoiceConsumerConfig),
        PortCase(
            "ai",
            consumer,
            "reject",
            {"mode": "enforce", "evaluated_model": "m"},
            RerankConsumerConfig,
        ),
        PortCase("ai", consumer, "accept", {"mode": "shadow"}, ScoreConsumerConfig),
        PortCase(
            "ai",
            consumer,
            "reject",
            {"mode": "enforce", "accept_below": 0.9, "accept_above": 0.1},
            CascadeConsumerConfig,
        ),
        PortCase("ai", band, "accept", {**evaluated, "accept_below": 0.2}, CascadeConsumerConfig),
        PortCase(
            "ai", band, "reject", {"accept_below": 0.5, "accept_above": 0.5}, CascadeConsumerConfig
        ),
        PortCase("ai", decisions, "accept", {}, DecisionEndpointConfig),
        PortCase(
            "ai",
            decisions,
            "accept",
            {"wire_api": "openrouter-decisions", "long_context": True, "max_request_bytes": 32771},
            DecisionEndpointConfig,
        ),
        PortCase(
            "ai",
            decisions,
            "accept",
            {"wire_api": "workers-ai", "model": "clef-flash"},
            DecisionEndpointConfig,
        ),
        *(
            PortCase("ai", decisions, "reject", value, DecisionEndpointConfig)
            for value in refused_endpoints
        ),
        PortCase("ai", decisions, "reject", {"api_base": "https://example.com"}, DecisionsConfig),
        PortCase(
            "ai",
            drop,
            "effect",
            {
                "choice": {},
                "noul": {"timeout_seconds": 2, "wire_api": "systemone"},
                "box": {"timeout_seconds": 3},
            },
            DecisionOverrides,
            want=(("choice", None), ("noul", None), ("box.timeout_seconds", 3.0)),
        ),
        PortCase("ai", drop, "accept", {"score": DECISION_ROUTE}, DecisionOverrides),
        PortCase("ai", routes, "accept", {"overrides": {"choice": {}}}, DecisionsConfig),
        PortCase(
            "ai",
            routes,
            "accept",
            {"overrides": {"box": {**DECISION_ROUTE, "wire_api": "openrouter-decisions"}}},
            DecisionsConfig,
        ),
        PortCase(
            "ai", routes, "reject", {"overrides": {"noul": {"timeout_seconds": 3}}}, DecisionsConfig
        ),
        PortCase(
            "ai",
            routes,
            "reject",
            {"overrides": {"score": {"model": "m", "timeout_seconds": 3}}},
            DecisionsConfig,
        ),
        PortCase("ai", routes, "reject", {"overrides": {"box": DECISION_ROUTE}}, DecisionsConfig),
    ]


def _alias_and_candidate_cases() -> list[PortCase]:
    source = f"{AI}.ModelMetadataAlias.normalize_source_key"
    target = f"{AI}.ModelMetadataAlias.validate_target"
    unique = f"{AI}.AIConfig.validate_model_metadata_aliases"
    aliases = "ai.model_metadata_aliases"
    return [
        PortCase(
            "ai",
            source,
            "effect",
            {
                "provider": " DROID\u2003",
                "provider_model_id": "Stra\u00dfe-\u0130-\u03a3\u0391\u03a3",
                "openrouter_model_id": "a/b",
            },
            ModelMetadataAlias,
            want=(
                ("provider", "droid"),
                ("provider_model_id", "strasse-i\u0307-\u03c3\u03b1\u03c3"),
            ),
        ),
        PortCase(
            "ai",
            source,
            "reject",
            {**ALIAS, "provider": "\x1f", "provider_model_id": " "},
            ModelMetadataAlias,
        ),
        PortCase("ai", source, "accept", [ALIAS], key=aliases),
        PortCase("ai", source, "reject", [ALIAS, {**ALIAS, "provider": ""}], key=aliases),
        PortCase(
            "ai",
            target,
            "effect",
            {**ALIAS, "openrouter_model_id": " A/B "},
            ModelMetadataAlias,
            want=(("openrouter_model_id", "A/B"),),
        ),
        PortCase(
            "ai", target, "reject", {**ALIAS, "openrouter_model_id": "\u2028"}, ModelMetadataAlias
        ),
        PortCase("ai", target, "reject", [{**ALIAS, "openrouter_model_id": "\u3000"}], key=aliases),
        PortCase(
            "ai",
            unique,
            "accept",
            {"model_metadata_aliases": [ALIAS, {**ALIAS, "provider": "codex"}]},
            AIConfig,
        ),
        PortCase(
            "ai",
            unique,
            "reject",
            {"model_metadata_aliases": [ALIAS, {**ALIAS, "provider": " Droid "}]},
            AIConfig,
        ),
        *_candidate_cases(),
    ]


def _candidate_cases() -> list[PortCase]:
    legacy = f"{FEATURE}.coerce_legacy_candidate"
    label = f"{FEATURE}.validate_candidate_label"
    effort = f"{FEATURE}.normalize_reasoning_effort"
    return [
        PortCase(
            "ai",
            legacy,
            "effect",
            " codex / gpt ",
            FeatureCandidateConfig,
            want=(("candidate", "codex/gpt"),),
        ),
        PortCase("ai", legacy, "accept", {"candidate": "codex/gpt"}, FeatureCandidateConfig),
        PortCase(
            "ai",
            legacy,
            "accept",
            ["codex/gpt", {"candidate": "claude/opus"}],
            key="chat.candidates",
        ),
        PortCase(
            "ai", legacy, "accept", ["codex/gpt"], key="ai.generation.profile_defaults.feature_high"
        ),
        PortCase("ai", label, "reject", {"candidate": "codex"}, FeatureCandidateConfig),
        PortCase("ai", label, "reject", {"candidate": f"{QUOTED}/"}, FeatureCandidateConfig),
        PortCase("ai", label, "reject", {"candidate": " local:x/m"}, FeatureCandidateConfig),
        # Per key, `*.candidates` falls back to the str or Mapping branch when the
        # model branch refuses, and takes the model branch when it accepts.
        PortCase("ai", label, "accept", ["codex", " /m"], key="memory.dream.candidates"),
        PortCase(
            "ai",
            label,
            "effect",
            [{"candidate": " a / b "}, " a / b "],
            key="chat.candidates",
            want=(("0.candidate", "a/b"), ("1", " a / b ")),
        ),
        PortCase(
            "ai",
            label,
            "effect",
            {"candidate": " a / b "},
            FeatureCandidateConfig,
            want=(("candidate", "a/b"),),
        ),
        PortCase(
            "ai",
            legacy,
            "effect",
            [" a / b "],
            key="ai.generation.profile_defaults.feature_high",
            want=(("0.candidate", "a/b"),),
        ),
        PortCase(
            "ai",
            label,
            "reject",
            [{"candidate": "codex"}],
            key="ai.generation.profile_defaults.feature_low",
        ),
        PortCase(
            "ai",
            effort,
            "effect",
            {"candidate": "a/b", "reasoning_effort": " \u0130HIGH "},
            FeatureCandidateConfig,
            want=(("reasoning_effort", "i\u0307high"),),
        ),
        PortCase(
            "ai",
            effort,
            "effect",
            {"candidate": "a/b", "reasoning_effort": "\t"},
            FeatureCandidateConfig,
            want=(("reasoning_effort", None),),
        ),
        PortCase(
            "ai",
            effort,
            "reject",
            {"candidate": "a/b", "reasoning_effort": 5},
            FeatureCandidateConfig,
        ),
        PortCase(
            "ai",
            effort,
            "accept",
            [{"candidate": "a/b", "reasoning_effort": True}],
            key="session_summary.candidates",
        ),
    ]


def _validation_detection_cases() -> list[PortCase]:
    wrapper = {"id": "w", "label": "Wrapper"}
    matcher = {"id": "m", "label": "Matcher"}
    return [
        PortCase(
            "validation_detection",
            f"{WRAPPER}.validate_id",
            "effect",
            {**wrapper, "id": "\x1c w \x85"},
            ValidationCommandWrapper,
            want=(("id", "w"),),
        ),
        PortCase(
            "validation_detection",
            f"{WRAPPER}.validate_id",
            "reject",
            {"id": "\u2029", "label": " "},
            ValidationCommandWrapper,
        ),
        PortCase(
            "validation_detection",
            f"{WRAPPER}.validate_label",
            "effect",
            {**wrapper, "label": " L\u200b "},
            ValidationCommandWrapper,
            want=(("label", "L\u200b"),),
        ),
        PortCase(
            "validation_detection",
            f"{WRAPPER}.validate_label",
            "reject",
            [{**wrapper, "label": "\u3000"}],
            key="validation_detection.wrapper_rules",
        ),
        PortCase(
            "validation_detection",
            f"{WRAPPER}.validate_id",
            "accept",
            [wrapper],
            key="validation_detection.wrapper_rules",
        ),
        PortCase(
            "validation_detection",
            f"{MATCHER}.validate_id",
            "reject",
            {**matcher, "id": "\x0b\x0c"},
            ValidationCommandMatcher,
        ),
        PortCase(
            "validation_detection",
            f"{MATCHER}.validate_id",
            "accept",
            [matcher],
            key="validation_detection.custom_matchers",
        ),
        PortCase(
            "validation_detection",
            f"{MATCHER}.validate_label",
            "reject",
            [matcher, {**matcher, "label": ""}],
            key="validation_detection.custom_matchers",
        ),
        PortCase(
            "validation_detection",
            f"{MATCHER}.validate_label",
            "effect",
            {**matcher, "label": "\u00a0Lint\u00a0"},
            ValidationCommandMatcher,
            want=(("label", "Lint"),),
        ),
        PortCase(
            "validation_detection",
            f"{MATCHER}.validate_bounded_inputs",
            "accept",
            {**matcher, "bounded_inputs": True, "languages": ["python"]},
            ValidationCommandMatcher,
        ),
        PortCase(
            "validation_detection",
            f"{MATCHER}.validate_bounded_inputs",
            "reject",
            {**matcher, "bounded_inputs": True},
            ValidationCommandMatcher,
        ),
        # A refused field stops the model validator, so only the id error is reported.
        PortCase(
            "validation_detection",
            f"{MATCHER}.validate_bounded_inputs",
            "reject",
            {**matcher, "id": " ", "bounded_inputs": True},
            ValidationCommandMatcher,
        ),
        PortCase(
            "validation_detection",
            f"{MATCHER}.validate_bounded_inputs",
            "reject",
            [{**matcher, "bounded_inputs": True}],
            key="validation_detection.custom_matchers",
        ),
    ]


FieldRow = tuple[str, type[BaseModel], str, tuple[object, ...], tuple[object, ...]]
DREAM = f"{PERSISTENCE}.MemoryDreamConfig"
MEMORY = f"{PERSISTENCE}.MemoryConfig"
PROXY = f"{SERVERS}.MCPClientProxyConfig"
NON_NEGATIVE = "gobby.config.bin_freshness.BinFreshnessConfig.validate_non_negative_seconds"
POSITIVE_SECONDS = "gobby.config.bin_freshness.BinFreshnessConfig.validate_positive_seconds"
CONCURRENCY = (
    "gobby.config.database_concurrency.DatabaseConcurrencyConfig.validate_concurrency_value"
)
LOG_POSITIVE = "gobby.config.logging.LoggingSettings.validate_positive"
# (function, model, field, accepted values, refused values): one single-field case each.
MISC_FIELDS: tuple[FieldRow, ...] = (
    (NON_NEGATIVE, BinFreshnessConfig, "initial_delay_seconds", (0, 0.5), (-0.5,)),
    (NON_NEGATIVE, BinFreshnessConfig, "jitter_seconds", (-0.0,), (-1,)),
    (POSITIVE_SECONDS, BinFreshnessConfig, "interval_seconds", (0.001,), (0, -0.0)),
    (POSITIVE_SECONDS, BinFreshnessConfig, "github_timeout_seconds", (), (-1,)),
    (
        "gobby.config.cron.CronConfig.validate_max_concurrent",
        CronConfig,
        "max_concurrent_jobs",
        (1,),
        (0,),
    ),
    (
        "gobby.config.cron.CronConfig.validate_running_timeout",
        CronConfig,
        "running_timeout_seconds",
        (60,),
        (59,),
    ),
    (
        "gobby.config.cron.CronConfig.validate_stale_run_grace",
        CronConfig,
        "stale_run_grace_seconds",
        (0,),
        (-1,),
    ),
    (
        CONCURRENCY,
        DatabaseConcurrencyConfig,
        "pool_max_size",
        ("auto", 3),
        ("AUTO", True, 0, -1, 1.5, "3", None),
    ),
    (CONCURRENCY, DatabaseConcurrencyConfig, "coverage_max_concurrency", (1,), (0,)),
    (f"{FEATURES}.MetricsConfig.validate_list_limit", MetricsConfig, "list_limit", (0,), (-1,)),
    (
        f"{FEATURES}.ChatConfig.validate_default_mode",
        ChatConfig,
        "default_mode",
        ("bypass", "plan"),
        ("x", "Plan", QUOTED),
    ),
    (LOG_POSITIVE, LoggingSettings, "max_size_mb", (1,), (0,)),
    (LOG_POSITIVE, LoggingSettings, "allow_audit_queue_capacity", (), (-1,)),
    (
        "gobby.config.logging.LoggingSettings.validate_positive_float",
        LoggingSettings,
        "allow_audit_shutdown_timeout_seconds",
        (0.5,),
        (0, -0.0),
    ),
    (
        f"{PERSISTENCE}.FalkorConfig.validate_password",
        FalkorConfig,
        "password",
        (None, "pa$$w0rd~"),
        ("", "a b", "a　b", "a\x1cb", "a\x7f", "a\x01", "é", "é \x01"),
    ),
    (
        f"{PERSISTENCE}.FalkorConfig.validate_score",
        FalkorConfig,
        "graph_min_score",
        (0, 1, 0.5),
        (1.5, -0.1),
    ),
    (f"{PERSISTENCE}.EmbeddingsConfig.validate_dim", EmbeddingsConfig, "dim", (1,), (0,)),
    (f"{DREAM}.validate_positive_int", MemoryDreamConfig, "max_tokens", (1,), (0,)),
    (f"{DREAM}.validate_positive_int", MemoryDreamConfig, "run_retention_days", (), (-3,)),
    (
        f"{DREAM}.validate_positive_float",
        MemoryDreamConfig,
        "work_unit_timeout_seconds",
        (0.1,),
        (0, -0.0),
    ),
    (
        f"{DREAM}.validate_positive_float",
        MemoryDreamConfig,
        "evidence_phase_timeout_seconds",
        (),
        (-1,),
    ),
    (
        f"{DREAM}.validate_confidence",
        MemoryDreamConfig,
        "min_action_confidence",
        (0, 1),
        (1.01, -0.01),
    ),
    (f"{MEMORY}.validate_probability", MemoryConfig, "crossref_threshold", (0.0,), (1.1,)),
    (f"{MEMORY}.validate_probability", MemoryConfig, "code_link_min_score", (1,), (-0.5,)),
    (f"{MEMORY}.validate_positive_links", MemoryConfig, "crossref_max_links", (1,), (0,)),
    (f"{MEMORY}.validate_half_life", MemoryConfig, "temporal_decay_half_life_days", (0,), (-1,)),
    (f"{MEMORY}.validate_edge_half_life", MemoryConfig, "edge_half_life_days", (0.5,), (-0.5,)),
    (
        f"{MEMORY}.validate_cluster_expansion",
        MemoryConfig,
        "cluster_expansion_per_entity",
        (0,),
        (-1,),
    ),
    (
        f"{MEMORY}.validate_cluster_min_cluster_size",
        MemoryConfig,
        "cluster_min_cluster_size",
        (2,),
        (1,),
    ),
    (
        f"{MEMORY}.validate_cluster_min_samples",
        MemoryConfig,
        "cluster_min_samples",
        (None, 1),
        (0,),
    ),
    (
        f"{MEMORY}.validate_backend",
        MemoryConfig,
        "backend",
        ("null", "local"),
        ("remote", QUOTED, ""),
    ),
    (
        f"{SERVERS}.WebSocketSettings.validate_port",
        WebSocketSettings,
        "port",
        (1024, 65535),
        (1023, 65536),
    ),
    (
        f"{SERVERS}.WebSocketSettings.validate_positive",
        WebSocketSettings,
        "ping_interval",
        (1,),
        (0,),
    ),
    (
        f"{SERVERS}.WebSocketSettings.validate_positive",
        WebSocketSettings,
        "ping_timeout",
        (),
        (-1,),
    ),
    (f"{PROXY}.validate_connect_timeout", MCPClientProxyConfig, "connect_timeout", (0.5,), (0,)),
    (f"{PROXY}.validate_connect_timeout", MCPClientProxyConfig, "refresh_timeout", (), (-1,)),
    (f"{PROXY}.validate_timeout", MCPClientProxyConfig, "proxy_timeout", (1,), (0,)),
    (f"{PROXY}.validate_timeout", MCPClientProxyConfig, "tool_timeout", (), (-5,)),
    (
        f"{PROXY}.validate_min_similarity",
        MCPClientProxyConfig,
        "min_similarity",
        (0, 1),
        (1.5, -0.1),
    ),
    (f"{PROXY}.validate_top_k", MCPClientProxyConfig, "top_k", (1,), (0,)),
    (
        f"{SESSIONS}.MessageTrackingConfig.validate_positive",
        MessageTrackingConfig,
        "poll_interval",
        (0.1,),
        (0,),
    ),
    (
        f"{SESSIONS}.MessageTrackingConfig.validate_positive",
        MessageTrackingConfig,
        "debounce_delay",
        (),
        (-1,),
    ),
    (
        f"{SESSIONS}.SessionLifecycleConfig.validate_positive",
        SessionLifecycleConfig,
        "active_session_pause_minutes",
        (1,),
        (0,),
    ),
    (
        f"{SESSIONS}.SessionLifecycleConfig.validate_positive",
        SessionLifecycleConfig,
        "workflow_audit_retention_days",
        (),
        (-1,),
    ),
    (
        "gobby.config.system_loops.AutomationLoopConfig.validate_interval",
        AutomationLoopConfig,
        "interval_seconds",
        (1,),
        (0,),
    ),
    ("gobby.config.ui.UIConfig.validate_port", UIConfig, "port", (1024,), (1023, 70000)),
    (
        "gobby.config.ui.UIConfig.validate_mode",
        UIConfig,
        "mode",
        ("dev", "auto", "production"),
        ("Auto", ""),
    ),
    (
        "gobby.telemetry.config.TelemetrySettings.validate_sample_rate",
        TelemetrySettings,
        "trace_sample_rate",
        (0, 1.0),
        (2.0, -0.1),
    ),
)


def _field_cases() -> list[PortCase]:
    cases: list[PortCase] = []
    for function, model, field, accepted, refused in MISC_FIELDS:
        cases += [PortCase("misc", function, "accept", {field: value}, model) for value in accepted]
        cases += [PortCase("misc", function, "reject", {field: value}, model) for value in refused]
    # Every field is validated; errors come back in field definition order.
    cases += [
        PortCase(
            "misc",
            NON_NEGATIVE,
            "reject",
            {"jitter_seconds": -1, "interval_seconds": 0, "initial_delay_seconds": -1},
            BinFreshnessConfig,
        ),
        PortCase(
            "misc", LOG_POSITIVE, "reject", {"backup_count": 0, "max_size_mb": 0}, LoggingSettings
        ),
    ]
    return cases


def _daemon(
    function: str,
    expect: Expectation,
    value: dict[str, object],
    want: tuple[tuple[str, object], ...] = (),
    scope: tuple[str, ...] = (),
) -> PortCase:
    """A whole-daemon case, recording only the fields it names (a full dump is ~23 KB)."""
    fields = scope or tuple(dict.fromkeys([*value, *(path.split(".")[0] for path, _ in want)]))
    return PortCase(
        "misc",
        f"{APP}.DaemonConfig.{function}",
        expect,
        value,
        DaemonConfig,
        want=want,
        scope=fields or ("daemon_port",),
    )


def _daemon_cases() -> list[PortCase]:
    funnel = {"mcp_exposure": {"mode": "funnel", "port": 443}}
    low = [{"candidate": "claude/sonnet"}]
    defaults: dict[str, object] = {"ai": {"generation": {"profile_defaults": {"feature_low": low}}}}
    static_low = [{"candidate": "codex/gpt-5.6-luna"}, {"candidate": "claude/haiku"}]
    summary = ("session_summary",)
    hosts = (
        "Host.ts.net",
        "http://h",
        "h:123456",
        "*.ts.net",
        "",
        "h:",
        "h\n",
        "ĥ",
        QUOTED,
        "[::G]",
    )
    removed = (
        "conductor",
        "memory_recall_helper",
        "memory_recall",
        "memory_usefulness",
        "memory_sync",
        "local",
    )
    return [
        _daemon(
            "_ui_and_funnel_ports_differ",
            "accept",
            {**funnel, "ui_exposure": {"mode": "tailnet", "port": 8443}},
        ),
        _daemon(
            "_ui_and_funnel_ports_differ",
            "accept",
            {**funnel, "ui_exposure": {"mode": "off", "port": 443}},
        ),
        _daemon(
            "_ui_and_funnel_ports_differ",
            "reject",
            {**funnel, "ui_exposure": {"mode": "tailnet", "port": 443}},
        ),
        _daemon(
            "validate_mcp_allowed_hosts",
            "accept",
            {"mcp_allowed_hosts": ["myhost.ts.net:8443", "[::1]:*", "a-b", "h:0"]},
        ),
        *(
            _daemon("validate_mcp_allowed_hosts", "reject", {"mcp_allowed_hosts": ["ok", host]})
            for host in hosts
        ),
        _daemon("validate_port", "accept", {"daemon_port": 1024}),
        _daemon("validate_port", "accept", {"daemon_port": 65535}),
        _daemon("validate_port", "reject", {"daemon_port": 1023}),
        _daemon("validate_port", "reject", {"daemon_port": 65536}),
        _daemon("validate_health_check_interval", "accept", {"daemon_health_check_interval": 1}),
        _daemon(
            "validate_health_check_interval", "accept", {"daemon_health_check_interval": 300.0}
        ),
        _daemon("validate_health_check_interval", "reject", {"daemon_health_check_interval": 0.5}),
        _daemon(
            "validate_health_check_interval", "reject", {"daemon_health_check_interval": 300.5}
        ),
        _daemon("reject_removed_config_sections", "accept", {}),
        *(
            _daemon("reject_removed_config_sections", "reject", {section: {}})
            for section in removed
        ),
        # The checks run in a fixed order, whatever order the input lists the sections in.
        _daemon(
            "reject_removed_config_sections",
            "reject",
            {"local": {}, "memory_sync": {}, "conductor": {}},
        ),
        _daemon(
            "validate_hook_timeout_order",
            "accept",
            {
                "workflow": {"timeout": 20.5},
                "hooks": {"adapter_timeout": 29.5, "provider_timeout": 31},
            },
        ),
        _daemon("validate_hook_timeout_order", "reject", {"workflow": {"timeout": 20}}),
        _daemon("validate_hook_timeout_order", "reject", {"hooks": {"adapter_timeout": 30}}),
        _daemon("validate_hook_timeout_order", "reject", {"hooks": {"provider_timeout": 30}}),
        # A zero workflow timeout becomes the 24 s default before the ladder is checked.
        _daemon(
            "validate_hook_timeout_order",
            "reject",
            {"workflow": {"timeout": 0}, "hooks": {"adapter_timeout": 24}},
        ),
        _daemon("apply_generation_profile_defaults", "accept", {"daemon_port": 60887}),
        _daemon(
            "apply_generation_profile_defaults",
            "effect",
            defaults,
            want=(("session_summary.candidates.0.candidate", "claude/sonnet"),),
            scope=summary,
        ),
        # An explicit list equal to the static profile default counts as omitted.
        _daemon(
            "apply_generation_profile_defaults",
            "effect",
            {**defaults, "session_summary": {"candidates": static_low}},
            want=(("session_summary.candidates", [{**low[0], "reasoning_effort": None}]),),
            scope=summary,
        ),
        _daemon(
            "apply_generation_profile_defaults",
            "effect",
            {**defaults, "session_summary": {"candidates": ["claude/opus"]}},
            want=(("session_summary.candidates.0.candidate", "claude/opus"),),
            scope=summary,
        ),
        _daemon(
            "apply_generation_profile_defaults",
            "effect",
            {**defaults, "session_summary": {"candidates": []}},
            want=(("session_summary.candidates", []),),
            scope=summary,
        ),
        # Another profile's static list is an explicit choice.
        _daemon(
            "apply_generation_profile_defaults",
            "effect",
            {
                "ai": {"generation": {"profile_defaults": {"feature_mid": low}}},
                "session_summary": {"profile": "feature_mid", "candidates": static_low},
            },
            want=(("session_summary.candidates.0.candidate", "codex/gpt-5.6-luna"),),
            scope=summary,
        ),
        # The aliased section and the nested ones take the defaults too.
        _daemon(
            "apply_generation_profile_defaults",
            "effect",
            {
                "ai": {
                    "generation": {
                        "profile_defaults": dict.fromkeys(
                            ("feature_low", "feature_mid", "feature_high"), low
                        )
                    }
                }
            },
            want=(
                ("gobby_tasks.expansion.candidates.0.candidate", "claude/sonnet"),
                ("memory.dream.candidates.0.candidate", "claude/sonnet"),
                ("chat.candidates.0.candidate", "claude/sonnet"),
            ),
            scope=("gobby_tasks", "memory", "chat", "pipelines", "session_feedback"),
        ),
    ]


def _misc_model_cases() -> list[PortCase]:
    funnel = f"{APP}.McpExposureConfig._funnel_port_is_allowed"
    populate = "gobby.config.feature_base.FeatureDefaultConfig.populate_and_validate_candidates"
    offload = f"{FEATURES}.ToolResultOffloadConfig.validate_size_relationships"
    attachments = f"{FEATURES}.ChatConfig.cap_attachment_total_by_file_product"
    handoff = f"{SESSIONS}.ContextHandoffConfig.validate_threshold_order"
    removed = f"{MEMORY}.reject_removed_keys"
    interval = "gobby.config.cron.CronConfig.validate_check_interval"
    workflow = "gobby.config.tasks.WorkflowConfig.validate_timeout"
    voice = "gobby.config.voice.VoiceConfig.validate_openai_compatible_audio_provider_ids"
    product = {
        "attachment_max_file_bytes": 10,
        "attachment_max_files_per_message": 2,
        "attachment_max_total_bytes_per_message": 20,
    }

    def bindings(*providers: str) -> dict[str, object]:
        return {
            "openai_compatible_audio": [
                {"provider": provider, "url": "https://example.com/v1", "model": "m"}
                for provider in providers
            ]
        }

    opus = {"candidate": "claude/opus", "reasoning_effort": None}
    selector = "removed local: selector"
    previews: tuple[tuple[Expectation, dict[str, object]], ...] = (
        ("type", {"candidate": "a/b", "extra": f"{'b' * 12}{selector}{'b' * 13}"}),
        ("reject", {"candidate": "a/b", "extra": f"{'b' * 12}{selector}{'b' * 14}"}),
        ("type", {"candidate": "a/b", "extra": f"a{selector}{'b' * 40}"}),
        ("reject", {"candidate": "a/b", "extra": f"ab{selector}{'b' * 40}"}),
        ("reject", {"candidate": "a/b", "extra": f"é{selector}{'b' * 40}"}),
        ("type", {"candidate": "a/b", "extra": f"{'b' * 40}{selector}"}),
        ("reject", {"candidate": "a/b", "extra": f"{'b' * 40}{selector}a"}),
        ("type", {"candidate": "a/b", selector: 1}),
        ("type", {"candidate": [selector]}),
        ("type", {"reasoning_effort": selector}),
        ("reject", {"candidate": "a/b", "reasoning_effort": [selector]}),
    )
    return [
        PortCase("misc", funnel, "accept", {"mode": "funnel", "port": 8443}, McpExposureConfig),
        PortCase("misc", funnel, "accept", {"mode": "tailnet", "port": 1}, McpExposureConfig),
        PortCase("misc", funnel, "reject", {"mode": "funnel", "port": 444}, McpExposureConfig),
        PortCase(
            "misc",
            populate,
            "effect",
            {},
            MemoryDreamConfig,
            want=(("candidates.0.candidate", "codex/gpt-6-luna"),),
        ),
        PortCase(
            "misc",
            populate,
            "effect",
            {"profile": "feature_high"},
            MemoryDreamConfig,
            want=(("candidates.0.reasoning_effort", "xhigh"),),
        ),
        PortCase(
            "misc",
            populate,
            "effect",
            {"candidates": ["claude/opus", " claude / opus "]},
            MemoryDreamConfig,
            want=(("candidates", [opus]),),
        ),
        # An explicit empty list is not an omitted one.
        PortCase(
            "misc",
            populate,
            "effect",
            {"candidates": []},
            MemoryDreamConfig,
            want=(("candidates", []),),
        ),
        PortCase(
            "misc", populate, "reject", {"candidates": ["a/b", "codex", " /m"]}, MemoryDreamConfig
        ),
        # A mapping the model branch refuses reaches the message as Python's repr of it.
        PortCase(
            "misc",
            populate,
            "reject",
            {
                "candidates": [
                    {"candidate": QUOTED, "x": [1, 2.0, None, True, {"k'": "v"}, [], {}]},
                    {"candidate": "a/b", "reasoning_effort": 5},
                ]
            },
            MemoryDreamConfig,
        ),
        # The removed selector re-raises the candidate's own errors, ahead of any other refusal.
        PortCase(
            "misc",
            populate,
            "reject",
            {"candidates": ["codex", " local:x/m", "local:y/m"]},
            MemoryDreamConfig,
        ),
        PortCase(
            "misc",
            populate,
            "reject",
            {"candidates": [{"candidate": "local:x/m", "extra": 1}]},
            MemoryDreamConfig,
        ),
        # The search covers `str(exc)`, which quotes each error's input: whole up to 50
        # bytes of repr, else its first 25 and last 24 bytes.
        *(
            PortCase("misc", populate, expect, {"candidates": ["codex", entry]}, MemoryDreamConfig)
            for expect, entry in previews
        ),
        PortCase("misc", offload, "accept", {}, ToolResultOffloadConfig),
        PortCase("misc", offload, "reject", {"threshold_chars": 8000}, ToolResultOffloadConfig),
        PortCase("misc", offload, "reject", {"preview_chars": 8001}, ToolResultOffloadConfig),
        PortCase("misc", offload, "reject", {"max_stored_chars": 10000}, ToolResultOffloadConfig),
        PortCase(
            "misc",
            offload,
            "reject",
            {"threshold_chars": 8000, "preview_chars": 9000},
            ToolResultOffloadConfig,
        ),
        PortCase("misc", attachments, "accept", product, ChatConfig),
        PortCase(
            "misc",
            attachments,
            "reject",
            {**product, "attachment_max_total_bytes_per_message": 21},
            ChatConfig,
        ),
        PortCase(
            "misc",
            attachments,
            "accept",
            {
                "attachment_max_file_bytes": 500000000,
                "attachment_max_files_per_message": 100,
                "attachment_max_total_bytes_per_message": 2147483648,
            },
            ChatConfig,
        ),
        PortCase("misc", handoff, "accept", {}, ContextHandoffConfig),
        PortCase("misc", handoff, "reject", {"warn_tokens": 300000}, ContextHandoffConfig),
        PortCase(
            "misc", handoff, "reject", {"small_window_block_ratio": 0.5}, ContextHandoffConfig
        ),
        PortCase(
            "misc", handoff, "reject", {"extended_window_tokens": 256000}, ContextHandoffConfig
        ),
        PortCase("misc", handoff, "reject", {"extended_warn_tokens": 400000}, ContextHandoffConfig),
        PortCase(
            "misc",
            handoff,
            "reject",
            {"warn_tokens": 300000, "small_window_block_ratio": 0.5},
            ContextHandoffConfig,
        ),
        PortCase("misc", removed, "accept", {"unknown_extra": 1}, MemoryConfig),
        PortCase("misc", removed, "reject", {"use_fitted_recall_constants": 1}, MemoryConfig),
        PortCase(
            "misc",
            removed,
            "reject",
            {"recall_signal_logging": True, "fitted_recall_decision_path": "x"},
            MemoryConfig,
        ),
        PortCase("misc", interval, "accept", {"check_interval_seconds": 61}, CronConfig),
        PortCase(
            "misc",
            interval,
            "effect",
            {"check_interval_seconds": 59},
            CronConfig,
            want=(("check_interval_seconds", 60),),
        ),
        PortCase(
            "misc",
            interval,
            "effect",
            {"check_interval_seconds": -5},
            CronConfig,
            want=(("check_interval_seconds", 60),),
        ),
        PortCase("misc", workflow, "accept", {"timeout": 2.5}, WorkflowConfig),
        PortCase(
            "misc", workflow, "effect", {"timeout": 0}, WorkflowConfig, want=(("timeout", 24.0),)
        ),
        PortCase(
            "misc", workflow, "effect", {"timeout": -0.0}, WorkflowConfig, want=(("timeout", 24.0),)
        ),
        PortCase("misc", workflow, "reject", {"timeout": -1}, WorkflowConfig),
        PortCase("misc", workflow, "reject", {"timeout": -0.5}, WorkflowConfig),
        PortCase("misc", voice, "accept", bindings("a", "b"), VoiceConfig),
        PortCase("misc", voice, "reject", bindings(" Whisper "), VoiceConfig),
        PortCase("misc", voice, "reject", bindings("A", " a "), VoiceConfig),
        PortCase("misc", voice, "reject", bindings(QUOTED, QUOTED.upper()), VoiceConfig),
        PortCase("misc", voice, "reject", bindings("a", " "), VoiceConfig),
        PortCase("misc", INJECTION_FORMAT, "accept", {"injection_format": "full"}, SkillsConfig),
        PortCase("misc", INJECTION_FORMAT, "type", {"injection_format": "bogus"}, SkillsConfig),
        PortCase("misc", PATH_VALIDATOR, "accept", {"backup_path": "/abs"}, MemoryBackupConfig),
        PortCase(
            "misc",
            PATH_VALIDATOR,
            "effect",
            {"backup_path": "a//b/"},
            MemoryBackupConfig,
            want=(("backup_path", "a/b"),),
        ),
        PortCase(
            "misc",
            PATH_VALIDATOR,
            "effect",
            {"backup_path": ""},
            MemoryBackupConfig,
            want=(("backup_path", "."),),
        ),
        PortCase(
            "misc",
            PATH_VALIDATOR,
            "effect",
            {"backup_path": "./x/../y"},
            MemoryBackupConfig,
            want=(("backup_path", "x/../y"),),
        ),
        PortCase("misc", PATH_VALIDATOR, "accept", "x\x00y", key="memory_backup.backup_path"),
        PortCase("misc", PATH_VALIDATOR, "accept", "a//b/", key="memory_backup.backup_path"),
    ]


def _hooks_cases() -> list[PortCase]:
    normalize = "gobby.config.hooks.HookTimeoutConfig.normalize_additional_context_limits"
    limits = "additional_context_limits"

    def case(expect: Expectation, value: dict[str, int], want: object = None) -> PortCase:
        wanted = ((limits, want),) if want is not None else ()
        return PortCase("hooks", normalize, expect, {limits: value}, HookTimeoutConfig, want=wanted)

    # Every limit stays well above the context-limit floor (pair 43-44).
    return [
        case("accept", {}),
        case("effect", {" Claude ": 5000, "　codex\x1c": 6000}, {"claude": 5000, "codex": 6000}),
        case("effect", {"Straße": 5000}, {"strasse": 5000}),
        case("reject", {"": 5000}),
        case("reject", {"   ": 5000}),
        case("reject", {"A": 5000, "a": 6000}),
        case("reject", {"ß": 5000, "SS": 5000}),
        case("reject", {"K": 5000, "k": 5000}),
        case("reject", {"a": 5000, "A": 5000, "": 5000}),
        case("reject", {"": 5000, "a": 5000, "A": 5000}),
    ]


def _hooks_floor_cases() -> list[PortCase]:
    floor = "gobby.config.hooks.HookTimeoutConfig.require_context_limit_floor"
    normalize = "gobby.config.hooks.HookTimeoutConfig.normalize_additional_context_limits"
    default = "additional_context_limit"
    overrides = "additional_context_limits"
    minimum = minimum_additional_context_limit()
    below = minimum - 1
    providers = ("claude", "grok", "codex", "droid", "agy")
    rows: list[tuple[str, Expectation, dict[str, object]]] = [
        (floor, "accept", {default: minimum}),
        (floor, "reject", {default: below}),
        (normalize, "accept", {overrides: dict.fromkeys(providers, minimum)}),
        (normalize, "reject", {overrides: {"": below}}),
        (normalize, "reject", {overrides: {"claude": minimum, " Claude ": below}}),
    ]
    rows.extend((normalize, "reject", {overrides: {p: below}}) for p in providers)
    return [
        PortCase("hooks_floor", function, expect, value, HookTimeoutConfig)
        for function, expect, value in rows
    ]


def _code_index_cases() -> list[PortCase]:
    """Names every host answers alike.

    ``ZoneInfo`` reads the host's zone files, so names that depend on them (``utc`` on a
    case-insensitive filesystem, ``posixrules``, the links some distributions leave out)
    are in gruntime's own test.
    """
    timezone = "gobby.config.code_index.CodeIndexConfig.validate_nightly_repair_timezone"
    accepted = (None, "UTC", "America/New_York")
    refused = (
        "Not/AZone",
        "UTC ",
        "America",
        "a\x00b",
        "",
        "/UTC",
        "America//New_York",
        "America/New_York/",
        "./UTC",
        "America/../UTC",
        ".",
        "..",
        "../etc/passwd",
        "../../UTC",
        "../_/UTC",
    )
    rows: tuple[tuple[Expectation, tuple[str | None, ...]], ...] = (
        ("accept", accepted),
        ("reject", refused),
    )
    return [
        PortCase(
            "code_index",
            timezone,
            expect,
            {"nightly_repair_timezone": name},
            CodeIndexConfig,
            scope=("nightly_repair_timezone",),
        )
        for expect, names in rows
        for name in names
    ] + _cron_cases()


def _cron_cases() -> list[PortCase]:
    """Expressions croniter 6.0.0 answers the same on every call and gcron answers alike.

    croniter picks a random value for an out-of-field ``R(a-b)`` range on each call, so
    no such row is here. The day-of-week mixtures where gcron and croniter differ
    (``MON,MON#2`` and ``1-3#2``) belong to the cron chunk's own pair.
    """
    cron = "gobby.config.code_index.CodeIndexConfig.validate_nightly_repair_cron"
    accepted = (
        "0 2 * * *",
        "*/15 * * * *",
        "0 0 1 1 *",
        "0 9-17 * * MON-FRI",
        "0 0 1,15 * *",
        "0 0 * JAN-MAR *",
        "0 0 L * *",
        "0 0 * * 5#3",
        "30 2 * * * 15",
        "@daily",
    )
    refused = (
        "",
        "* * * *",
        "60 * * * *",
        "* 24 * * *",
        "* * 32 * *",
        "* * * 13 *",
        "0 0 * * 1#6",
        "not a cron",
        "* * * * * * * *",
    )
    rows: tuple[tuple[Expectation, tuple[str, ...]], ...] = (
        ("accept", accepted),
        ("reject", refused),
    )
    return [
        PortCase(
            "code_index",
            cron,
            expect,
            {"nightly_repair_cron": text},
            CodeIndexConfig,
            scope=("nightly_repair_cron",),
        )
        for expect, texts in rows
        for text in texts
    ]


PORT_CASES: tuple[PortCase, ...] = (
    *_url_cases(),
    *_generation_cases(),
    *_decision_cases(),
    *_alias_and_candidate_cases(),
    *_validation_detection_cases(),
    *_field_cases(),
    *_daemon_cases(),
    *_misc_model_cases(),
    *_hooks_cases(),
    *_hooks_floor_cases(),
    *_code_index_cases(),
)


def _children(node: object) -> list[dict[str, object]]:
    """Every schema node under ``node``, following pydantic's JSON-strict branches."""
    found: list[dict[str, object]] = []
    stack: list[object] = [node]
    while stack:
        current = stack.pop()
        if isinstance(current, list):
            stack.extend(reversed(cast(list[object], current)))
            continue
        if not isinstance(current, dict):
            continue
        mapping = cast(dict[str, object], current)
        kind = mapping.get("type")
        if isinstance(kind, str) and kind in BRANCHES:
            stack.append(mapping[BRANCHES[kind]])
            continue
        found.append(mapping)
        stack.extend(
            reversed([value for name, value in mapping.items() if name not in SKIPPED_NODE_KEYS])
        )
    return found


def _calls_a_function(schema: object) -> bool:
    return any(str(node.get("type", "")).startswith("function-") for node in _children(schema))


def _bound_probes(node: dict[str, object]) -> list[str]:
    probes: list[str] = []
    for bound in ("ge", "gt", "le", "lt"):
        value = node.get(bound)
        if isinstance(value, bool) or not isinstance(value, int | float):
            continue
        step = 1 if node.get("type") == "int" else 0.5
        probes.extend(json.dumps(candidate) for candidate in (value - step, value, value + step))
        if node.get("type") == "float":
            probes.append(json.dumps(int(value)))
    return probes


def _choice_probes(node: dict[str, object]) -> list[str]:
    kind = node.get("type")
    if kind == "literal":
        expected = cast(list[object], node["expected"])
        return [*(json.dumps(item) for item in expected), json.dumps("bogus")]
    if kind == "enum":
        members = cast(list[object], node["members"])
        values = [getattr(member, "value", member) for member in members]
        return [*(json.dumps(value) for value in values), json.dumps("bogus")]
    if kind == "str":
        probes: list[str] = []
        min_length = node.get("min_length")
        if isinstance(min_length, int):
            probes.extend(json.dumps("a" * n) for n in (max(min_length - 1, 0), min_length))
        if node.get("pattern") is not None:
            probes.extend(json.dumps(text) for text in ("a/b", "ab", "a\\b"))
        return probes
    return []


def _schema_probes(schema: object) -> list[str]:
    """Boundary probes from the constraints and choices the schema names."""
    return [
        probe
        for node in _children(schema)
        for probe in (*_bound_probes(node), *_choice_probes(node))
    ]


def _fingerprint(schema: object) -> object:
    if isinstance(schema, dict):
        return {
            name: _fingerprint(value)
            for name, value in cast(dict[str, object], schema).items()
            if name not in FINGERPRINT_SKIPPED_KEYS
        }
    if isinstance(schema, list):
        return [_fingerprint(value) for value in cast(list[object], schema)]
    return schema


def _concrete(pattern: str, field: str) -> str:
    return ".".join(
        field if part == "{field}" else PROBE_SEGMENT if part.startswith("{") else part
        for part in pattern.split(".")
    )


def _probe_keys(spec: RegistrySpec) -> list[ProbeKey]:
    if not isinstance(spec, ConfigPatternSpec):
        return [ProbeKey(spec.key, spec.annotation, spec)]
    if not spec.field_specs:
        return [ProbeKey(_concrete(spec.pattern, PROBE_SEGMENT), spec.annotation, spec)]
    return [
        ProbeKey(_concrete(spec.pattern, field.name), field.annotation, field)
        for field in spec.field_specs
    ]


def _function_free_keys() -> list[ProbeKey]:
    return [
        probe
        for spec in CONFIG_REGISTRY.specs
        for probe in _probe_keys(spec)
        if not _calls_a_function(TypeAdapter(probe.annotation).core_schema)
    ]


def _answer(key: str, text: str) -> dict[str, object]:
    spec = CONFIG_REGISTRY.resolve(key)
    case: dict[str, object] = {"key": key, "input": text}
    try:
        stored = ConfigMutations._validate_value(spec, key, json.loads(text))
    except ConfigValidationError as exc:
        cause = exc.__cause__
        if isinstance(cause, ValidationError):
            prefix = f"Invalid value for configuration key {key!r}: "
            case["error"] = prefix + ConfigMutations._validation_detail(cause)
            case["waiver"] = DETAIL_WAIVER
        else:
            case["error"] = str(exc)
        return case
    case["stored"] = json.dumps(stored)
    limited = _validated_annotation(spec)
    if limited is not spec.annotation:
        try:
            TypeAdapter(limited).validate_python(json.loads(text))
        except ValidationError as exc:
            prefix = f"Invalid value for configuration key {key!r}: "
            case["error"] = prefix + ConfigMutations._validation_detail(exc)
            case["waiver"] = FIELD_LIMIT_WAIVER
    return case


def _key_cases(probe: ProbeKey, seen: set[str]) -> list[dict[str, object]]:
    schema = TypeAdapter(probe.annotation).core_schema
    texts: list[str] = []
    if probe.owner.has_default:
        texts.append(json.dumps(to_jsonable_python(probe.owner.default)))
    fingerprint = repr(_fingerprint(schema))
    if fingerprint in seen:
        texts.extend(REPEAT_PROBES)
    else:
        seen.add(fingerprint)
        texts.extend((*GENERIC_PROBES, *_schema_probes(schema), NON_FINITE_PROBE))
    if probe.key == "hooks.agy_acp_guard_timeout_ms":
        # Exercise the guard deadline's field limits as well as its shared scalar schema.
        deadline = _validated_annotation(CONFIG_REGISTRY.resolve(probe.key))
        texts.extend(_schema_probes(TypeAdapter(deadline).core_schema))
    return [_answer(probe.key, text) for text in dict.fromkeys(texts)]


def _unsupported_field_cases() -> list[dict[str, object]]:
    cases: list[dict[str, object]] = []
    for spec in CONFIG_REGISTRY.pattern_specs:
        if not spec.field_specs:
            continue
        try:
            cases.append(_answer(_concrete(spec.pattern, "nofield"), '"x"'))
        except UnknownConfigKeyError:
            continue
    return cases


def _floats(value: object) -> list[float]:
    if isinstance(value, float):
        return [value]
    if isinstance(value, list):
        return [item for entry in cast(list[object], value) for item in _floats(entry)]
    if isinstance(value, dict):
        entries = cast(dict[str, object], value).values()
        return [item for entry in entries for item in _floats(entry)]
    return []


def _json_vectors() -> dict[str, object]:
    round_trip = [{"text": text, "dumps": json.dumps(json.loads(text))} for text in JSON_TEXTS]
    assert all(math.isfinite(value) for text in JSON_TEXTS for value in _floats(json.loads(text)))
    return {
        "roundTrip": round_trip,
        "nativeRejects": list(NATIVE_REJECTED_JSON),
        "floatRepr": [{"text": text, "repr": repr(float(text))} for text in FLOAT_REPR_TEXTS],
        "pyEq": [
            {"left": left, "right": right, "equal": json.loads(left) == json.loads(right)}
            for left, right in PY_EQ_PAIRS
        ],
    }


def _function_name(node: dict[str, object]) -> str | None:
    """The carrier's name for a ``function-*`` node's callable, as the generator writes it."""
    if not str(node.get("type", "")).startswith("function-"):
        return None
    function = node.get("function")
    if not isinstance(function, dict):
        return None
    target = cast(dict[str, object], function)["function"]
    owner = getattr(target, "__self__", None)
    if isinstance(owner, type):
        return f"{owner.__module__}.{owner.__qualname__}.{getattr(target, '__name__', '')}"
    return f"{getattr(target, '__module__', '')}.{getattr(target, '__qualname__', '')}"


def _functions(schema: object) -> set[str]:
    return {name for node in _children(schema) if (name := _function_name(node)) is not None}


def per_key_functions() -> list[str]:
    """The functions ``_validate_value`` reaches: each concrete key's own schema."""
    return sorted(
        {
            name
            for spec in CONFIG_REGISTRY.specs
            for probe in _probe_keys(spec)
            for name in _functions(TypeAdapter(probe.annotation).core_schema)
        }
    )


def _model_ref(model: type[BaseModel]) -> str:
    return f"{model.__module__}.{model.__qualname__}"


def _port_answer(case: PortCase) -> dict[str, object]:
    head: dict[str, object] = {"port": case.port, "function": case.function, "expect": case.expect}
    text = json.dumps(case.value, ensure_ascii=False)
    if case.key is not None:
        return {**head, **_answer(case.key, text)}
    assert case.model is not None
    answer: dict[str, object] = {**head, "model": _model_ref(case.model), "input": text}
    try:
        validated = case.model.model_validate_json(text, strict=True)
    except ValidationError as exc:
        answer["error"] = ConfigMutations._validation_detail(exc)
        return answer
    dump = validated.model_dump(mode="json")
    if case.scope:
        answer["scope"] = list(case.scope)
        dump = {field: dump[field] for field in case.scope}
    answer["stored"] = json.dumps(dump)
    return answer


def _rust_only_cases() -> list[dict[str, object]]:
    """Record primitive validation directly for rows with no Python config key."""
    cases: list[dict[str, object]] = []
    for row in json.loads(REGISTRY_PATH.read_bytes())["entries"]:
        if not row.get("rustOnly"):
            continue
        key = row["key"]
        schema = row["schema"]
        validator = pydantic_core.SchemaValidator(schema)
        probes = (json.dumps(row["default"]), *GENERIC_PROBES, *_schema_probes(schema))
        for text in dict.fromkeys(probes):
            case: dict[str, object] = {"key": key, "input": text}
            try:
                stored = validator.validate_python(json.loads(text))
            except ValidationError as exc:
                detail = ConfigMutations._validation_detail(exc)
                case["error"] = f"Invalid value for configuration key {key!r}: {detail}"
                case["waiver"] = DETAIL_WAIVER
            else:
                case["stored"] = json.dumps(stored)
            cases.append(case)
    return cases


def build_corpus() -> dict[str, object]:
    seen: set[str] = set()
    cases = [case for probe in _function_free_keys() for case in _key_cases(probe, seen)]
    return {
        "version": 1,
        "pydantic": pydantic.VERSION,
        "pydanticCore": pydantic_core.__version__,
        "perKeyFunctions": per_key_functions(),
        "cases": [*cases, *_rust_only_cases(), *_unsupported_field_cases()],
        "ports": [_port_answer(case) for case in PORT_CASES],
        "json": _json_vectors(),
    }


def build_casefold() -> dict[str, object]:
    def changed(mapping: Callable[[str], str]) -> dict[str, str]:
        return {
            f"{code:04X}": mapping(chr(code))
            for code in range(sys.maxunicode + 1)
            if not 0xD800 <= code <= 0xDFFF and mapping(chr(code)) != chr(code)
        }

    return {
        "version": 1,
        "python": platform.python_version(),
        "unidata": unicodedata.unidata_version,
        "folds": changed(str.casefold),
        "lowers": changed(str.lower),
        "d18": list(CASEFOLD_D18),
    }


def render(document: dict[str, object]) -> bytes:
    return f"{json.dumps(document, ensure_ascii=False, indent=2)}\n".encode()


def render_corpus(corpus: dict[str, object]) -> bytes:
    """One compact case per line keeps the corpus small and its diffs line-scoped."""
    sections = ("cases", "ports")
    header = {name: value for name, value in corpus.items() if name not in sections}
    blocks = [json.dumps(header, ensure_ascii=False, indent=2)[:-2]]
    for section in sections:
        cases = cast(list[dict[str, object]], corpus[section])
        lines = ",\n".join(json.dumps(case, ensure_ascii=False) for case in cases)
        blocks.append(f'  "{section}": [\n{lines}\n  ]')
    return (",\n".join(blocks) + "\n}\n").encode()


def test_checked_in_corpus_matches_python() -> None:
    assert CORPUS_PATH.read_bytes() == render_corpus(build_corpus())


def test_checked_in_casefold_matches_python() -> None:
    assert CASEFOLD_PATH.read_bytes() == render(build_casefold())


def test_casefold_d18_rows_are_unassigned_in_python() -> None:
    categories = {unicodedata.category(chr(int(code, 16))) for code in CASEFOLD_D18}
    assert categories == {"Cn"}
    document = build_casefold()
    for mapping in ("folds", "lowers"):
        assert not set(CASEFOLD_D18) & set(cast(dict[str, str], document[mapping]))


def test_corpus_covers_every_function_free_key() -> None:
    cases = cast(list[dict[str, object]], build_corpus()["cases"])
    keys = {case["key"] for case in cases}
    assert {probe.key for probe in _function_free_keys()} <= keys
    assert any("stored" in case for case in cases)
    assert any(case.get("waiver") == DETAIL_WAIVER for case in cases)
    assert any("non-finite" in str(case.get("error")) for case in cases)


def _at(document: object, path: str) -> object:
    for part in path.split("."):
        if isinstance(document, list):
            document = cast(list[object], document)[int(part)]
        else:
            document = cast(dict[str, object], document)[part]
    return document


def _carrier_refs() -> set[str]:
    carrier = json.loads(CARRIER_PATH.read_bytes())
    found: set[str] = set()
    stack: list[object] = [carrier["candidate"]]
    while stack:
        current = stack.pop()
        if isinstance(current, list):
            stack.extend(cast(list[object], current))
        elif isinstance(current, dict):
            mapping = cast(dict[str, object], current)
            if isinstance(mapping.get("ref"), str):
                found.add(cast(str, mapping["ref"]))
            stack.extend(mapping.values())
    return found


def _case_schema(case: PortCase) -> object:
    if case.key is not None:
        return TypeAdapter(CONFIG_REGISTRY.resolve(case.key).annotation).core_schema
    assert case.model is not None
    return case.model.__pydantic_core_schema__


@pytest.mark.parametrize("case", PORT_CASES, ids=lambda case: f"{case.function}-{case.expect}")
def test_port_case_meets_its_expectation(case: PortCase) -> None:
    assert case.function in PORT_FUNCTIONS[case.port]
    assert case.function in _functions(_case_schema(case))
    answer = _port_answer(case)
    if case.expect == "reject":
        assert "Value error, " in str(answer.get("error")), answer
        return
    if case.expect == "type":
        assert "error" in answer and "Value error, " not in str(answer["error"]), answer
        return
    assert "stored" in answer, answer
    stored = json.loads(cast(str, answer["stored"]))
    for path, value in case.want:
        assert _at(stored, path) == value, (path, stored)
    assert (case.expect == "effect") == bool(case.want)


def test_port_corpus_covers_every_row() -> None:
    carrier_functions = set(json.loads(CARRIER_PATH.read_bytes())["functions"])
    for port, functions in PORT_FUNCTIONS.items():
        assert set(functions) <= carrier_functions, port
        for function in functions:
            expects = {case.expect for case in PORT_CASES if case.function == function}
            assert expects & {"accept", "effect"}, function
            assert ("reject" in expects) == (function not in NEVER_RAISING), (function, expects)
    models = {_model_ref(case.model) for case in PORT_CASES if case.model is not None}
    assert models <= _carrier_refs()


def test_per_key_functions_exclude_field_scoped_pattern_models() -> None:
    names = per_key_functions()
    assert f"{AI}.ModelMetadataAlias.validate_target" in names
    assert not {
        f"{AI}.GenerationEndpointConfig.validate_api_base",
        f"{AI}.GenerationEndpointConfig.validate_endpoint",
        "gobby.config.skills.HubConfig.validate_base_url",
    } & set(names)


def main() -> None:
    FIXTURES.mkdir(parents=True, exist_ok=True)
    CORPUS_PATH.write_bytes(render_corpus(build_corpus()))
    CASEFOLD_PATH.write_bytes(render(build_casefold()))


if __name__ == "__main__":
    main()
