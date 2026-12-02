"""Loader for the HTTP contract corpus across schema 2 and schema 3.

Schema 2 cases (``tests/contracts/http/``) are all kind ``http`` and carry no ``kind``.
Schema 3 cases (``tests/contracts/v3/``) name their kind and the exact ledger key they cite.
This module validates files only. It sends no request and classifies nothing; replay and
recording live in the replay and recorder modules.
"""

from __future__ import annotations

import functools
import json
import re
from collections.abc import Mapping
from pathlib import Path, PurePosixPath
from typing import Any

from tests.contracts.b64json_placeholder import ANSWERS_KEY, answers_problem
from tests.contracts.catalog.daemon_restart import RESTART_KEY, restart_problem
from tests.contracts.catalog.fakes.stubs import STUB_CALLS_CHANNEL, stub_calls_problem
from tests.contracts.catalog.harness_startup import (
    HARNESS_STARTUP_KEYS,
    harness_startup_problem,
    qdrant_hold_problem,
    qdrant_state_problem,
)
from tests.contracts.catalog.post_answer_wait import WAIT_KEY, wait_problem
from tests.contracts.http_corpus import (
    BACKEND_VALUES,
    CORPUS_DIR,
    CREDENTIALS,
    MANIFEST_NAME,
    ORIGIN_VALUES,
    PARITY_VALUES,
    RECORDER_CREDENTIALS,
    SCHEMA_VERSIONS,
    CorpusError,
    check_multipart,
    is_known_credential,
)
from tests.contracts.normalizers_v3 import FIELD_NORMALIZERS, NormalizationError, pattern_of
from tests.contracts.pilot_minted import capture_edge_admitted
from tests.contracts.platform_http import case_key_refusal
from tests.contracts.recorder_v3_seeds import HOLD_QDRANT_SEED, SEED_KINDS

V2_DIR = CORPUS_DIR
V3_DIR = Path(__file__).resolve().parent / "v3"
# JSON vectors kept beside the schema 3 cases. Tests read them; the loader never replays them.
V3_NON_CASE_FILES = frozenset({"grant_encoding.json", "landing_freeze_vector.json"})
KINDS = frozenset({"http", "mcp", "ws", "cli"})
# ``shutdown_marker`` captures the shutdown source marker a request writes under the run home.
CHANNELS = frozenset(
    {
        "pg_notify",
        "ws_publish",
        "files_home_write",
        "provider_edge",
        "external_argv",
        "cli_files_write",
        "llm_edge",
        "provider_loopback",
        "qdrant_state",
        "git_delta",
        STUB_CALLS_CHANNEL,
        "shutdown_marker",
    }
)
# A seed step that names one recorder fixture (recorder_admin.FIXTURES) by a non-empty string.
FIXTURE_SEED_KIND = "fixture"
# The roots a cli case's cli_files_write side effect may snapshot: the CLI home or its cwd.
CLI_FILES_ROOTS = frozenset({"home", "cwd"})
# The run home directories a files_home_write capture may snapshot; a match without a root names
# the first.
HOME_CAPTURE_ROOTS = ("files", "backups", "runtime")
AFTER_NORMALIZERS = frozenset({"timestamp", "ts_rank"})
ORDER_MODES = frozenset({"set", "as_recorded"})
UNORDERED = "unordered"
# The field normalizer that replaces each match of its declared regex inside a string value.
PATTERN = "pattern"
# The case kinds on whose response a pattern rule may stand: the only strings the Rust
# self-replay writes a pattern rule's sample back into.
PATTERN_KINDS = frozenset({"http", "mcp"})
PATTERN_PLACEMENT = "a pattern rule belongs on a response string of an http or mcp case"
MCP_TRANSPORTS = frozenset({"http", "stdio", "rest"})
TARGETS = frozenset({"front_door", "backend"})
GIT_STEP_KEYS = frozenset({"git", "worktrees", "dirty", "staged", "removed", "origin", "hooks"})
# The REST tool route, the one path on which an http seed step may expect a tool failure.
REST_TOOL_SEED_PREFIX = "/api/mcp/"
# The ledger's method for a route served under every method: its key admits any request method.
ANY_METHOD = "*"
# A placeholder an http seed step's capture_header binds a response header to.
_CAPTURE_PLACEHOLDER = re.compile(r"@[a-z][a-z0-9_]*@")
TAG_PREFIXES = frozenset({"intent_review", "known_bad_candidate", "set_recorded", "debt", "scope"})
# The one backend case with no front-door twin: a loopback request posing as a remote peer.
SIMULATED_PEER_TAG = "scope:simulated-peer"
_HEAD_TAG = re.compile(r"head:[0-9a-f]{40}")
_OBSERVED_TAG = re.compile(r"observed:after_tool_raised:[A-Z][A-Za-z0-9]*")
# The startup keys the daemon start applies around the family startup: the engine switches
# (recorder_v3_stores), the fake agents it puts on the daemon's PATH (recorder_v3_agents) and
# the fixture MCP servers it launches and registers (recorder_v3_mcp_fixtures).
RUN_STARTUP_KEYS = frozenset({"engines", "fake_agents", "mcp_fixtures"})
# The startup block (schema 3 manifest): the keys of one family's entry and of one channel row.
# The first three are applied as landed, the next five are the pilot keys the startup applier owns,
# keep_cors_origins sets a variable in the daemon's environment, and the run startup keys are
# applied by the daemon start; synthetic_only removes the harness's bundled definition copies from
# the family project before the daemon starts.
STARTUP_KEYS = frozenset(
    {
        "config",
        "engines",  # a pilot key too: recorder_v3_engines applies it after the e2e seed
        "channels",
        "secrets",
        "definitions",
        "mcp_servers",
        "break_glass",
        "git_histories",
        "sql",
        "keep_cors_origins",
        "synthetic_only",
        # The catalog harness keys (stubs, loopback fakes): the recorder daemon applies them
        # itself, before the start, and they never reach the startup applier.
        *HARNESS_STARTUP_KEYS,
        *RUN_STARTUP_KEYS,
        # a pilot key too: recorder_v3_code_index seeds it before the start, indexes it after
        "code_index_project",
        # a pilot key too: recorder_v3_files_home writes its files under the run home's files root
        "files_home_files",
    }
)
# One startup MCP server: the keys it may name, each passed to the server manager's upsert.
STARTUP_MCP_KEYS = frozenset(
    {"name", "transport", "command", "args", "enabled", "description", "connect_timeout"}
)
GIT_HISTORY_KEYS = frozenset({"commits", "expected_shas"})
GIT_COMMIT_KEYS = frozenset({"branch", "message", "files"})
_SHA_TEXT = re.compile(r"[0-9a-f]{40}")
# The definition kinds of a pilot startup entry; each item names itself and carries its body.
DEFINITION_KINDS = ("rules", "agents", "pipelines")
STARTUP_CHANNEL_KEYS = frozenset({"id", "channel_type", "name", "enabled", "config"})
# The config registry's generated contract: each key's type, and the fields a list item declares.
CONFIG_CONTRACT_PATH = (
    Path(__file__).resolve().parents[2] / "crates/gcore/assets/config/runtime_config_contract.json"
)
SECRET_REFERENCE = "$secret:"
_SECRET_NAME = re.compile(r"[a-z][a-z0-9_]*")
_ROUTE_PARAMETER = re.compile(r"\{[^{}/]+\}")
_UUID_TEXT = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
# Keys appear in this order; absent keys are omitted.
V3_KEY_ORDER = (
    "schema_version",
    "name",
    "kind",
    "family",
    "backend",
    "credential",
    "target",
    "daemon",
    "group",
    "tags",
    "ledger_key",
    "request",
    "invocation",
    "seed",
    "response",
    "db_delta",
    "side_effects",
    WAIT_KEY,
    "cors_headers",
    "platform_http",
    "normalizers",
    ANSWERS_KEY,
    "mask",
    "waiver",
    "native_response",
)
# ``response`` is required unless the cited waiver is a native-extension
# (see _check_response_presence).
V3_REQUIRED_KEYS = frozenset(
    {
        "schema_version",
        "name",
        "kind",
        "family",
        "backend",
        "credential",
        "ledger_key",
        "mask",
    }
)
_KEY_PATTERNS = {
    "http": re.compile(r"HTTP (?P<method>[A-Z]+|\*) (?P<template>/\S*)"),
    "mcp": re.compile(r"MCP (?:(?P<transport>HTTP|stdio) )?(?P<server>[^\s:]+):(?P<tool>\S+)"),
    "ws": re.compile(r"WS message (?P<type>\S+)"),
    # A full Click command path: one or more words, each separated by a single space.
    "cli": re.compile(r"CLI gobby (?P<words>\S+(?: \S+)*)"),
}


