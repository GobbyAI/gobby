"""Replay target for the catalog_ai family's embedding, provider and usage HTTP cases.

The named cases cover POST /api/embeddings, the embeddings status and doctor reads, the
provider list, the provider model list and provider usage, each with its admission matrix.
Every case replays on its group's daemon.
"""

from __future__ import annotations

from collections.abc import Iterator

import pytest

from tests.contracts import pilot_family, pilot_policy, pilot_replay

FAMILY = "catalog_ai"
FAMILIES = (FAMILY,)
CASES = {str(case["name"]): case for case in pilot_family.family_cases(*FAMILIES)}
POLICY = pilot_policy.load_policy()
# The one parameter while no case is recorded, so the replay test fails rather than skipping.
NO_CASE = "no_recorded_case"

# Each surface's ledger key and its named behaviour cases (read-ai-providers.md sections 3-4).
SURFACES: dict[str, str] = {
    "embeddings": "HTTP POST /api/embeddings",
    "embeddings_status": "HTTP GET /api/embeddings/status",
    "embeddings_doctor": "HTTP GET /api/embeddings/doctor",
    "providers": "HTTP GET /api/providers",
    "providers_models": "HTTP GET /api/providers/models",
    "providers_usage": "HTTP GET /api/providers/{provider}/usage",
}
BEHAVIOUR: dict[str, tuple[str, ...]] = {
    "embeddings": (
        "string",
        "list_reorder",
        "query_prefix_nomic",
        "default_model",
        "reserved_fields",
        "no_config",
        "capability_unavailable",
        "provider_400",
        "provider_auth_failed",
        "ollama_not_found_reload",
        "lmstudio_no_models_reload",
        "lmstudio_down_recover",
        "lmstudio_down_cooldown",
        "rate_limit_once",
        "count_mismatch",
    ),
    "embeddings_status": ("configured", "unconfigured", "cloud_default"),
    "embeddings_doctor": ("ok", "no_config"),
    "providers": (
        "all_installed",
        "missing_binaries",
        "agy_version_below_gate",
        "health_available",
        "health_error",
        "endpoint_rows",
    ),
    "providers_models": (
        "snapshot",
        "pending_no_snapshot",
        "lmstudio_group",
        "ollama_group",
        "vllm_group",
        "codex_responses",
        "context_precedence",
    ),
    "providers_usage": (
        "agy_fresh",
        "agy_stale",
        "no_reporter_persisted",
        "no_reporter_empty",
        "transient_failure",
        "single_flight",
    ),
}
# Admission forms the recorder's credential kinds express, on every surface.
MATRIX = (
    "none",
    "invalid_bearer_garbage",
    "cookie",
    "cookie_revoked",
    "browser",
    "bootstrap_key",
    "agent_run",
)
# The capability grant reads also record a session that holds no grant. POST /api/embeddings
# already has its missing-grant and forged-identity answers in tests/contracts/http/.
NO_GRANT_SURFACES = ("embeddings_status", "embeddings_doctor")
EXPECTED: dict[str, str] = {
    **{
        f"{FAMILY}_{surface}_{case}": SURFACES[surface]
        for surface, cases in BEHAVIOUR.items()
        for case in cases
    },
    **{
        f"{FAMILY}_{surface}_auth_{form}": SURFACES[surface]
        for surface in SURFACES
        for form in MATRIX
    },
    **{
        f"{FAMILY}_{surface}_auth_session_no_grant": SURFACES[surface]
        for surface in NO_GRANT_SURFACES
    },
}


@pytest.fixture(scope="module")
def groups(tmp_path_factory: pytest.TempPathFactory) -> Iterator[pilot_replay.ReplayGroups]:
    replay = pilot_replay.ReplayGroups(FAMILIES, scratch=tmp_path_factory.mktemp("replay"))
    try:
        yield replay
    finally:
        replay.close()


def test_replay_has_cases() -> None:
    assert CASES, "the catalog_ai family has no recorded case to replay"


def test_family_is_declared() -> None:
    manifest = pilot_family.manifest()
    assert manifest["families"].get(FAMILY) == {"parity": "proxy", "origin": "python"}, (
        "the manifest declares no catalog_ai family"
    )
    assert FAMILY in manifest["startup"], "the manifest has no catalog_ai startup entry"


def test_pin_lists_the_recorded_files() -> None:
    assert CASES, "the catalog_ai family has no recorded case to pin"
    assert pilot_family.pin("catalog_ai", "CATALOG_AI") == tuple(
        pilot_family.case_file_names(list(CASES.values()))
    ), "v3_pins/catalog_ai.py does not pin the recorded catalog_ai case files"


@pytest.mark.parametrize("name", sorted(EXPECTED))
def test_named_case_is_recorded(name: str) -> None:
    assert name in CASES, f"{name} is not recorded"
    assert CASES[name].get("ledger_key") == EXPECTED[name], (
        f"{name} records ledger key {CASES[name].get('ledger_key')!r}, not {EXPECTED[name]!r}"
    )


@pytest.mark.parametrize("name", list(CASES) or [NO_CASE])
def test_replay_case(name: str, request: pytest.FixtureRequest) -> None:
    assert name in CASES, "the catalog_ai family has no recorded case to replay"
    case = CASES[name]
    heads = [tag for tag in case.get("tags", []) if str(tag).startswith("head:")]
    assert len(heads) == 1, f"{name} carries no single recording head to replay against"
    groups: pilot_replay.ReplayGroups = request.getfixturevalue("groups")
    pilot_replay.replay_case(
        case,
        daemon=groups.daemon_for(case),
        after_pass_observation=POLICY["after_pass_observation"],
        response_secret_fields=POLICY["RESPONSE_SECRET_FIELDS"],
    )
