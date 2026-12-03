"""Python's per-key validation answers, recorded for gruntime's ``validate_value``.

``crates/gruntime/tests/fixtures/config_validation_corpus.json`` holds what
``ConfigMutations._validate_value`` stores or refuses for every function-free
per-key schema (validator ports add their own cases), plus the
``json.loads``/``json.dumps``, ``float.__repr__`` and ``==`` vectors gruntime's
``json.rs`` reproduces. ``casefold_python.json`` holds ``str.casefold`` for every
code point it changes. Running this file regenerates both from the product code
with no edit; the tests compare the checked-in bytes.

Python's validation message is ``str(ValidationError)``. gruntime answers the
``ConfigMutations._validation_detail`` form instead; those cases carry the
parity-waiver id that names the difference.
"""

from __future__ import annotations

import json
import math
import platform
import sys
import unicodedata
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
from gobby.config.communications import CommunicationsConfig
from gobby.config.extensions import WebhookEndpointConfig
from gobby.config.feature_base import FeatureCandidateConfig
from gobby.config.persistence import EmbeddingsConfig, QdrantConfig
from gobby.config.registry import (
    CONFIG_REGISTRY,
    ConfigFieldSpec,
    ConfigPatternSpec,
    RegistrySpec,
    UnknownConfigKeyError,
)
from gobby.config.skills import HubConfig
from gobby.config.validation_detection import ValidationCommandWrapper
from gobby.config.validation_matchers import ValidationCommandMatcher
from gobby.config.voice import OpenAICompatibleAudioBindingConfig
from gobby.storage.config_mutations import ConfigMutations, ConfigValidationError

pytestmark = pytest.mark.unit

REPOSITORY_ROOT = Path(__file__).resolve().parents[2]
FIXTURES = REPOSITORY_ROOT / "crates" / "gruntime" / "tests" / "fixtures"
CORPUS_PATH = FIXTURES / "config_validation_corpus.json"
CASEFOLD_PATH = FIXTURES / "casefold_python.json"
CARRIER_PATH = REPOSITORY_ROOT / "crates" / "gruntime" / "assets" / "runtime_config_validation.json"
DETAIL_WAIVER = "a1-config.patch.validation-detail"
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
# D18 known-bad rows: code points ICU4X 2.1's Unicode 17.0 data folds and Python's
# Unicode 16.0 tables leave unassigned, measured by gruntime's casefold test.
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


Expectation = Literal["accept", "reject", "effect"]


@dataclass(frozen=True)
class PortCase:
    """One validator port case: a model-level input, or a per-key write when ``key`` is set.

    ``want`` maps a dotted path in the stored dump to the value an ``effect`` case
    must produce there.
    """

    port: str
    function: str
    expect: Expectation
    value: object
    model: type[BaseModel] | None = None
    key: str | None = None
    want: tuple[tuple[str, object], ...] = ()


AI = "gobby.config.ai"
FEATURE = "gobby.config.feature_base.FeatureCandidateConfig"
WRAPPER = "gobby.config.validation_detection.ValidationCommandWrapper"
MATCHER = "gobby.config.validation_matchers.ValidationCommandMatcher"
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
}
# Validators that never raise: their cases show the effect instead of a refusal.
# validate_profile_defaults only sees items FeatureCandidateConfig already accepted.
NEVER_RAISING = frozenset(
    {
        f"{AI}.GenerationConfig.clamp_candidate_timeouts",
        f"{AI}.GenerationConfig.validate_profile_defaults",
        f"{AI}.DecisionOverrides.drop_unset_entries",
        f"{FEATURE}.coerce_legacy_candidate",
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
                    "feature_high": ["claude/claude-sonnet-4-5", "claude/Sonnet", "codex/x", "codex/x"],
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
        PortCase("ai", legacy, "accept", ["codex/gpt"], key="ai.generation.profile_defaults.feature_high"),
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


PORT_CASES: tuple[PortCase, ...] = (
    *_url_cases(),
    *_generation_cases(),
    *_decision_cases(),
    *_alias_and_candidate_cases(),
    *_validation_detection_cases(),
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
    answer["stored"] = json.dumps(validated.model_dump(mode="json"))
    return answer


def build_corpus() -> dict[str, object]:
    seen: set[str] = set()
    cases = [case for probe in _function_free_keys() for case in _key_cases(probe, seen)]
    return {
        "version": 1,
        "pydantic": pydantic.VERSION,
        "pydanticCore": pydantic_core.__version__,
        "perKeyFunctions": per_key_functions(),
        "cases": [*cases, *_unsupported_field_cases()],
        "ports": [_port_answer(case) for case in PORT_CASES],
        "json": _json_vectors(),
    }


def build_casefold() -> dict[str, object]:
    folds = {
        f"{code:04X}": chr(code).casefold()
        for code in range(sys.maxunicode + 1)
        if not 0xD800 <= code <= 0xDFFF and chr(code).casefold() != chr(code)
    }
    return {
        "version": 1,
        "python": platform.python_version(),
        "unidata": unicodedata.unidata_version,
        "folds": folds,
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
    assert not set(CASEFOLD_D18) & set(cast(dict[str, str], build_casefold()["folds"]))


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
