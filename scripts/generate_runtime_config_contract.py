#!/usr/bin/env python3
"""Generate the checked-in Rust runtime configuration contract."""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path
from types import SimpleNamespace
from typing import Any, cast

import yaml

from gobby.config.documents import ConfigDocumentsService
from gobby.config.registry import (
    _REMOVED_STORED_KEYS,
    _REMOVED_STORED_SECTIONS,
    CONFIG_REGISTRY,
    ConfigPatternSpec,
    ConfigVisibility,
    RegistrySpec,
    UnknownConfigKeyError,
    config_structured_identity_field,
    config_structured_reference_fields,
    is_removed_config_store_key,
)
from gobby.config.registry_key_encoding import (
    DYNAMIC_SEGMENT_CODEC_VECTORS,
    INVALID_DYNAMIC_SEGMENT_TEXT_VECTORS,
    INVALID_DYNAMIC_SEGMENTS,
)
from gobby.config.values import ConfigValuesService

REPOSITORY_ROOT = Path(__file__).resolve().parents[1]
CONTRACT_PATH = (
    REPOSITORY_ROOT / "crates" / "gcore" / "assets" / "config" / "runtime_config_contract.json"
)
WEB_VECTORS_PATH = REPOSITORY_ROOT / "web" / "src" / "api" / "runtimeConfigCodecVectors.gen.ts"
POLICY_VECTORS_PATH = (
    REPOSITORY_ROOT
    / "crates"
    / "gcore"
    / "src"
    / "config"
    / "tests"
    / "fixtures"
    / "contract_policy_vectors.json"
)
PROBE_SEGMENT = "probe"
PROBE_SECRET = "$secret:probe"
MASKED = "********"


def build_contract() -> dict[str, object]:
    """Build the non-restricted registry projection consumed by Rust."""
    public = cast(
        dict[str, dict[str, Any]],
        CONFIG_REGISTRY.json_schema(ConfigVisibility.PUBLIC)["properties"],
    )
    machine = cast(
        dict[str, dict[str, Any]],
        CONFIG_REGISTRY.json_schema(ConfigVisibility.MACHINE)["properties"],
    )
    properties: dict[str, dict[str, Any]] = {**public, **machine}
    specs = {spec.key: spec for spec in CONFIG_REGISTRY.specs}

    exact_keys: list[dict[str, Any]] = []
    patterns: list[dict[str, Any]] = []
    for key in sorted(properties):
        entry = {**properties[key], **_carrier_metadata(specs[key])}
        if "pattern" in entry:
            patterns.append(entry)
        else:
            exact_keys.append({"key": key, **entry})

    return {
        "version": 1,
        "codec": {
            "safe": "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_~",
            "vectors": [
                {"decoded": decoded, "encoded": encoded}
                for decoded, encoded in DYNAMIC_SEGMENT_CODEC_VECTORS
            ],
            "invalid": list(INVALID_DYNAMIC_SEGMENTS),
        },
        "exactKeys": exact_keys,
        "patterns": patterns,
        "removedKeys": {
            "keys": sorted(_REMOVED_STORED_KEYS),
            "sections": list(_REMOVED_STORED_SECTIONS),
        },
    }


def _carrier_metadata(spec: RegistrySpec) -> dict[str, Any]:
    """Private carrier fields that never reach the public schema."""
    metadata: dict[str, Any] = {"daemonKey": spec.source_path is not None}
    if config_structured_reference_fields(spec):
        metadata["identityField"] = config_structured_identity_field(spec).name
    return metadata


def _resolve(key: str) -> RegistrySpec | None:
    try:
        return CONFIG_REGISTRY.resolve(key)
    except UnknownConfigKeyError:
        return None


def _probe_keys() -> list[str]:
    """Every registered key, concrete pattern keys, and negative probes."""
    keys: set[str] = {spec.key for spec in CONFIG_REGISTRY.key_specs}
    for spec in CONFIG_REGISTRY.pattern_specs:
        parts = spec.pattern.split(".")
        fields = [field.name for field in spec.field_specs] or [PROBE_SEGMENT]
        for field in [*fields, "nofield"]:
            keys.add(
                ".".join(
                    field if part == "{field}" else PROBE_SEGMENT if part.startswith("{") else part
                    for part in parts
                )
            )
        keys.add(".".join("raw%2e" if part.startswith("{") else part for part in parts))
    keys.update(_REMOVED_STORED_KEYS)
    for section in _REMOVED_STORED_SECTIONS:
        keys.update({section, f"{section}.{PROBE_SEGMENT}"})
    keys.add("unknown.probe.key")
    return sorted(keys)


def _probe_value(spec: RegistrySpec | None) -> object:
    if spec is not None and not isinstance(spec, ConfigPatternSpec) and spec.field_specs:
        return [{field.name: PROBE_SEGMENT for field in spec.field_specs}]
    return PROBE_SECRET


def _classify(value: object, sent: object, *, secret: bool = False) -> object:
    if secret or (value == MASKED and sent == PROBE_SECRET):
        return "reference"
    if isinstance(value, list) and isinstance(sent, list):
        masked = sorted(
            field
            for item in value
            if isinstance(item, dict)
            for field, field_value in item.items()
            if field_value == MASKED
        )
        if masked:
            return masked
    return "plain"


