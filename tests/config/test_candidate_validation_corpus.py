"""Python's complete-candidate answers, recorded for gruntime's ``validation::candidate``.

``crates/gruntime/tests/fixtures/candidate_validation_corpus.json`` holds:

- ``candidates``: ``ConfigRepository.runtime_candidate`` over flat values and secret
  bindings, with pydantic errors in ``ConfigMutations._validation_detail`` form;
- ``floorRows``: candidates at and one below the default and provider context-limit floors;
- ``laxOnly``: values only Python accepts here, with what strict validation answers in
  ``strict``;
- ``mutations``: ``ConfigMutations._validate_candidate`` over a stored snapshot;
- ``buildRoots``: the same for the agent build root, where ``@root@`` is a folder that
  holds ``dir``, ``file`` and ``link`` (a symlink to ``dir``), and ``@home@`` is the
  account's home;
- ``secretNames``: ``config_key_to_secret_name``.

Running this file regenerates it from the product code with no edit.
"""

from __future__ import annotations

import json
from collections.abc import Mapping
from dataclasses import dataclass, field, replace
from pathlib import Path
from tempfile import TemporaryDirectory
from types import MappingProxyType
from typing import cast
from unittest.mock import patch as mock_patch

import pytest
from pydantic import ValidationError

from gobby.config.agent_build import AGENT_BUILD_ROOT_KEY
from gobby.config.app import DaemonConfig
from gobby.llm.sdk_utils import minimum_additional_context_limit
from gobby.storage.config_mutations import (
    ConfigMutations,
    ConfigPatch,
    ConfigValidationError,
    SecretUpdate,
    config_key_to_secret_name,
)
from gobby.storage.config_repository import (
    ConfigReadSnapshot,
    ConfigRepositoryError,
    SecretBinding,
)
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.secret_names import normalize_secret_name
from gobby.storage.secrets import SecretStore
from gobby.utils.local_token import account_home

REPOSITORY_ROOT = Path(__file__).resolve().parents[2]
CORPUS_PATH = (
    REPOSITORY_ROOT
    / "crates"
    / "gruntime"
    / "tests"
    / "fixtures"
    / "candidate_validation_corpus.json"
)
VALUE_PREFIX = "Invalid value for configuration key "
CANDIDATE_PREFIX = "Complete configuration candidate is invalid: "

PASSWORD = "databases.falkordb.password"
QDRANT_KEY = "databases.qdrant.api_key"
ENDPOINT = "ai.generation.endpoints.mine"
AUDIO = "voice.openai_compatible_audio"
WARN = "context_handoff.warn_tokens"
BLOCK = "context_handoff.block_tokens"
HEALTH = "daemon_health_check_interval"
SWITCH_RUN = "ai.embeddings.switch_run"


class FakeSecretStore:
    """``SecretStore.get`` over a dict of normalized names."""

    def __init__(self, secrets: Mapping[str, str]) -> None:
        self._secrets = secrets

    def get(self, name: str, *, project_id: str | None = None) -> str | None:
        assert project_id is None
        return self._secrets.get(normalize_secret_name(name))


def _mutations(secrets: Mapping[str, str] = MappingProxyType({})) -> ConfigMutations:
    # `_validate_candidate` and `runtime_candidate` never touch the database.
    return ConfigMutations(
        cast(HubDatabase, object()),
        secret_store=cast(SecretStore, FakeSecretStore(secrets)),
    )


Bindings = dict[str, tuple[str, str | None]]


@dataclass(frozen=True)
class CandidateCase:
    """One ``runtime_candidate`` call; ``scope`` names the dumped fields to record."""

    name: str
    values: dict[str, object]
    bindings: Bindings = field(default_factory=dict)
    scope: tuple[str, ...] = ()


@dataclass(frozen=True)
class MutationCase:
    """One ``_validate_candidate`` call. At most one ``unset`` key may fail: Python walks
    them in set order."""

    name: str
    values: dict[str, object] = field(default_factory=dict)
    unset: tuple[str, ...] = ()
    secrets: dict[str, SecretUpdate] = field(default_factory=dict)
    overrides: dict[str, object] = field(default_factory=dict)
    bindings: Bindings = field(default_factory=dict)
    stored_secrets: dict[str, str] = field(default_factory=dict)
    allow_internal: bool = False