def load_manifest(corpus_dir: Path) -> dict[str, Any]:
    """Read one manifest, accepting schema versions 2 and 3 only."""
    manifest = _read_object(corpus_dir / MANIFEST_NAME)
    version = manifest.get("schema_version")
    if not isinstance(version, int) or version not in SCHEMA_VERSIONS:
        raise CorpusError(
            f"{corpus_dir.name}/{MANIFEST_NAME}: schema_version {version!r} is neither 2 nor 3"
        )
    cases = manifest.get("cases")
    if not isinstance(cases, list) or not all(
        isinstance(name, str) and name.endswith(".json") for name in cases
    ):
        raise CorpusError(f"{corpus_dir.name}/{MANIFEST_NAME}: cases must be .json file names")
    families = manifest.get("families")
    if not isinstance(families, dict):
        raise CorpusError(f"{corpus_dir.name}/{MANIFEST_NAME}: families must be an object")
    for name, family in families.items():
        if (
            not isinstance(family, dict)
            or family.get("parity") not in PARITY_VALUES
            or family.get("origin") not in ORIGIN_VALUES
        ):
            raise CorpusError(f"family {name!r} needs a parity and an origin")
    label = f"{corpus_dir.name}/{MANIFEST_NAME}"
    shared = manifest.get("shared_families", [])
    if not isinstance(shared, list) or not all(name in families for name in shared):
        raise CorpusError(f"{label}: shared_families must name manifest families")
    groups = manifest.get("groups", {})
    if not isinstance(groups, dict) or not all(
        family in families and isinstance(declared, dict) for family, declared in groups.items()
    ):
        raise CorpusError(f"{label}: groups must map manifest families to named groups")
    for family, declared in groups.items():
        for group, additions in declared.items():
            _check_startup_entry(additions, f"{family}/{group}", label)
    if "startup" in manifest:
        if version != 3:
            raise CorpusError(f"{label}: startup is valid only in schema 3")
        _check_startup(manifest["startup"], families, label)
    return manifest


def load_cases(corpus_dir: Path) -> list[dict[str, Any]]:
    """Load and validate one manifest's cases, in manifest order.

    A schema 3 directory must list every JSON case file in it: an unlisted file is refused rather
    than silently left out of the replay.
    """
    manifest = load_manifest(corpus_dir)
    version = manifest["schema_version"]
    families: Mapping[str, Any] = manifest["families"]
    if version == 3:
        _check_listed_files(corpus_dir, manifest["cases"])
    cases: list[dict[str, Any]] = []
    for file_name in manifest["cases"]:
        case = _read_object(corpus_dir / file_name)
        _validate_case(case, file_name=file_name, version=version, families=families)
        if version == 3:
            _check_pilot_keys(case, file_name, manifest.get("groups", {}))
            _check_request_loopbacks(case, file_name, manifest)
        cases.append(case)
    _check_backend_twins(cases)
    return cases


def _check_request_loopbacks(
    case: Mapping[str, Any], file_name: str, manifest: Mapping[str, Any]
) -> None:
    from tests.contracts.catalog.daemon_cases import map_request_loopbacks
    from tests.contracts.pilot_replay import group_key, group_startup

    names: set[str] = set()

    def collect(found: re.Match[str]) -> str:
        names.add(found.group(1))
        return found.group(0)

    map_request_loopbacks(case, collect)
    if names:
        startup = group_startup(group_key(case, manifest), case["family"], manifest) or {}
        unknown = sorted(names.difference(startup.get("loopback_fakes", {})))
        if unknown:
            raise CorpusError(
                f"{file_name}: request names the undeclared loopback fake {unknown[0]}"
            )


def _check_listed_files(corpus_dir: Path, listed: list[str]) -> None:
    """Refuse a schema 3 JSON file that is neither listed, the manifest, nor a declared vector."""
    for path in sorted(corpus_dir.glob("*.json")):
        if path.name == MANIFEST_NAME or path.name in listed or path.name in V3_NON_CASE_FILES:
            continue
        raise CorpusError(
            f"{path.name}: a .json file in this corpus is not listed in {MANIFEST_NAME} "
            "and is not a declared non-case vector"
        )


def load_corpus() -> list[dict[str, Any]]:
    """Every case in replay order: the schema 2 manifest's cases, then the schema 3 manifest's."""
    return [*load_cases(V2_DIR), *load_cases(V3_DIR)]


def case_kind(case: Mapping[str, Any]) -> str:
    """A case's kind. Schema 2 cases carry no kind and are kind ``http``."""
    return str(case.get("kind", "http"))


def _read_object(path: Path) -> dict[str, Any]:
    document = json.loads(path.read_text())
    if not isinstance(document, dict):
        raise CorpusError(f"{path.name} must be a JSON object")
    return document


