#!/usr/bin/env python3
"""Generate the checked-in Rust runtime configuration contract."""

from __future__ import annotations

import argparse
import json
import sys
from collections.abc import Mapping, Set
from pathlib import Path
from types import SimpleNamespace
from typing import Annotated, Any, cast

import pydantic
import pydantic_core
import yaml
from pydantic import BaseModel, TypeAdapter
from pydantic.fields import FieldInfo
from pydantic_core import SchemaValidator, to_jsonable_python

from gobby.config.app import DaemonConfig
from gobby.config.documents import ConfigDocumentsService
from gobby.config.registry import (
    _REMOVED_STORED_KEYS,
    _REMOVED_STORED_SECTIONS,
    CONFIG_REGISTRY,
    ConfigKeySpec,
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
AUTHORED_REGISTRY_PATH = CONTRACT_PATH.with_name("runtime_config_registry.json")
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
VALIDATION_CARRIER_PATH = (
    REPOSITORY_ROOT / "crates" / "gruntime" / "assets" / "runtime_config_validation.json"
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
    for row in _authored_entries():
        if not row.get("rustOnly"):
            continue
        if row["visibility"] == ConfigVisibility.RESTRICTED.value:
            print(
                f"Restricted Rust-only key left out of the contract: {row['key']}", file=sys.stderr
            )
            continue
        exact_keys.append(_rust_only_contract_entry(row))
    exact_keys.sort(key=lambda entry: entry["key"])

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
    recorded as null; Python already skips them on both surfaces. Registry rows
    marked rustOnly have no Python answer, so they are absent here.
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


BRANCH_CHOICES = {"json-or-python": "json_schema", "lax-or-strict": "strict_schema"}
DROPPED_NODE_KEYS = frozenset(
    {
        "metadata",
        "serialization",
        "config",
        "custom_init",
        "root_model",
        "post_init",
        "generic_origin",
        "cls_repr",
        "computed_fields",
    }
)
SCHEMA_NODE_KEYS: dict[str, frozenset[str]] = {
    "any": frozenset(),
    "bool": frozenset(),
    "int": frozenset({"ge", "gt", "le", "strict"}),
    "float": frozenset({"ge", "gt", "le"}),
    "str": frozenset({"min_length", "pattern", "strict"}),
    "list": frozenset({"items_schema"}),
    "dict": frozenset({"keys_schema", "values_schema", "strict"}),
    "literal": frozenset({"expected"}),
    "enum": frozenset({"cls", "members", "sub_type", "ref"}),
    "nullable": frozenset({"schema"}),
    "default": frozenset({"default", "default_factory", "default_factory_takes_data", "schema"}),
    "model": frozenset({"cls", "schema", "ref"}),
    "model-fields": frozenset({"fields", "model_name"}),
    "model-field": frozenset(
        {"schema", "validation_alias", "serialization_alias", "serialization_exclude"}
    ),
    "dataclass": frozenset({"cls", "fields", "schema", "ref", "frozen", "slots"}),
    "dataclass-args": frozenset({"fields", "dataclass_name", "collect_init_only"}),
    "dataclass-field": frozenset({"name", "schema", "init", "kw_only"}),
    "definitions": frozenset({"schema", "definitions"}),
    "definition-ref": frozenset({"schema_ref"}),
    "function-before": frozenset({"function", "schema", "ref"}),
    "function-after": frozenset({"function", "schema", "ref"}),
    "union": frozenset({"choices", "ref"}),
}
FUNCTION_KEYS = frozenset({"type", "function", "field_name"})


class CarrierSerializer:
    """Serialize one pydantic core schema by the carrier rules (plan 5.7)."""

    def __init__(self) -> None:
        self.functions: set[str] = set()
        self._refs: dict[str, str] = {}
        self._definitions: list[list[dict[str, Any]]] = []

    def schema(self, node: Mapping[str, Any]) -> dict[str, Any]:
        kind = node["type"]
        if kind in BRANCH_CHOICES:
            return self.schema(node[BRANCH_CHOICES[kind]])
        allowed = SCHEMA_NODE_KEYS.get(kind)
        if allowed is None:
            raise ValueError(f"carrier: unsupported schema node type {kind!r}")
        unknown = set(node) - allowed - DROPPED_NODE_KEYS - {"type"}
        if unknown:
            raise ValueError(f"carrier: unsupported keys {sorted(unknown)} on {kind!r}")
        if kind == "definitions":
            self._definitions.append(node["definitions"])
            try:
                return {
                    "type": kind,
                    "definitions": [self.schema(entry) for entry in node["definitions"]],
                    "schema": self.schema(node["schema"]),
                }
            finally:
                self._definitions.pop()
        out: dict[str, Any] = {"type": kind}
        for name in sorted(set(node) & allowed, key=list(node).index):
            out[name] = self._member(kind, name, node[name])
        if kind in {"model", "dataclass"}:
            config = node.get("config") or {}
            out["extraBehavior"] = config.get("extra_fields_behavior", "ignore")
            out["validateByAlias"] = config.get("validate_by_alias", True)
            out["validateByName"] = config.get("validate_by_name", False)
        if kind == "default":
            factory = out.pop("default_factory", None)
            if out.pop("default_factory_takes_data", False):
                raise ValueError("carrier: default_factory_takes_data is unsupported")
            if factory is not None:
                out["default"] = to_jsonable_python(factory())
        return out

    def _member(self, kind: str, name: str, value: Any) -> Any:
        if name in {"schema", "items_schema", "keys_schema", "values_schema"}:
            return self.schema(value)
        if name in {"ref", "schema_ref"}:
            return self._ref(value)
        if name == "cls":
            return f"{value.__module__}.{value.__qualname__}"
        if name == "function":
            return self._function(value)
        if name == "default_factory":
            return value
        if name == "members":
            return [to_jsonable_python(member.value) for member in value]
        if name in {"default", "expected"}:
            return to_jsonable_python(value)
        if name == "fields" and kind == "model-fields":
            return [{"name": field, **self.schema(entry)} for field, entry in value.items()]
        if name == "fields" and kind == "dataclass-args":
            return [self.schema(entry) for entry in value]
        if name == "choices":
            return [self._choice(choice) for choice in value]
        return to_jsonable_python(value)

    def _ref(self, ref: str) -> str:
        name = ref.rsplit(":", 1)[0]
        previous = self._refs.setdefault(name, ref)
        if previous != ref:
            raise ValueError(f"carrier: ref {name!r} is not unique ({previous!r}, {ref!r})")
        return name

    def _function(self, function: dict[str, Any]) -> str:
        unknown = set(function) - FUNCTION_KEYS
        if unknown:
            raise ValueError(f"carrier: unsupported function keys {sorted(unknown)}")
        target = function["function"]
        owner = getattr(target, "__self__", None)
        if isinstance(owner, type):
            name = f"{owner.__module__}.{owner.__qualname__}.{target.__name__}"
        else:
            name = f"{target.__module__}.{target.__qualname__}"
        self.functions.add(name)
        return name

    def _choice(self, choice: Any) -> dict[str, Any]:
        if isinstance(choice, tuple):
            schema, label = choice
        else:
            schema, label = choice, self._label(choice)
        return {"label": label, "schema": self.schema(schema)}

    def _label(self, choice: Mapping[str, Any]) -> str:
        definitions = [entry for scope in self._definitions for entry in scope]
        wrapped = (
            {"type": "definitions", "schema": choice, "definitions": definitions}
            if definitions
            else choice
        )
        return SchemaValidator(cast(Any, wrapped)).title


def _nested_model(annotation: object) -> type[BaseModel] | None:
    if isinstance(annotation, type) and issubclass(annotation, BaseModel):
        return annotation
    for argument in getattr(annotation, "__args__", ()):
        if isinstance(argument, type) and issubclass(argument, BaseModel):
            return argument
    return None


def _model_field(source_path: str | None) -> FieldInfo | None:
    """The DaemonConfig field an exact key's source path names, if it resolves.

    Supplemental daemon-owned keys have no model source path.
    """
    if source_path is None:
        return None
    model: type[BaseModel] | None = DaemonConfig
    field: FieldInfo | None = None
    for segment in source_path.split("."):
        if model is None or segment not in model.model_fields:
            return None
        field = model.model_fields[segment]
        model = _nested_model(field.annotation)
    return field


def _validated_annotation(spec: RegistrySpec) -> object:
    """An exact key's annotation with its model field's constraints (ge, le, gt, ...).

    The registry carries the bare field type, so the per-key spec would drop the
    constraints the full DaemonConfig load enforces. Pattern keys keep their mapping
    value type, whose own constraints already travel inside it.
    """
    if not isinstance(spec, ConfigKeySpec):
        return spec.annotation
    field = _model_field(spec.source_path)
    if field is None or not field.metadata:
        return spec.annotation
    return Annotated[(spec.annotation, *field.metadata)]


def _carrier_spec(spec: RegistrySpec) -> dict[str, Any]:
    schema = CarrierSerializer().schema(TypeAdapter(_validated_annotation(spec)).core_schema)
    # Two-sided integer spec bounds precede strictness in the native registry.
    if schema["type"] == "int" and {"ge", "le", "strict"} <= schema.keys():
        schema["strict"] = schema.pop("strict")
    entry: dict[str, Any] = {
        "key": spec.key,
        "pattern": isinstance(spec, ConfigPatternSpec),
        "visibility": spec.visibility.value,
        "activation": spec.activation.value,
        "secrecy": spec.secrecy.value,
        "sourcePath": spec.source_path,
        "placeholders": list(spec.placeholders) if isinstance(spec, ConfigPatternSpec) else [],
        "referenceFields": [field.name for field in config_structured_reference_fields(spec)],
        "schema": schema,
        "fields": [
            {
                "name": field.name,
                "secrecy": field.secrecy.value,
                "schema": CarrierSerializer().schema(TypeAdapter(field.annotation).core_schema),
            }
            for field in spec.field_specs
        ],
    }
    return entry


def _has_function(schema: object) -> bool:
    if isinstance(schema, dict):
        return str(schema.get("type", "")).startswith("function-") or any(
            _has_function(value) for value in schema.values()
        )
    return isinstance(schema, list) and any(_has_function(value) for value in schema)


def _check_rust_only(row: dict[str, Any], python_keys: Set[str]) -> None:
    """Refuse a marked row that Python defines or that needs Python to describe it."""
    key = row["key"]
    if row["rustOnly"] is not True:
        raise ValueError(f"rustOnly must be true: {key}")
    if key in python_keys:
        raise ValueError(f"Rust-only registry key also defined by Python: {key}")
    if row["pattern"]:
        raise ValueError(f"Unsupported Rust-only pattern: {key}")
    if row["fields"]:
        raise ValueError(f"Unsupported Rust-only structured fields: {key}")
    if _has_function(row["schema"]):
        raise ValueError(f"Unsupported Rust-only function schema: {key}")


def _rust_only_contract_entry(row: dict[str, Any]) -> dict[str, Any]:
    return {
        "key": row["key"],
        "activation": row["activation"],
        "default": row["default"],
        "description": row["description"],
        "machineExport": row["machineExport"],
        "namespace": row["namespace"],
        "secrecy": row["secrecy"],
        "visibility": row["visibility"],
        "type": row.get("contractType", row["type"]),
        "daemonKey": row["sourcePath"] is not None,
    }


def _rust_only_carrier_spec(row: dict[str, Any]) -> dict[str, Any]:
    return {
        "key": row["key"],
        "pattern": False,
        "visibility": row["visibility"],
        "activation": row["activation"],
        "secrecy": row["secrecy"],
        "sourcePath": row["sourcePath"],
        "placeholders": [],
        "referenceFields": [],
        "schema": row["schema"],
        "fields": [],
    }


def _authored_entries() -> list[dict[str, Any]]:
    """The authored rows by sequence, once Python or a rustOnly mark accounts for each key."""
    entries = json.loads(AUTHORED_REGISTRY_PATH.read_bytes())["entries"]
    sequence_by_key: dict[str, int] = {}
    used_sequences: set[int] = set()
    for entry in entries:
        key, sequence = entry["key"], entry["seq"]
        if key in sequence_by_key:
            raise ValueError(f"Duplicate registry key: {key}")
        if sequence in used_sequences:
            raise ValueError(f"Duplicate registry sequence: {sequence}")
        sequence_by_key[key] = sequence
        used_sequences.add(sequence)

    python_keys = {spec.key for spec in CONFIG_REGISTRY.specs}
    rust_only = [entry for entry in entries if "rustOnly" in entry]
    for entry in rust_only:
        _check_rust_only(entry, python_keys)
    explained = python_keys | {entry["key"] for entry in rust_only}
    if sequence_by_key.keys() != explained:
        missing = ", ".join(sorted(explained - sequence_by_key.keys()))
        unexpected = ", ".join(sorted(sequence_by_key.keys() - explained))
        raise ValueError(
            f"Validation registry key mismatch (missing authored keys: {missing or 'none'}; "
            f"unexpected authored keys: {unexpected or 'none'})"
        )
    return sorted(entries, key=lambda entry: entry["seq"])


def _carrier_specs() -> list[dict[str, Any]]:
    specs = {spec.key: spec for spec in CONFIG_REGISTRY.specs}
    return [
        _rust_only_carrier_spec(row) if row.get("rustOnly") else _carrier_spec(specs[row["key"]])
        for row in _authored_entries()
    ]


def build_validation_carrier() -> dict[str, object]:
    """gruntime's validation carrier: every registry spec and DaemonConfig's core schema."""
    candidate = CarrierSerializer()
    candidate_schema = candidate.schema(DaemonConfig.__pydantic_core_schema__)
    return {
        "pydantic": pydantic.VERSION,
        "pydanticCore": pydantic_core.__version__,
        "specs": _carrier_specs(),
        "candidate": candidate_schema,
        "functions": sorted(candidate.functions),
    }


def render_validation_carrier() -> bytes:
    """Serialize the carrier in authored registry sequence as UTF-8 bytes.

    Each spec renders compactly on its own line, keeping the asset under the
    repository's large-file limit while diffs stay per key.
    """

    def compact(value: object) -> str:
        return json.dumps(value, ensure_ascii=False, separators=(",", ":"))

    carrier = build_validation_carrier()
    lines = ["{"]
    for name, value in carrier.items():
        if name == "specs":
            specs = cast(list[object], value)
            body = ",\n".join(f"  {compact(spec)}" for spec in specs)
            lines.append(f'"specs":[\n{body}\n],')
        else:
            lines.append(f"{compact(name)}:{compact(value)},")
    lines[-1] = lines[-1].removesuffix(",")
    lines.append("}")
    return ("\n".join(lines) + "\n").encode()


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
    parser.add_argument(
        "--stdout-validation-carrier",
        action="store_true",
        help="write the generated gruntime validation carrier to stdout",
    )
    args = parser.parse_args()
    flags = (
        args.stdout,
        args.stdout_web,
        args.stdout_policy_vectors,
        args.stdout_validation_carrier,
    )
    if sum(flags) > 1:
        parser.error("the --stdout* flags are mutually exclusive")
    if args.stdout_validation_carrier:
        sys.stdout.buffer.write(render_validation_carrier())
        return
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
    VALIDATION_CARRIER_PATH.parent.mkdir(parents=True, exist_ok=True)
    VALIDATION_CARRIER_PATH.write_bytes(render_validation_carrier())


if __name__ == "__main__":
    main()