TREES: tuple[CandidateCase, ...] = (
    CandidateCase("empty", {}, scope=("ui",)),
    CandidateCase("exact-key", {HEALTH: 20}, scope=(HEALTH,)),
    CandidateCase(
        "aliased-section",
        {"gobby-tasks.expansion.enabled": False, "gobby-tasks.show_result_on_create": True},
        scope=("gobby_tasks",),
    ),
    CandidateCase(
        "pattern-placeholders-decode",
        {
            "context_window_overrides.a%2Fb%2Ec": 1000,
            f"{ENDPOINT}.api_base": "https://example.com/v1",
            f"{ENDPOINT}.model": "m",
        },
        scope=("context_window_overrides", "ai"),
    ),
    CandidateCase(
        "sourceless-keys-are-skipped",
        {"rules.enforcement_enabled": "not a boolean", HEALTH: 20},
        scope=(HEALTH,),
    ),
    CandidateCase(
        "profile-defaults-reach-omitted-features",
        {"ai.generation.profile_defaults.feature_low": ["claude/haiku"]},
        scope=("session_summary", "chat"),
    ),
    CandidateCase(
        "workflow-timeout-zero-feeds-the-ladder", {"workflow.timeout": 0}, scope=("workflow",)
    ),
    CandidateCase(
        "binding-plaintext-replaces-the-reference",
        {PASSWORD: "$secret:falkordb_password"},
        {PASSWORD: ("$secret:falkordb_password", "plain-value")},
        scope=("databases",),
    ),
    CandidateCase("null-reference-needs-no-binding", {QDRANT_KEY: None}, scope=("databases",)),
    # Model validators read the assembled tree.
    CandidateCase("threshold-order", {WARN: 500_000, BLOCK: 100_000}),
    CandidateCase("hook-ladder", {"workflow.timeout": 5}),
    CandidateCase(
        "funnel-port-conflict",
        {
            "mcp_exposure.mode": "funnel",
            "mcp_exposure.port": 8443,
            "ui_exposure.mode": "tailnet",
            "ui_exposure.port": 8443,
        },
    ),
    CandidateCase("endpoint-without-model", {f"{ENDPOINT}.api_base": "https://example.com"}),
    CandidateCase("removed-local-selector", {"chat.candidates": [{"candidate": "local:x/y"}]}),
    CandidateCase(
        "binding-plaintext-refused", {PASSWORD: "$secret:p"}, {PASSWORD: ("$secret:p", "a b")}
    ),
    # Field order decides the first error, not the order of the values.
    CandidateCase(
        "field-errors-in-model-order",
        {"ui.mode": "x", "metrics.list_limit": -1, "cron.max_concurrent_jobs": 0, HEALTH: 0.5},
    ),
    CandidateCase(
        "section-errors-hide-the-root-validators",
        {"workflow.timeout": 5, HEALTH: 0.5},
    ),
    CandidateCase(
        "field-errors-hide-the-section-validator",
        {WARN: 500_000, BLOCK: 100_000, "context_handoff.small_window_warn_ratio": 9.0},
    ),
    CandidateCase(
        "ladder-comes-after-the-port-check",
        {
            "workflow.timeout": 5,
            "mcp_exposure.mode": "funnel",
            "mcp_exposure.port": 443,
            "ui_exposure.mode": "tailnet",
            "ui_exposure.port": 443,
        },
    ),
)

# Refused while the tree is assembled, before any validation.
UNASSEMBLED: tuple[CandidateCase, ...] = (
    CandidateCase("unknown-key", {"no.such.key": 1}),
    CandidateCase("missing-binding", {PASSWORD: "$secret:falkordb_password"}),
    CandidateCase("empty-reference", {PASSWORD: "$secret:"}),
    CandidateCase(
        "changed-binding",
        {PASSWORD: "$secret:falkordb_password"},
        {PASSWORD: ("$secret:other", "plain-value")},
    ),
)

CANDIDATES = (*TREES, *UNASSEMBLED)