def _validate_case(
    case: Mapping[str, Any], *, file_name: str, version: int, families: Mapping[str, Any]
) -> None:
    if case.get("schema_version") != version:
        raise CorpusError(
            f"{file_name}: schema_version {case.get('schema_version')!r} "
            f"differs from manifest {version!r}"
        )
    if case.get("name") != file_name.removesuffix(".json"):
        raise CorpusError(f"{file_name}: name {case.get('name')!r} must equal the file stem")
    family = case.get("family")
    if not isinstance(family, str) or family not in families:
        raise CorpusError(f"{file_name}: family {family!r} is not in the manifest")
    if case.get("backend") not in BACKEND_VALUES:
        raise CorpusError(
            f"{file_name}: backend {case.get('backend')!r} is neither 'up' nor 'down'"
        )
    # Schema 3 takes the recipe grammar, and the admin lifecycle recipes the recorder materializes.
    known = (
        case.get("credential") in CREDENTIALS
        if version == 2
        else case.get("credential") in RECORDER_CREDENTIALS
        or is_known_credential(case.get("credential"))
    )
    if not known:
        raise CorpusError(f"{file_name}: credential {case.get('credential')!r} is unknown")
    if version == 2:
        _validate_schema_2(case, file_name)
    else:
        _validate_schema_3(case, file_name)


def _validate_schema_2(case: Mapping[str, Any], file_name: str) -> None:
    if "kind" in case:
        raise CorpusError(f"{file_name}: a schema 2 case carries no kind")
    _check_request(case, file_name)
    _check_response(case["response"], "http", file_name)
    _check_mask_shape(case, file_name)


def _validate_schema_3(case: Mapping[str, Any], file_name: str) -> None:
    unknown = [key for key in case if key not in V3_KEY_ORDER]
    if unknown:
        raise CorpusError(f"{file_name}: unknown key {unknown[0]!r}")
    missing = sorted(V3_REQUIRED_KEYS - set(case))
    if missing:
        raise CorpusError(f"{file_name}: missing required key {missing[0]!r}")
    positions = [V3_KEY_ORDER.index(key) for key in case]
    if positions != sorted(positions):
        raise CorpusError(f"{file_name}: keys are out of key order")
    kind = case["kind"]
    if kind not in KINDS:
        raise CorpusError(f"{file_name}: unknown kind {kind!r}")
    _check_response_presence(case, file_name)
    if kind == "http":
        if "request" not in case:
            raise CorpusError(f"{file_name}: request is required for kind http")
        if "invocation" in case:
            raise CorpusError(f"{file_name}: invocation is only for kinds mcp, ws and cli")
        _check_request(case, file_name)
    else:
        if "request" in case:
            raise CorpusError(f"{file_name}: request is only for kind http")
        if "invocation" not in case:
            raise CorpusError(f"{file_name}: invocation is required for kind {kind}")
    key_match = _check_ledger_key(case, kind, file_name)
    if kind != "http":
        _check_invocation(case, kind, key_match, file_name)
    if "response" in case and not _is_rest_call(case):
        _check_response(case["response"], kind, file_name)
    _check_native_response(case, kind, file_name)
    _check_mask_shape(case, file_name)
    for name in ("seed", "db_delta", "side_effects", "normalizers", "waiver"):
        if name in case:
            _check_optional(case, name, file_name)
    if ANSWERS_KEY in case and (problem := answers_problem(case[ANSWERS_KEY])) is not None:
        raise CorpusError(f"{file_name}: {problem}")
    if WAIT_KEY in case and (problem := wait_problem(case[WAIT_KEY])) is not None:
        raise CorpusError(f"{file_name}: {problem}")
    for entry in case.get("db_delta", []):
        _check_db_delta(entry, file_name)
    for effect in case.get("side_effects", []):
        _check_side_effect(effect, file_name)
        _check_external_argv(effect, kind, file_name)
        _check_cli_files(effect, kind, file_name)
    _check_mask_resolves(case, file_name)


def _is_native_extension(case: Mapping[str, Any]) -> bool:
    """A waiver id ends in ``.native-extension`` exactly as ``Waiver.native_extension`` reads it."""
    waiver = case.get("waiver")
    return isinstance(waiver, str) and waiver.endswith(".native-extension")


def _is_rest_call(case: Mapping[str, Any]) -> bool:
    """A kind mcp case on the REST transport answers the tool's JSON body, which is any value."""
    invocation = case.get("invocation")
    return (
        case.get("kind") == "mcp"
        and isinstance(invocation, dict)
        and invocation.get("transport") == "rest"
    )


def _check_response_presence(case: Mapping[str, Any], file_name: str) -> None:
    """A native-extension citation has no Python response; every other case has one."""
    if _is_native_extension(case):
        if "response" in case:
            raise CorpusError(f"{file_name}: a native-extension waiver cannot carry a response")
    elif "response" not in case:
        raise CorpusError(
            f"{file_name}: missing required key 'response' (only a native-extension omits it)"
        )


def _check_native_response(case: Mapping[str, Any], kind: str, file_name: str) -> None:
    """A case carries a ``native_response`` exactly when it cites a waiver, in its kind's shape."""
    if "waiver" not in case:
        if "native_response" in case:
            raise CorpusError(
                f"{file_name}: native_response is only for a case that cites a waiver"
            )
        return
    if "native_response" not in case:
        raise CorpusError(f"{file_name}: a case that cites a waiver requires a native_response")
    if not _is_rest_call(case):
        _check_response(case["native_response"], kind, file_name, subject="native_response")


def _check_optional(case: Mapping[str, Any], name: str, file_name: str) -> None:
    value = case[name]
    if name == "waiver":
        if not isinstance(value, str):
            raise CorpusError(f"{file_name}: waiver must be a waiver id")
    elif name == "normalizers":
        _check_normalizers(
            value,
            file_name,
            allow_unordered=True,
            allow_pattern=case.get("kind") in PATTERN_KINDS,
        )
        _check_pointer_keys(value, file_name)
    elif name == "seed":
        if not isinstance(value, list) or not all(_is_seed_step(step) for step in value):
            raise CorpusError(
                f"{file_name}: each seed step is one http, sql, fixture or pilot seed object"
            )
        bound: set[str] = set()
        for step in value:
            _check_seed_expect(step, file_name)
            _check_seed_capture(step, file_name, bound)
            _check_seed_capture_edge(step, file_name, bound)
            if HOLD_QDRANT_SEED in step:
                problem = qdrant_hold_problem(step[HOLD_QDRANT_SEED])
                if problem is not None:
                    raise CorpusError(f"{file_name}: {HOLD_QDRANT_SEED} {problem}")
            if RESTART_KEY in step:
                if case.get("daemon") != "own":
                    raise CorpusError(f'{file_name}: {RESTART_KEY} requires "daemon": "own"')
                if (problem := restart_problem(step[RESTART_KEY])) is not None:
                    raise CorpusError(f"{file_name}: {RESTART_KEY} {problem}")
    elif not isinstance(value, list):
        raise CorpusError(f"{file_name}: {name} must be a list")