def _export_policy(key: str, sent: object) -> object:
    service = cast(Any, SimpleNamespace(registry=CONFIG_REGISTRY))
    snapshot = cast(Any, SimpleNamespace(desired_overrides={key: sent}))
    node: object = yaml.safe_load(ConfigDocumentsService._dump(service, snapshot))
    for part in key.split("."):
        if not isinstance(node, dict) or part not in node:
            return "skip"
        node = node[part]
    return _classify(node, sent)


def _public_policy(key: str, sent: object) -> object:
    service = cast(Any, SimpleNamespace(registry=CONFIG_REGISTRY))
    projected, secret_set = ConfigValuesService._public_projection(service, {key: sent})
    if key not in projected:
        return "skip"
    return _classify(projected[key], sent, secret=key in secret_set)


def build_policy_vectors() -> dict[str, object]:
    """Record Python's own answers for every key the Rust contract resolves.

    Restricted keys are outside the contract by design, so their activation is
    recorded as null; Python already skips them on both surfaces.
    """
    vectors: list[dict[str, object]] = []
    for key in _probe_keys():
        spec = _resolve(key)
        sent = _probe_value(spec)
        contract_spec = (
            spec
            if spec is not None and spec.visibility is not ConfigVisibility.RESTRICTED
            else None
        )
        identity = (
            config_structured_identity_field(spec).name
            if spec is not None and config_structured_reference_fields(spec)
            else None
        )
        vectors.append(
            {
                "key": key,
                "activation": None if contract_spec is None else contract_spec.activation.value,
                "export": _export_policy(key, sent),
                "public": _public_policy(key, sent),
                "identityField": identity,
                "removed": is_removed_config_store_key(key),
            }
        )
    return {"version": 1, "vectors": vectors}


def render_contract() -> bytes:
    """Serialize the contract with stable key ordering and UTF-8 bytes."""
    rendered = json.dumps(build_contract(), ensure_ascii=False, indent=2, sort_keys=True)
    return f"{rendered}\n".encode()


def render_policy_vectors() -> bytes:
    """Serialize the policy vectors with stable key ordering and UTF-8 bytes."""
    rendered = json.dumps(build_policy_vectors(), ensure_ascii=False, indent=2, sort_keys=True)
    return f"{rendered}\n".encode()


def render_web_vectors() -> bytes:
    """Render the shared codec vectors as a generated TypeScript fixture."""

    def literal(value: str) -> str:
        return json.dumps(value, ensure_ascii=False)

    def invalid_text_literal(value: str) -> str:
        return json.dumps(value, ensure_ascii=True)

    lines = [
        "// Generated by scripts/generate_runtime_config_contract.py — do not edit.",
        "// Shared dynamic-segment codec vectors from gobby.config.registry_key_encoding; the",
        "// checked-in copy is byte-compared against fresh registry output in",
        "// tests/config/test_runtime_config_contract.py.",
        "",
        "export const DYNAMIC_SEGMENT_CODEC_VECTORS: ReadonlyArray<{",
        "  readonly decoded: string",
        "  readonly encoded: string",
        "}> = [",
        *(
            f"  {{ decoded: {literal(decoded)}, encoded: {literal(encoded)} }},"
            for decoded, encoded in DYNAMIC_SEGMENT_CODEC_VECTORS
        ),
        "]",
        "",
        "export const INVALID_DYNAMIC_SEGMENTS: readonly string[] = [",
        *(f"  {literal(segment)}," for segment in INVALID_DYNAMIC_SEGMENTS),
        "]",
        "",
        "export const INVALID_DYNAMIC_SEGMENT_TEXT_VECTORS: readonly string[] = [",
        *(
            f"  {invalid_text_literal(segment)},"
            for segment in INVALID_DYNAMIC_SEGMENT_TEXT_VECTORS
        ),
        "]",
    ]
    return "".join(f"{line}\n" for line in lines).encode()


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--stdout", action="store_true", help="write generated bytes to stdout")
    parser.add_argument(
        "--stdout-web",
        action="store_true",
        help="write the generated web codec-vector fixture to stdout",
    )
    parser.add_argument(
        "--stdout-policy-vectors",
        action="store_true",
        help="write the generated Rust policy vectors to stdout",
    )
    args = parser.parse_args()
    if sum((args.stdout, args.stdout_web, args.stdout_policy_vectors)) > 1:
        parser.error("--stdout, --stdout-web and --stdout-policy-vectors are mutually exclusive")
    if args.stdout:
        sys.stdout.buffer.write(render_contract())
        return
    if args.stdout_web:
        sys.stdout.buffer.write(render_web_vectors())
        return
    if args.stdout_policy_vectors:
        sys.stdout.buffer.write(render_policy_vectors())
        return
    CONTRACT_PATH.parent.mkdir(parents=True, exist_ok=True)
    CONTRACT_PATH.write_bytes(render_contract())
    WEB_VECTORS_PATH.parent.mkdir(parents=True, exist_ok=True)
    WEB_VECTORS_PATH.write_bytes(render_web_vectors())
    POLICY_VECTORS_PATH.parent.mkdir(parents=True, exist_ok=True)
    POLICY_VECTORS_PATH.write_bytes(render_policy_vectors())


if __name__ == "__main__":
    main()