def _context_limit_floor_cases() -> tuple[CandidateCase, ...]:
    minimum = minimum_additional_context_limit()
    keys = {
        "default": "hooks.additional_context_limit",
        **{
            provider: f"hooks.additional_context_limits.{provider}"
            for provider in ("claude", "grok", "codex", "droid", "agy")
        },
    }
    return tuple(
        CandidateCase(f"context-limit-floor-{provider}-{boundary}", {key: value}, scope=("hooks",))
        for provider, key in keys.items()
        for boundary, value in (("minimum", minimum), ("below-minimum", minimum - 1))
    )


FLOOR_CASES = _context_limit_floor_cases()


# D18 known-bad rows: Python converts these when it checks a whole config, and native refuses
# them. ``_validate_value`` is strict, so no Python write stores one.
LAX_ONLY: tuple[CandidateCase, ...] = (
    CandidateCase("text-for-a-number", {HEALTH: "20"}, scope=(HEALTH,)),
    CandidateCase("number-for-an-integer", {"metrics.list_limit": 5.0}, scope=("metrics",)),
    CandidateCase(
        "text-for-a-boolean",
        {"gobby-tasks.show_result_on_create": "true"},
        scope=("gobby_tasks",),
    ),
)

MUTATIONS: tuple[MutationCase, ...] = (
    MutationCase("no-change"),
    MutationCase("value", values={HEALTH: 20, "ui.mode": "dev"}),
    MutationCase("value-is-normalized", values={"chat.candidates": ["claude/claude-sonnet-5"]}),
    MutationCase("unset-drops-the-override", unset=(BLOCK,), overrides={BLOCK: 1, WARN: 2}),
    MutationCase("unset-without-an-override", unset=(HEALTH,)),
    MutationCase(
        "unset-drops-the-binding",
        unset=(PASSWORD,),
        overrides={PASSWORD: "$secret:falkordb_password"},
        bindings={PASSWORD: ("$secret:falkordb_password", "plain-value")},
    ),
    # Authorization.
    MutationCase("restricted-value", values={SWITCH_RUN: {}}),
    MutationCase("restricted-unset", unset=(SWITCH_RUN,)),
    MutationCase("managed-value", values={"ai.embeddings.dim": 768}),
    MutationCase("managed-unset", unset=("ai.embeddings.dim",)),
    MutationCase("managed-value-internal", values={"ai.embeddings.dim": 768}, allow_internal=True),
    MutationCase(
        "authorization-comes-before-the-value", values={"ai.embeddings.dim": "not a number"}
    ),
    # Unknown keys.
    MutationCase("unknown-value", values={"no.such.key": 1}),
    MutationCase("unknown-unset", unset=("no.such.key",)),
    MutationCase("unknown-secret", secrets={"no.such.key": SecretUpdate("plain-value")}),
    # Per-key refusals stop at the first value in request order.
    MutationCase("invalid-values-in-request-order", values={"ui.mode": 1, HEALTH: "y"}),
    MutationCase("unset-is-checked-before-values", values={"ui.mode": 1}, unset=("no.key",)),
    # Reference values.
    MutationCase("plaintext-reference", values={PASSWORD: "plain-value"}),
    MutationCase("null-reference", values={QDRANT_KEY: None}),
    MutationCase("empty-reference", values={PASSWORD: "$secret:"}),
    MutationCase("unresolved-reference", values={PASSWORD: "$secret:missing"}),
    MutationCase(
        "reference-name-is-normalized",
        values={PASSWORD: "$secret: Mine "},
        stored_secrets={"mine": "plain-value"},
    ),
    MutationCase(
        "unchanged-reference-keeps-its-binding",
        values={PASSWORD: "$secret:mine"},
        overrides={PASSWORD: "$secret:mine"},
        bindings={PASSWORD: ("$secret:mine", "plain-value")},
    ),
    MutationCase(
        "changed-reference-is-read",
        values={PASSWORD: "$secret:other"},
        overrides={PASSWORD: "$secret:mine"},
        bindings={PASSWORD: ("$secret:mine", "plain-value")},
        stored_secrets={"other": "a b"},
    ),
    # Structured references.
    MutationCase(
        "structured-reference",
        values={
            AUDIO: [
                {
                    "provider": "p",
                    "url": "https://example.com",
                    "model": "m",
                    "api_key": "$secret:k",
                }
            ]
        },
    ),
    MutationCase(
        "structured-plaintext",
        values={
            AUDIO: [
                {"provider": "p", "url": "https://example.com", "model": "m", "api_key": "plain"}
            ]
        },
    ),
    # Secret updates.
    MutationCase("secret", secrets={PASSWORD: SecretUpdate("plain-value")}),
    MutationCase("named-secret", secrets={PASSWORD: SecretUpdate("plain-value", name="mine")}),
    MutationCase(
        "field-secret",
        secrets={f"{ENDPOINT}.api_key": SecretUpdate("plain-value")},
        values={f"{ENDPOINT}.api_base": "https://example.com", f"{ENDPOINT}.model": "m"},
    ),
    MutationCase("not-a-secret", secrets={HEALTH: SecretUpdate("plain-value")}),
    MutationCase("restricted-secret", secrets={SWITCH_RUN: SecretUpdate("plain-value")}),
    # A refused secret is never described.
    MutationCase("invalid-secret", secrets={PASSWORD: SecretUpdate("a b")}),
    MutationCase(
        "invalid-secret-among-changes",
        values={"ui.mode": "dev"},
        secrets={PASSWORD: SecretUpdate("a b")},
    ),
    # The error key: the first error's registry key, else the only changed key.
    MutationCase(
        "section-error-with-one-change", values={WARN: 500_000}, overrides={BLOCK: 100_000}
    ),
    MutationCase("section-error-with-two-changes", values={WARN: 500_000, BLOCK: 100_000}),
    MutationCase("root-error-with-one-change", values={"workflow.timeout": 5}),
    MutationCase(
        "stored-value-error-names-the-stored-key",
        values={"ui.mode": "dev"},
        overrides={HEALTH: 0.5},
    ),
    MutationCase(
        "aliased-error-has-no-registry-key",
        values={"ui.mode": "dev", HEALTH: 20},
        overrides={"gobby-tasks.expansion.candidates": [{"candidate": "local:x/y"}]},
    ),
    # Failures the write route answers as internal.
    MutationCase("residual-stored-key", values={"ui.mode": "dev"}, overrides={"no.such.key": 1}),
    MutationCase(
        "stored-reference-without-a-binding",
        values={"ui.mode": "dev"},
        overrides={PASSWORD: "$secret:mine"},
    ),
)