def _is_seed_step(step: Any) -> bool:
    """One key of a known kind, or a git step's keys; a fixture step names its fixture."""
    if not isinstance(step, dict):
        return False
    if "git" in step:
        return set(step) <= GIT_STEP_KEYS
    if len(step) != 1:
        return False
    if FIXTURE_SEED_KIND in step:
        fixture = step[FIXTURE_SEED_KIND]
        return isinstance(fixture, str) and bool(fixture)
    return next(iter(step)) in SEED_KINDS | {RESTART_KEY}


def _check_seed_expect(step: Mapping[str, Any], file_name: str) -> None:
    """An http seed step's ``expect`` is ``tool_failure``, and only on the REST tool route."""
    http = step.get("http")
    if not isinstance(http, Mapping) or "expect" not in http:
        return
    if http["expect"] != "tool_failure":
        raise CorpusError(f"{file_name}: a seed step's expect must be 'tool_failure'")
    if not str(http.get("path", "")).startswith(REST_TOOL_SEED_PREFIX):
        raise CorpusError(
            f"{file_name}: a seed step's expect applies only under {REST_TOOL_SEED_PREFIX}"
        )


def _check_seed_capture(step: Mapping[str, Any], file_name: str, bound: set[str]) -> None:
    """An http seed step's ``capture_header`` maps header names to distinct placeholders.

    ``bound`` holds the placeholders the earlier steps of the seed captured into. A placeholder is
    bound once in the whole seed, and this step's placeholders are added to it.
    """
    http = step.get("http")
    if not isinstance(http, Mapping) or "capture_header" not in http:
        return
    capture = http["capture_header"]
    valid = (
        isinstance(capture, Mapping)
        and bool(capture)
        and all(isinstance(name, str) and name.strip() == name and name for name in capture)
        and all(
            isinstance(value, str) and _CAPTURE_PLACEHOLDER.fullmatch(value)
            for value in capture.values()
        )
        and len(set(capture.values())) == len(capture)
    )
    if not valid:
        raise CorpusError(
            f"{file_name}: a seed step's capture_header maps header names to distinct "
            "@placeholder@ names"
        )
    rebound = sorted(bound.intersection(capture.values()))
    if rebound:
        raise CorpusError(
            f"{file_name}: a seed step's capture_header captures into {', '.join(rebound)}, "
            "which an earlier seed step bound"
        )
    bound.update(capture.values())


def _check_seed_capture_edge(step: Mapping[str, Any], file_name: str, bound: set[str]) -> None:
    """An http seed step's ``capture_edge`` binds edge values to placeholders nothing else bound.

    ``bound`` already holds this step's capture_header placeholders, so one step cannot bind a
    placeholder twice either.
    """
    http = step.get("http")
    if not isinstance(http, Mapping) or "capture_edge" not in http:
        return
    capture = http["capture_edge"]
    if not capture_edge_admitted(capture):
        raise CorpusError(
            f"{file_name}: a seed step's capture_edge is a non-empty host and fields mapping "
            "JSON pointers to distinct @placeholder@ names"
        )
    rebound = sorted(bound.intersection(capture["fields"].values()))
    if rebound:
        raise CorpusError(
            f"{file_name}: a seed step's capture_edge captures into {', '.join(rebound)}, "
            "which another capture bound"
        )
    bound.update(capture["fields"].values())


def _check_pilot_keys(case: Mapping[str, Any], file_name: str, groups: Mapping[str, Any]) -> None:
    """The recording keys of a pilot case: its target, daemon, group, tags and cors_headers."""
    if "cors_headers" in case and (case["cors_headers"] is not True or case["kind"] != "http"):
        raise CorpusError(f"{file_name}: cors_headers, when present, is true on an http case")
    if case.get("target", "front_door") not in TARGETS:
        raise CorpusError(f"{file_name}: target {case.get('target')!r} is unknown")
    if "daemon" in case and case["daemon"] != "own":
        raise CorpusError(f"{file_name}: daemon must be 'own'")
    if "group" in case:
        if "daemon" in case:
            raise CorpusError(f"{file_name}: a case names a daemon or a group, not both")
        declared = groups.get(str(case.get("family")), {})
        if not isinstance(declared, Mapping) or case["group"] not in declared:
            raise CorpusError(f"{file_name}: group {case['group']!r} is not declared")
    if "tags" in case:
        _check_tags(case["tags"], file_name)
    platform = case_key_refusal(case)
    if platform is not None:
        raise CorpusError(f"{file_name}: {platform}")


def _check_tags(tags: Any, file_name: str) -> None:
    if not isinstance(tags, list) or not all(isinstance(tag, str) for tag in tags):
        raise CorpusError(f"{file_name}: tags must be a list of strings")
    heads = [tag for tag in tags if tag.startswith("head:")]
    if len(heads) != 1 or _HEAD_TAG.fullmatch(heads[0]) is None:
        raise CorpusError(f"{file_name}: tags need exactly one head:<40 hex> tag")
    for tag in tags:
        if tag in heads:
            continue
        if _OBSERVED_TAG.fullmatch(tag) is not None:
            continue
        prefix, separator, rest = tag.partition(":")
        if not separator or prefix not in TAG_PREFIXES or not rest:
            raise CorpusError(f"{file_name}: tag {tag!r} is not in the tag vocabulary")


def _check_backend_twins(cases: list[dict[str, Any]]) -> None:
    """Every backend-target case has a front-door twin with its ledger key and request.

    A case tagged as a simulated peer has none by construction: the front door overwrites the
    forwarding header it sends.
    """
    front = [
        (case.get("ledger_key"), json.dumps(case.get("request"), sort_keys=True))
        for case in cases
        if case.get("target", "front_door") != "backend"
    ]
    for case in cases:
        if case.get("target") != "backend" or SIMULATED_PEER_TAG in case.get("tags", []):
            continue
        pair = (case.get("ledger_key"), json.dumps(case.get("request"), sort_keys=True))
        if pair not in front:
            raise CorpusError(f"{case['name']}.json: a backend case has no front-door twin")


def _check_request(case: Mapping[str, Any], file_name: str) -> None:
    request = case["request"]
    if (
        not isinstance(request, dict)
        or not isinstance(request.get("method"), str)
        or not isinstance(request.get("path"), str)
    ):
        raise CorpusError(f"{file_name}: request needs a method and a path")
    check_multipart(request, file_name)


