"""Shared case inventory and group lifecycle for the AI replay targets."""

from __future__ import annotations

from collections.abc import Iterator
from pathlib import Path

import pytest

from tests.contracts import pilot_family, pilot_policy, pilot_replay
from tests.contracts.catalog.fakes.stubs import read_stub_calls
from tests.contracts.recorder_v3_isolation import stub_call_log

FAMILY = "catalog_ai"
FAMILIES = (FAMILY,)
CASES = {str(case["name"]): case for case in pilot_family.family_cases(*FAMILIES)}
POLICY = pilot_policy.load_policy()
MANIFEST = pilot_family.manifest()
GROUP_PLAN = pilot_replay.plan_groups(list(CASES.values()), MANIFEST)


def replay_names(first_group: str, stop_before: str | None = None) -> tuple[str, ...]:
    """Select whole groups in their first-appearance order, before the next target's group."""
    keys = tuple(GROUP_PLAN.groups)
    start = keys.index(first_group)
    stop = keys.index(stop_before) if stop_before is not None else len(keys)
    assert start < stop, f"empty replay target between {first_group!r} and {stop_before!r}"
    return tuple(name for key in keys[start:stop] for name in GROUP_PLAN.groups[key])


# Each surface's ledger key and its named behaviour cases.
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
# Admission forms every surface records. ``bootstrap_key`` is the operator bearer, ``session`` an
# agent token whose session header matches its identity, ``session_mismatched`` the same token
# with another session's header, the ``_unbound`` forms a token that names no caller project, and
# ``agent_expired_bound`` and ``agent_expired_unbound`` an expired agent token with and without
# its caller project.
MATRIX = (
    "none",
    "bootstrap_key",
    "cookie",
    "cookie_revoked",
    "browser",
    "invalid_bearer_garbage",
    "session",
    "session_mismatched",
    "session_unbound",
    "agent_run",
    "agent_run_unbound",
    "agent_expired_bound",
    "agent_expired_unbound",
)
# The runtime-grant surfaces also record each grant refusal: no grant header, a forged caller
# identity, a grant minted before the current epoch, and a grant for another capability.
GRANT_SURFACES = ("embeddings", "embeddings_status", "embeddings_doctor")
GRANT_FORMS = ("missing_grant", "forged_identity", "stale_epoch", "insufficient_capability")
# Grant refusals already recorded under tests/contracts/http/, referenced rather than duplicated:
# (surface, grant form) -> (case file stem, method, path, refusal code).
REFERENCED_GRANT_CASES: dict[tuple[str, str], tuple[str, str, str, str]] = {
    ("embeddings", "missing_grant"): (
        "auth_missing_grant",
        "POST",
        "/api/embeddings",
        "missing_grant",
    ),
    ("embeddings", "forged_identity"): (
        "auth_forged_identity",
        "POST",
        "/api/embeddings",
        "forged_identity",
    ),
}
# The generation, chat and status routes record the same admission matrix, an API key caller and
# every grant refusal. Their own behaviour cases are inventoried in ``llm_cases``.
LLM_SURFACES: dict[str, str] = {
    "generate": "HTTP POST /api/llm/generate",
    "chat": "HTTP POST /api/llm/chat/completions",
    "status": "HTTP GET /api/llm/status",
}
LLM_MATRIX = (*MATRIX, "api_key")
# Admission forms the callers family already records on these routes, referenced rather than
# duplicated: (surface, form) -> that case's file stem under tests/contracts/v3/, and the status
# and refusal code it records. A bound session or agent run holds no grant for these routes; an
# unbound agent run is not authenticated at all.
REFERENCED_CALLER_CASES: dict[tuple[str, str], tuple[str, int, str]] = {
    ("generate", "session"): ("callers_post_llm_generate_session_live", 401, "missing_grant"),
    ("generate", "agent_run"): ("callers_post_llm_generate_agent_run_live", 401, "missing_grant"),
    ("generate", "agent_run_unbound"): (
        "callers_post_llm_generate_agent_run_unbound_live",
        401,
        "missing_auth",
    ),
    ("chat", "session"): (
        "callers_post_llm_chat_completions_session_live",
        401,
        "missing_grant",
    ),
    ("chat", "agent_run"): (
        "callers_post_llm_chat_completions_agent_run_live",
        401,
        "missing_grant",
    ),
    ("chat", "agent_run_unbound"): (
        "callers_post_llm_chat_completions_agent_run_unbound_live",
        401,
        "missing_auth",
    ),
    ("status", "session"): ("callers_get_llm_status_session_live_case", 401, "missing_grant"),
    ("status", "agent_run"): ("callers_get_llm_status_agent_run_live", 401, "missing_grant"),
    ("status", "agent_run_unbound"): (
        "callers_get_llm_status_agent_run_unbound_live",
        401,
        "missing_auth",
    ),
}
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
        f"{FAMILY}_{surface}_grant_{form}": SURFACES[surface]
        for surface in GRANT_SURFACES
        for form in GRANT_FORMS
        if (surface, form) not in REFERENCED_GRANT_CASES
    },
    **{
        f"{FAMILY}_{surface}_auth_{form}": key
        for surface, key in LLM_SURFACES.items()
        for form in LLM_MATRIX
        if (surface, form) not in REFERENCED_CALLER_CASES
    },
    **{
        f"{FAMILY}_{surface}_grant_{form}": key
        for surface, key in LLM_SURFACES.items()
        for form in GRANT_FORMS
    },
    # The status route answered for an agent run that presents its own handshake grant.
    f"{FAMILY}_status_grant_for_seat": LLM_SURFACES["status"],
}