BUILD_ROOTS: tuple[MutationCase, ...] = (
    MutationCase("empty", values={AGENT_BUILD_ROOT_KEY: ""}),
    MutationCase("directory", values={AGENT_BUILD_ROOT_KEY: "@root@/dir"}),
    MutationCase("stored-as-written", values={AGENT_BUILD_ROOT_KEY: "@root@/dir/"}),
    MutationCase("relative", values={AGENT_BUILD_ROOT_KEY: "relative/builds"}),
    MutationCase("symlink", values={AGENT_BUILD_ROOT_KEY: "@root@/link"}),
    MutationCase("missing", values={AGENT_BUILD_ROOT_KEY: "@root@/missing"}),
    MutationCase("file", values={AGENT_BUILD_ROOT_KEY: "@root@/file"}),
    MutationCase("filesystem-root", values={AGENT_BUILD_ROOT_KEY: "/"}),
    MutationCase("home", values={AGENT_BUILD_ROOT_KEY: "@home@"}),
    MutationCase("wrong-type", values={AGENT_BUILD_ROOT_KEY: 1}),
    MutationCase("refused-before-a-later-value", values={AGENT_BUILD_ROOT_KEY: "/", HEALTH: "y"}),
    MutationCase("refused-after-an-earlier-value", values={HEALTH: "y", AGENT_BUILD_ROOT_KEY: "/"}),
    MutationCase(
        "stored-root-is-not-checked-again",
        values={HEALTH: 20},
        overrides={AGENT_BUILD_ROOT_KEY: "relative/builds"},
    ),
)

SECRET_NAME_KEYS = (
    PASSWORD,
    "ai.embeddings.api_key",
    QDRANT_KEY,
    f"{ENDPOINT}.api_key",
    "ai.generation.endpoints.A%2Fb%20%C3%A9.api_key",
    f"ai.generation.endpoints.{'long-name-' * 25}.api_key",
    "İ._x_",
)


def _bindings(bindings: Bindings) -> dict[str, SecretBinding]:
    return {key: SecretBinding(*binding) for key, binding in bindings.items()}