def _check_response(response: Any, kind: str, file_name: str, *, subject: str = "response") -> None:
    """``response`` (or the ``subject`` that carries a response) has ``kind``'s response shape."""
    if kind == "ws":
        valid = isinstance(response, list) and all(isinstance(frame, str) for frame in response)
    elif kind == "cli":
        valid = (
            isinstance(response, dict)
            and isinstance(response.get("exit"), int)
            and isinstance(response.get("stdout"), str)
            and isinstance(response.get("stderr"), str)
        )
    elif kind == "mcp":
        # Both transports record the JSON-RPC message for the tools/call, result or error.
        valid = (
            isinstance(response, dict)
            and response.get("jsonrpc") == "2.0"
            and isinstance(response.get("id"), int)
            and ("result" in response) != ("error" in response)
        )
    else:
        valid = isinstance(response, dict) and isinstance(response.get("status"), int)
    if not valid:
        raise CorpusError(f"{file_name}: {subject} has the wrong shape for kind {kind}")


def _check_mask_shape(case: Mapping[str, Any], file_name: str) -> None:
    mask = case["mask"]
    if not isinstance(mask, list) or not all(isinstance(pointer, str) for pointer in mask):
        raise CorpusError(f"{file_name}: mask must be a list of pointers")


def _check_mask_resolves(case: Mapping[str, Any], file_name: str) -> None:
    for pointer in case["mask"]:
        if not pointer.startswith("/"):
            raise CorpusError(f"{file_name}: mask pointer {pointer!r} must start with '/'")
        if not _resolves(case, pointer):
            raise CorpusError(f"{file_name}: mask {pointer!r} matches no recorded field")


def _resolves(document: Any, pointer: str) -> bool:
    node: Any = document
    for raw in pointer[1:].split("/"):
        token = raw.replace("~1", "/").replace("~0", "~")
        if isinstance(node, dict) and token in node:
            node = node[token]
        elif isinstance(node, list) and token.isdigit() and int(token) < len(node):
            node = node[int(token)]
        else:
            return False
    return True


def _check_ledger_key(case: Mapping[str, Any], kind: str, file_name: str) -> dict[str, str | None]:
    key = case["ledger_key"]
    match = _KEY_PATTERNS[kind].fullmatch(key) if isinstance(key, str) else None
    if match is None:
        raise CorpusError(f"{file_name}: ledger_key {key!r} is not a {kind} key")
    if kind == "http":
        method = case["request"]["method"]
        if match["method"] != ANY_METHOD and match["method"] != method:
            raise CorpusError(
                f"{file_name}: ledger_key method {match['method']!r} differs from "
                f"request method {method!r}"
            )
        path = case["request"]["path"]
        if not _path_matches_template(path, match["template"]):
            raise CorpusError(
                f"{file_name}: ledger_key route {match['template']!r} does not match "
                f"request path {path!r} segment by segment"
            )
    if kind == "mcp" and match["transport"] and match["server"] != "gobby":
        raise CorpusError(f"{file_name}: ledger_key {key!r} needs the gobby server")
    return dict(match.groupdict())


def _path_matches_template(path: str, template: str) -> bool:
    """Match a ledger route with one segment per parameter and a span for ``{name:path}``."""
    pattern = template.split("/")
    if any(part.endswith(":path}") and _ROUTE_PARAMETER.fullmatch(part) for part in pattern):
        from tests.contracts.pilot_policy import route_matches

        return route_matches(template, path)
    segments = path.split("/")
    if len(segments) != len(pattern):
        return False
    for segment, expected in zip(segments, pattern, strict=True):
        if _ROUTE_PARAMETER.fullmatch(expected):
            if not segment:
                return False
        elif segment != expected:
            return False
    return True


def _check_invocation(
    case: Mapping[str, Any], kind: str, key: Mapping[str, str | None], file_name: str
) -> None:
    invocation = case["invocation"]
    if not isinstance(invocation, dict):
        raise CorpusError(f"{file_name}: invocation must be an object")
    if kind == "mcp":
        if not (
            isinstance(invocation.get("server"), str)
            and isinstance(invocation.get("tool"), str)
            and isinstance(invocation.get("arguments"), dict)
        ):
            raise CorpusError(f"{file_name}: invocation needs a server, a tool and arguments")
        if invocation.get("transport") not in MCP_TRANSPORTS:
            raise CorpusError(
                f"{file_name}: invocation.transport must be one of {sorted(MCP_TRANSPORTS)}"
            )
        key_transport = key["transport"]
        if key_transport is not None and key_transport.lower() != invocation["transport"]:
            raise CorpusError(
                f"{file_name}: ledger_key {case['ledger_key']!r} names transport "
                f"{key_transport!r} but invocation.transport is {invocation['transport']!r}"
            )
        if (invocation["server"], invocation["tool"]) != (key["server"], key["tool"]):
            raise CorpusError(
                f"{file_name}: invocation {invocation['server']}:{invocation['tool']} "
                f"differs from ledger_key {case['ledger_key']!r}"
            )
    elif kind == "ws":
        frames = invocation.get("frames")
        if not isinstance(frames, list) or not all(isinstance(frame, str) for frame in frames):
            raise CorpusError(f"{file_name}: invocation.frames must be text frames")
        for frame in frames:
            frame_type = _frame_type(frame, file_name)
            if frame_type != key["type"]:
                raise CorpusError(
                    f"{file_name}: frame type {frame_type!r} differs from "
                    f"ledger_key {case['ledger_key']!r}"
                )
    else:
        argv = invocation.get("argv")
        if not isinstance(argv, list) or not argv or not all(isinstance(arg, str) for arg in argv):
            raise CorpusError(f"{file_name}: invocation.argv must be a non-empty string list")
        _check_argv_prefix(argv, case["ledger_key"], str(key["words"]), file_name)
        stdin = invocation.get("stdin")
        if stdin is not None and not isinstance(stdin, str):
            raise CorpusError(f"{file_name}: invocation.stdin must be text or null")


def _check_argv_prefix(argv: list[str], ledger_key: str, words: str, file_name: str) -> None:
    """A cli argv starts with every word of its ledger key, in order."""
    expected = words.split(" ")
    if len(argv) < len(expected):
        raise CorpusError(
            f"{file_name}: argv {argv!r} is shorter than the {len(expected)} words of "
            f"ledger_key {ledger_key!r}"
        )
    for index, (arg, word) in enumerate(zip(argv, expected, strict=False)):
        if arg != word:
            raise CorpusError(
                f"{file_name}: argv[{index}] {arg!r} differs from ledger_key word {word!r} "
                f"of {ledger_key!r}"
            )


def _frame_type(frame: str, file_name: str) -> Any:
    try:
        decoded = json.loads(frame)
    except json.JSONDecodeError as error:
        raise CorpusError(f"{file_name}: frame is not JSON: {frame!r}") from error
    if not isinstance(decoded, dict):
        raise CorpusError(f"{file_name}: frame is not a JSON object: {frame!r}")
    return decoded.get("type")