# Named cases that cannot be recorded until their harness pair lands, each with its reason. A
# case leaves this mapping in the commit that records it.
DEFERRED: dict[str, str] = {}
# Named cases the daemon recorder cannot express; each is a cannot_record row with an owner in
# tests/contracts/family_policy/catalog_ai.json, and its in-process twin is the evidence.
CANNOT_RECORD: dict[str, str] = {
    f"{FAMILY}_providers_usage_single_flight": "capacity_single_flight",
    f"{FAMILY}_embeddings_ollama_not_found_reload": "embeddings_ollama_not_found_reload",
}
# A case name of exactly 43 characters is refused by the pilot corpus rules, so it is recorded
# with the suffix ``_case`` and nothing else changes.
REFUSED_NAME_LENGTH = 43


def recorded_name(name: str) -> str:
    """The file name a named case is recorded under."""
    return f"{name}_case" if len(name) == REFUSED_NAME_LENGTH else name


RECORDED: dict[str, str] = {
    recorded_name(name): key
    for name, key in EXPECTED.items()
    if name not in DEFERRED and name not in CANNOT_RECORD
}


class CurrentReplayGroup:
    def __init__(self, tmp_path_factory: pytest.TempPathFactory) -> None:
        self.tmp_path_factory = tmp_path_factory
        self.key: str | None = None
        self.replay: pilot_replay.ReplayGroups | None = None

    def for_key(self, key: str) -> pilot_replay.ReplayGroups:
        if self.key != key:
            self.close()
        if self.replay is None:
            self.replay = pilot_replay.ReplayGroups(
                FAMILIES, scratch=self.tmp_path_factory.mktemp("replay")
            )
            self.key = key
        return self.replay

    def close(self) -> None:
        try:
            if self.replay is not None:
                self.replay.close()
        finally:
            self.replay = None
            self.key = None


@pytest.fixture(scope="module", name="groups")
def replay_group(tmp_path_factory: pytest.TempPathFactory) -> Iterator[CurrentReplayGroup]:
    replay = CurrentReplayGroup(tmp_path_factory)
    try:
        yield replay
    finally:
        replay.close()


@pytest.fixture
def fixed_port_groups(tmp_path: Path) -> Iterator[pilot_replay.ReplayGroups]:
    replay = pilot_replay.ReplayGroups(FAMILIES, scratch=tmp_path / "fixed-port")
    try:
        yield replay
    finally:
        replay.close()


def replay_case(name: str, request: pytest.FixtureRequest, groups: CurrentReplayGroup) -> None:
    assert name in CASES, "the catalog_ai family has no recorded case to replay"
    case = CASES[name]
    heads = [tag for tag in case.get("tags", []) if str(tag).startswith("head:")]
    assert len(heads) == 1, f"{name} carries no single recording head to replay against"
    group = case.get("group")
    # Fixed-port fakes share a port, so each of these cases owns a short-lived daemon.
    replay: pilot_replay.ReplayGroups
    if group in ("lms_reload", "lms_recover", "lms_cooldown"):
        groups.close()
        replay = request.getfixturevalue("fixed_port_groups")
    else:
        replay = groups.for_key(pilot_replay.group_key(case, MANIFEST))
    daemon = replay.daemon_for(case)
    stub_log = stub_call_log(daemon.run_home.parent)
    # Snapshot the startup probes before counting recovery attempts from the case and its seed.
    first_case_call = len(read_stub_calls(stub_log)) if group == "lms_cooldown" else 0
    pilot_replay.replay_case(
        case,
        daemon=daemon,
        after_pass_observation=POLICY["after_pass_observation"],
        response_secret_fields=POLICY["RESPONSE_SECRET_FIELDS"],
    )
    if group in ("lms_recover", "lms_cooldown"):
        # In cooldown the seed attempts recovery and the captured request skips it.
        assert read_stub_calls(stub_log)[first_case_call:] == [
            {"name": "lms", "argv": ["server", "status"]},
            {"name": "lms", "argv": ["server", "start"]},
        ]