def _assembled(case: CandidateCase) -> dict[str, object]:
    """The tree ``runtime_candidate`` hands to ``DaemonConfig.model_validate``."""
    with mock_patch("gobby.storage.config_repository.DaemonConfig") as model:
        _mutations().repository.runtime_candidate(case.values, _bindings(case.bindings))
    return cast(dict[str, object], model.model_validate.call_args.args[0])


def _dump(config: DaemonConfig, scope: tuple[str, ...]) -> str:
    dump = config.model_dump(mode="json")
    return json.dumps({name: dump[name] for name in scope})


def _candidate_answer(case: CandidateCase) -> dict[str, object]:
    answer: dict[str, object] = {
        "name": case.name,
        "values": json.dumps(case.values),
        "bindings": case.bindings,
    }
    try:
        config = _mutations().repository.runtime_candidate(case.values, _bindings(case.bindings))
    except ValidationError as exc:
        return {**answer, "invalid": ConfigMutations._validation_detail(exc)}
    except ConfigRepositoryError as exc:
        return {**answer, "integrity": str(exc)}
    return {**answer, "scope": list(case.scope), "stored": _dump(config, case.scope)}


def _strict_answer(case: CandidateCase) -> dict[str, object]:
    """The answer strict JSON validation gives for the same assembled tree."""
    text = json.dumps(_assembled(case))
    try:
        config = DaemonConfig.model_validate_json(text, strict=True)
    except ValidationError as exc:
        return {"invalid": ConfigMutations._validation_detail(exc)}
    return {"scope": list(case.scope), "stored": _dump(config, case.scope)}


def _snapshot(case: MutationCase) -> ConfigReadSnapshot:
    return ConfigReadSnapshot(
        revision=1,
        values=MappingProxyType({}),
        overrides=MappingProxyType(case.overrides),
        row_revisions=MappingProxyType({}),
        secret_bindings=MappingProxyType(_bindings(case.bindings)),
    )


def _native_message(exc: ConfigValidationError) -> str:
    """Python's message with a pydantic cause in ``_validation_detail`` form."""
    message = str(exc)
    cause = exc.__cause__
    if isinstance(cause, ValidationError) and message.startswith(VALUE_PREFIX):
        return f"{VALUE_PREFIX}{exc.key!r}: {ConfigMutations._validation_detail(cause)}"
    return message


def _mutation_answer(case: MutationCase) -> dict[str, object]:
    answer: dict[str, object] = {
        "name": case.name,
        "overrides": json.dumps(dict(sorted(case.overrides.items()))),
        "bindings": case.bindings,
        "storedSecrets": case.stored_secrets,
        "values": json.dumps(case.values),
        "unset": sorted(case.unset),
        "secrets": [
            {"key": key, "plaintext": update.plaintext, "name": update.name}
            for key, update in case.secrets.items()
        ],
        "allowInternal": case.allow_internal,
    }
    patch = ConfigPatch(values=case.values, unset=frozenset(case.unset), secrets=case.secrets)
    try:
        values, references = _mutations(case.stored_secrets)._validate_candidate(
            patch, _snapshot(case), allow_internal=case.allow_internal
        )
    except ConfigValidationError as exc:
        return {**answer, "invalid": _native_message(exc), "key": exc.key}
    except ConfigRepositoryError as exc:
        return {**answer, "integrity": str(exc)}
    return {**answer, "accepted": json.dumps(values), "references": references}


def _swapped(value: object, swaps: Mapping[str, str]) -> object:
    if isinstance(value, str):
        for old, new in swaps.items():
            value = value.replace(old, new)
    return value


def _build_root_answers() -> list[object]:
    """The answers over a real folder, with its path and the home named by placeholder."""
    with TemporaryDirectory() as folder:
        # JSON escapes every special character in this name, so a swap in JSON text misses it.
        root = Path(folder).resolve() / 'a"\\é'
        (root / "dir").mkdir(parents=True)
        (root / "file").touch()
        (root / "link").symlink_to(root / "dir")
        paths = {"@root@": str(root), "@home@": str(account_home())}
        placeholders = {path: placeholder for placeholder, path in paths.items()}
        answers: list[object] = []
        for case in BUILD_ROOTS:
            values = {key: _swapped(value, paths) for key, value in case.values.items()}
            answer = _mutation_answer(replace(case, values=values))
            answer["values"] = json.dumps(case.values)
            if "accepted" in answer:
                accepted = json.loads(cast(str, answer["accepted"]))
                answer["accepted"] = json.dumps(
                    {key: _swapped(value, placeholders) for key, value in accepted.items()}
                )
            else:
                answer["invalid"] = _swapped(answer["invalid"], placeholders)
            answers.append(answer)
        return answers