def _check_normalizers(
    normalizers: Any,
    file_name: str,
    *,
    allow_after: bool = False,
    allow_unordered: bool = False,
    allow_pattern: bool = False,
) -> None:
    """Validate a normalizer map: each value is a name, or ``{"name", "after"}`` for timestamp.

    ``after`` names a sibling column and is legal only where ``allow_after`` says so (db_delta).
    A case's own normalizers (``allow_unordered``) may also declare a response collection
    ``{"name": "unordered", "key": "<field>"}``, which normalizers_v3 sorts by that field.
    A pattern rule stands only where ``allow_pattern`` says so: the case-level map of an http
    or mcp case, under a pointer that is /response or starts with /response/, never a db_delta
    column or a side-effect pointer.
    """
    if not isinstance(normalizers, dict):
        raise CorpusError(f"{file_name}: normalizers must be an object")
    for pointer, spec in normalizers.items():
        if allow_unordered and isinstance(spec, dict) and spec.get("name") == UNORDERED:
            key = spec.get("key")
            if set(spec) != {"name", "key"} or not isinstance(key, str) or not key:
                raise CorpusError(
                    f"{file_name}: normalizer {spec!r} needs exactly a name and a key field"
                )
            continue
        name, after = _normalizer_spec(spec, file_name)
        under_response = pointer == "/response" or pointer.startswith("/response/")
        if name == PATTERN and not (allow_pattern and under_response):
            raise CorpusError(f"{file_name}: {PATTERN_PLACEMENT}")
        if after is not None and not allow_after:
            raise CorpusError(f"{file_name}: 'after' is declared only on db_delta normalizers")


def _normalizer_spec(spec: Any, file_name: str) -> tuple[str, str | None]:
    if isinstance(spec, dict) and spec.get("name") == PATTERN:
        _check_pattern_spec(spec, file_name)
        return PATTERN, None
    if isinstance(spec, str):
        name, after = spec, None
    elif isinstance(spec, dict) and set(spec) <= {"name", "after"} and "name" in spec:
        name, after = spec["name"], spec.get("after")
        if after is not None and (not isinstance(after, str) or not after):
            raise CorpusError(f"{file_name}: normalizer 'after' must name a column")
    else:
        raise CorpusError(f"{file_name}: normalizer {spec!r} is not a field normalizer")
    if not isinstance(name, str) or name not in FIELD_NORMALIZERS:
        raise CorpusError(f"{file_name}: normalizer {name!r} is not a field normalizer")
    if after is not None and name not in AFTER_NORMALIZERS:
        raise CorpusError(
            f"{file_name}: only the timestamp normalizer takes 'after' (and its rank form ts_rank)"
        )
    return name, after


def _check_pattern_spec(spec: Mapping[str, Any], file_name: str) -> None:
    """A pattern normalizer is exactly ``{"name": "pattern", "pattern": "<regex>", "sample": ...}``.

    The checks are the normalizer's own (``normalizers_v3.pattern_of``): the regex compiles,
    matches its sample in full and matches the empty string nowhere, so every match it replaces
    holds at least one character.
    """
    try:
        pattern_of(spec)
    except NormalizationError as error:
        raise CorpusError(f"{file_name}: {error}") from error


def _check_pointer_keys(normalizers: Mapping[str, Any], file_name: str) -> None:
    """Case-level and side-effect normalizer keys are RFC 6901 pointers (see normalizers_v3)."""
    for pointer in normalizers:
        if not pointer.startswith("/"):
            raise CorpusError(f"{file_name}: normalizer key {pointer!r} must be a JSON pointer")


def _check_db_delta(entry: Any, file_name: str) -> None:
    if not isinstance(entry, dict):
        raise CorpusError(f"{file_name}: db_delta entries must be objects")
    table = entry.get("table")
    if not isinstance(table, str) or not table:
        raise CorpusError(f"{file_name}: db_delta table is required")
    key = entry.get("key")
    if not isinstance(key, list) or not key or not all(isinstance(col, str) for col in key):
        raise CorpusError(f"{file_name}: db_delta {table} key is required")
    columns = entry.get("columns")
    if columns != "all" and not (
        isinstance(columns, list) and columns and all(isinstance(col, str) for col in columns)
    ):
        raise CorpusError(f"{file_name}: db_delta {table} columns must be 'all' or a list")
    _check_normalizers(entry.get("normalizers", {}), file_name, allow_after=True)
    if "order" not in entry:
        raise CorpusError(f"{file_name}: db_delta {table} order is required")
    order = entry["order"]
    if not isinstance(order, str) or order not in ORDER_MODES:
        raise CorpusError(f"{file_name}: db_delta {table} order must be 'set' or 'as_recorded'")
    if order == "set" and "order_by" in entry:
        raise CorpusError(f"{file_name}: db_delta {table} order_by is not allowed with order 'set'")
    if order == "as_recorded":
        order_by = entry.get("order_by")
        if not isinstance(order_by, list) or not order_by:
            raise CorpusError(
                f"{file_name}: db_delta {table} order_by is required with order 'as_recorded'"
            )


def _check_side_effect(effect: Any, file_name: str) -> None:
    if (
        not isinstance(effect, dict)
        or not isinstance(effect.get("channel"), str)
        or effect["channel"] not in CHANNELS
        or not isinstance(effect.get("match"), dict)
    ):
        raise CorpusError(f"{file_name}: side effect needs a known channel and a match object")
    _check_normalizers(effect.get("normalizers", {}), file_name)
    _check_pointer_keys(effect.get("normalizers", {}), file_name)
    if effect["channel"] == "provider_edge":
        hosts = effect["match"].get("hosts")
        named = isinstance(hosts, list) and all(isinstance(host, str) and host for host in hosts)
        if not named or not hosts:
            raise CorpusError(f"{file_name}: a provider_edge side effect needs a hosts list")
    if effect["channel"] == "llm_edge":
        script, settle = effect["match"].get("script"), effect["match"].get("settle", "")
        if not isinstance(script, str) or not script or not isinstance(settle, str):
            raise CorpusError(f"{file_name}: an llm_edge side effect needs a script name")
    if effect["channel"] == "files_home_write":
        root = effect["match"].get("root", HOME_CAPTURE_ROOTS[0])
        if root not in HOME_CAPTURE_ROOTS:
            raise CorpusError(f"{file_name}: a files_home_write capture names an unknown root")
        glob = effect["match"].get("glob")
        if not isinstance(glob, str) or not glob:
            raise CorpusError(f"{file_name}: a files_home_write capture needs a glob")
    if effect["channel"] == "provider_loopback":
        _check_provider_loopback(effect["match"], file_name)
    if effect["channel"] == "qdrant_state" and (problem := qdrant_state_problem(effect["match"])):
        raise CorpusError(f"{file_name}: a qdrant_state capture {problem}")
    if effect["channel"] == "git_delta":
        _check_git_delta(effect["match"], file_name)
    if effect["channel"] == STUB_CALLS_CHANNEL and (problem := stub_calls_problem(effect["match"])):
        raise CorpusError(f"{file_name}: a stub_calls capture {problem}")


def _check_provider_loopback(match: Mapping[str, Any], file_name: str) -> None:
    """A ``provider_loopback`` effect lists the loopback fakes whose requests it captures. Its
    optional ``order`` is ``"request"``: the capture is sorted by request content, for a case
    whose requests reach the fakes concurrently."""
    fakes = match.get("fakes")
    named = isinstance(fakes, list) and all(isinstance(fake, str) and fake for fake in fakes)
    if not named or not fakes:
        raise CorpusError(f"{file_name}: a provider_loopback side effect needs a fakes list")
    if "order" in match and match["order"] != "request":
        raise CorpusError(
            f'{file_name}: a provider_loopback side effect\'s order is absent or "request",'
            f" not {match['order']!r}"
        )


def _check_git_delta(match: Mapping[str, Any], file_name: str) -> None:
    """A ``git_delta`` effect lists the repositories it snapshots, each a relative path that
    stays under the run root (``checkout`` names the case checkout). Its optional ``paths`` list
    the repository-relative files whose content hashes each state carries."""
    repos = match.get("repos")
    named = isinstance(repos, list) and all(_is_run_relative(repo) for repo in repos)
    if not named or not repos:
        raise CorpusError(
            f"{file_name}: a git_delta side effect needs a repos list of paths under the run root"
        )
    paths = match.get("paths", [])
    if not isinstance(paths, list) or not all(_is_run_relative(path) for path in paths):
        raise CorpusError(
            f"{file_name}: a git_delta side effect's paths are relative paths in the repository"
        )


def _is_run_relative(path: Any) -> bool:
    if not isinstance(path, str) or not path:
        return False
    parts = PurePosixPath(path).parts
    return not PurePosixPath(path).is_absolute() and ".." not in parts and "\\" not in path


def _check_external_argv(effect: Mapping[str, Any], kind: str, file_name: str) -> None:
    """An ``external_argv`` side effect belongs to a cli case and names at least one tool."""
    if effect["channel"] != "external_argv":
        return
    if kind != "cli":
        raise CorpusError(f"{file_name}: an external_argv side effect is only for kind cli")
    tools = effect["match"].get("tools")
    named = isinstance(tools, list) and all(isinstance(tool, str) and tool for tool in tools)
    if not named or not tools:
        raise CorpusError(f"{file_name}: an external_argv side effect needs a tools list")


def _check_cli_files(effect: Mapping[str, Any], kind: str, file_name: str) -> None:
    """A ``cli_files_write`` side effect belongs to a cli case; its ``match`` names a root in
    CLI_FILES_ROOTS and a non-empty relative glob with no ``..`` segment."""
    if effect["channel"] != "cli_files_write":
        return
    if kind != "cli":
        raise CorpusError(f"{file_name}: a cli_files_write side effect is only for kind cli")
    root = effect["match"].get("root")
    if not isinstance(root, str) or root not in CLI_FILES_ROOTS:
        raise CorpusError(
            f"{file_name}: a cli_files_write side effect needs a root in {sorted(CLI_FILES_ROOTS)}"
        )
    if not _relative_file(effect["match"].get("glob")):
        raise CorpusError(
            f"{file_name}: a cli_files_write side effect needs a relative glob with no .. segment"
        )


def _check_startup(startup: Any, families: Mapping[str, Any], label: str) -> None:
    """Validate the schema 3 startup block: keyed by declared families, with known keys only."""
    if not isinstance(startup, dict):
        raise CorpusError(f"{label}: startup must be an object keyed by family")
    for family, entry in startup.items():
        if family not in families:
            raise CorpusError(
                f"{label}: startup names family {family!r}, which the manifest does not declare"
            )
        _check_startup_entry(entry, family, label)


@functools.cache
def _registry_list_fields() -> dict[str, dict[str, Any]]:
    """The declared fields of each config key the config registry types as a list of objects."""
    contract = json.loads(CONFIG_CONTRACT_PATH.read_text())
    return {
        row["key"]: row["fields"]
        for row in contract["exactKeys"]
        if row.get("type") == "array" and isinstance(row.get("fields"), dict)
    }


def _is_config_value(key: str, value: Any) -> bool:
    """A startup config value: a scalar, a list of strings, or a list on a fielded list key."""
    if isinstance(value, list):
        return key in _registry_list_fields() or all(isinstance(item, str) for item in value)
    return isinstance(value, str | int | float | bool)


def _json_typed(value: Any, declared: Any) -> bool:
    """Whether value has the declared JSON type (or one of a declared list), with no coercion."""
    names = declared if isinstance(declared, list) else [declared]
    checks = {
        "string": isinstance(value, str),
        "boolean": isinstance(value, bool),
        "integer": isinstance(value, int) and not isinstance(value, bool),
        "number": isinstance(value, int | float) and not isinstance(value, bool),
        "array": isinstance(value, list),
        "object": isinstance(value, dict),
        "null": value is None,
    }
    return any(checks.get(name, False) for name in names if isinstance(name, str))


def _check_config_list(key: str, value: Any, where: str) -> None:
    """A list on a fielded list key holds objects with only the declared fields, each typed."""
    fields = _registry_list_fields().get(key)
    if fields is None or not isinstance(value, list):
        return
    for index, item in enumerate(value):
        shaped = (
            isinstance(item, dict)
            and set(item) <= set(fields)
            and all(name in item for name, spec in fields.items() if "default" not in spec)
            and all(_json_typed(item[name], fields[name]["type"]) for name in item)
        )
        if not shaped:
            raise CorpusError(
                f"{where} item {index} must be an object with the fields the config registry "
                "declares"
            )