def build_corpus() -> dict[str, list[object]]:
    return {
        "candidates": [_candidate_answer(case) for case in CANDIDATES],
        "floorRows": [_candidate_answer(case) for case in FLOOR_CASES],
        "laxOnly": [
            {**_candidate_answer(case), "strict": _strict_answer(case).get("invalid")}
            for case in LAX_ONLY
        ],
        "mutations": [_mutation_answer(case) for case in MUTATIONS],
        "buildRoots": _build_root_answers(),
        "secretNames": [[key, config_key_to_secret_name(key)] for key in SECRET_NAME_KEYS],
    }


def render_corpus(corpus: dict[str, list[object]]) -> bytes:
    """One compact case per line keeps the diffs line-scoped."""
    blocks = []
    for section, cases in corpus.items():
        lines = ",\n".join(json.dumps(case, ensure_ascii=False) for case in cases)
        blocks.append(f'"{section}": [\n{lines}\n]')
    return ("{\n" + ",\n".join(blocks) + "\n}\n").encode()


def test_checked_in_corpus_matches_python() -> None:
    assert CORPUS_PATH.read_bytes() == render_corpus(build_corpus())


@pytest.mark.parametrize("case", (*TREES, *FLOOR_CASES), ids=lambda case: case.name)
def test_lax_and_strict_validation_agree(case: CandidateCase) -> None:
    answer = _candidate_answer(case)
    strict = _strict_answer(case)
    assert {name: answer[name] for name in strict} == strict


@pytest.mark.parametrize("case", LAX_ONLY, ids=lambda case: case.name)
def test_only_lax_validation_accepts_known_bad_values(case: CandidateCase) -> None:
    assert "stored" in _candidate_answer(case)
    assert "invalid" in _strict_answer(case)
    for key, value in case.values.items():
        with pytest.raises(ConfigValidationError):
            ConfigMutations._validate_value(_mutations()._resolve(key), key, value)


def test_corpus_covers_every_outcome() -> None:
    corpus = cast(dict[str, list[dict[str, object]]], build_corpus())
    for section, accepted in (("candidates", "stored"), ("mutations", "accepted")):
        cases = corpus[section]
        names = [case["name"] for case in cases]
        assert len(names) == len(set(names))
        for outcome in (accepted, "invalid", "integrity"):
            assert any(outcome in case for case in cases), (section, outcome)
    messages = {str(case.get("invalid")) for case in corpus["mutations"]}
    for text in (
        "Unknown configuration key: ",
        " is restricted",
        " requires managed activation",
        " requires a secret update or reference",
        " is empty",
        " cannot be resolved",
        " is not a secret",
        "plaintext values cannot be persisted",
        "Secret configuration value is invalid",
        VALUE_PREFIX,
        CANDIDATE_PREFIX,
    ):
        assert any(text in message for message in messages), text
    root_messages = {str(case.get("invalid")) for case in corpus["buildRoots"]}
    for text in (
        "must be absolute: relative/builds",
        "with no symlink components: @root@/link",
        "does not exist or is not a directory: @root@/missing",
        "does not exist or is not a directory: @root@/file",
        "is too broad: /",
        "is too broad: @home@",
    ):
        assert any(message.endswith(text) for message in root_messages), text


def test_refused_secrets_stay_out_of_every_message() -> None:
    corpus = cast(dict[str, list[dict[str, object]]], build_corpus())
    refused = [case for case in corpus["mutations"] if case.get("key") == PASSWORD]
    assert refused
    assert not any("a b" in str(case.get("invalid")) for case in refused)


def main() -> None:
    CORPUS_PATH.write_bytes(render_corpus(build_corpus()))


if __name__ == "__main__":
    main()