def _check_startup_entry(entry: Any, family: str, label: str) -> None:
    if not isinstance(entry, dict):
        raise CorpusError(f"{label}: startup {family!r} must be an object")
    unknown = sorted(set(entry) - STARTUP_KEYS)
    if unknown:
        raise CorpusError(f"{label}: startup {family!r} has unknown key {unknown[0]!r}")
    harness = harness_startup_problem(entry)
    if harness is not None:
        raise CorpusError(f"{label}: startup {family!r}: {harness}")
    config = entry.get("config", {})
    if not isinstance(config, dict) or not all(
        isinstance(key, str) and _is_config_value(key, value) for key, value in config.items()
    ):
        raise CorpusError(
            f"{label}: startup {family!r} config maps keys to scalar values or lists of strings"
        )
    for key, value in config.items():
        _check_config_list(key, value, f"{label}: startup {family!r} config {key!r}")
    secrets = entry.get("secrets", [])
    if not isinstance(secrets, list):
        raise CorpusError(f"{label}: startup {family!r} secrets must be a list of names")
    for name in secrets:
        if not isinstance(name, str) or not _SECRET_NAME.fullmatch(name):
            raise CorpusError(
                f"{label}: startup secret name {name!r} is not a lowercase identifier"
            )
    channels = entry.get("channels", [])
    if not isinstance(channels, list):
        raise CorpusError(f"{label}: startup {family!r} channels must be a list")
    for row in channels:
        _check_startup_channel(row, set(secrets), label)
    _check_startup_definitions(entry.get("definitions", {}), family, label)
    if not isinstance(entry.get("break_glass", True), bool):
        raise CorpusError(f"{label}: startup {family!r} break_glass must be true or false")
    if "keep_cors_origins" in entry and entry["keep_cors_origins"] is not True:
        raise CorpusError(f"{label}: startup {family!r} keep_cors_origins, when present, is true")
    if "synthetic_only" in entry and entry["synthetic_only"] is not True:
        raise CorpusError(f"{label}: startup {family!r} synthetic_only must be true when present")
    _check_startup_mcp_servers(entry.get("mcp_servers", []), family, label)
    _check_startup_git_histories(entry.get("git_histories", {}), family, label)
    sql = entry.get("sql", [])
    if not isinstance(sql, list) or not all(_relative_file(name, ".sql") for name in sql):
        raise CorpusError(
            f"{label}: startup {family!r} sql must list relative .sql seed file names"
        )
    files = entry.get("files_home_files")
    if "files_home_files" in entry and (
        not isinstance(files, dict)
        or not files
        or not all(_relative_file(name) and isinstance(text, str) for name, text in files.items())
    ):
        raise CorpusError(
            f"{label}: startup {family!r} files_home_files maps relative paths to text"
        )


def _relative_file(name: Any, suffix: str = "") -> bool:
    """A non-empty relative path that stays below its base directory."""
    if not isinstance(name, str) or not name or not name.endswith(suffix):
        return False
    path = PurePosixPath(name)
    return not path.is_absolute() and ".." not in path.parts and "\\" not in name


def _git_commit_shaped(commit: Any) -> bool:
    """One history commit: exactly a branch, a message and relative file paths mapped to text."""
    if not isinstance(commit, dict) or set(commit) != GIT_COMMIT_KEYS:
        return False
    named = all(isinstance(commit[key], str) and commit[key] for key in ("branch", "message"))
    files = commit["files"]
    return (
        named
        and isinstance(files, dict)
        and all(_relative_file(path) and isinstance(text, str) for path, text in files.items())
    )


def _check_startup_mcp_servers(servers: Any, family: str, label: str) -> None:
    """Startup MCP servers: named rows with a transport and only the listed keys."""
    if not isinstance(servers, list):
        raise CorpusError(f"{label}: startup {family!r} mcp_servers must be a list")
    for row in servers:
        if not isinstance(row, dict) or not set(row) <= STARTUP_MCP_KEYS:
            raise CorpusError(
                f"{label}: startup {family!r} mcp_servers rows take only {sorted(STARTUP_MCP_KEYS)}"
            )
        named = all(isinstance(row.get(key), str) and row[key] for key in ("name", "transport"))
        args = row.get("args", [])
        typed = (
            isinstance(row.get("command", ""), str)
            and isinstance(args, list)
            and all(isinstance(arg, str) for arg in args)
            and isinstance(row.get("enabled", True), bool)
            and isinstance(row.get("description", ""), str)
            and isinstance(row.get("connect_timeout", 0), int | float)
        )
        if not (named and typed):
            raise CorpusError(
                f"{label}: startup {family!r} mcp_servers rows need a name, a transport "
                "and typed values"
            )


def _check_startup_git_histories(histories: Any, family: str, label: str) -> None:
    """Startup git histories: named commit lists with the SHAs each history must produce.

    A history with no commits and no SHAs is an unborn repository: initialized, with no commit.
    """
    if not isinstance(histories, dict):
        raise CorpusError(f"{label}: startup {family!r} git_histories must be an object")
    for name, history in histories.items():
        where = f"{label}: startup {family!r} git_histories {name!r}"
        if not isinstance(history, dict) or set(history) != GIT_HISTORY_KEYS:
            raise CorpusError(f"{where} needs exactly {sorted(GIT_HISTORY_KEYS)}")
        commits, shas = history["commits"], history["expected_shas"]
        if commits == [] and shas == []:
            continue
        if not isinstance(commits, list) or not commits:
            raise CorpusError(f"{where} needs a non-empty commits list")
        if not all(_git_commit_shaped(commit) for commit in commits):
            raise CorpusError(
                f"{where} commits need a branch, a message and relative files mapped to text"
            )
        if (
            not isinstance(shas, list)
            or not shas
            or not all(isinstance(sha, str) and _SHA_TEXT.fullmatch(sha) for sha in shas)
        ):
            raise CorpusError(f"{where} expected_shas must list 40-hex commit SHAs")


def _check_startup_definitions(definitions: Any, family: str, label: str) -> None:
    """A startup's definitions: known kinds, each item a named object with an object body."""
    if not isinstance(definitions, dict):
        raise CorpusError(f"{label}: startup {family!r} definitions must be an object")
    for kind, items in definitions.items():
        if kind not in DEFINITION_KINDS:
            raise CorpusError(f"{label}: startup {family!r} has unknown definition kind {kind!r}")
        if not isinstance(items, list):
            raise CorpusError(f"{label}: startup {family!r} {kind} must be a list")
        for item in items:
            if not (
                isinstance(item, dict)
                and isinstance(item.get("name"), str)
                and item["name"]
                and isinstance(item.get("definition"), dict)
            ):
                raise CorpusError(
                    f"{label}: startup {family!r} {kind} items need a name and a definition object"
                )


def _check_startup_channel(row: Any, declared: set[str], label: str) -> None:
    """One startup channel row: its exact keys, a UUID id and only declared secret references."""
    if not isinstance(row, dict) or set(row) != STARTUP_CHANNEL_KEYS:
        raise CorpusError(
            f"{label}: a startup channel needs exactly the keys {sorted(STARTUP_CHANNEL_KEYS)}"
        )
    if not isinstance(row["id"], str) or not _UUID_TEXT.fullmatch(row["id"]):
        raise CorpusError(f"{label}: startup channel id {row['id']!r} is not a UUID")
    for key in ("channel_type", "name"):
        if not isinstance(row[key], str) or not row[key]:
            raise CorpusError(f"{label}: startup channel {key} must be a non-empty string")
    if not isinstance(row["enabled"], bool):
        raise CorpusError(f"{label}: startup channel enabled must be true or false")
    if not isinstance(row["config"], dict):
        raise CorpusError(f"{label}: startup channel config must be an object")
    for key, value in row["config"].items():
        if isinstance(value, str) and value.startswith(SECRET_REFERENCE):
            name = value.removeprefix(SECRET_REFERENCE)
            if name not in declared:
                raise CorpusError(
                    f"{label}: startup channel config {key!r} refers to undeclared secret {name!r}"
                )
