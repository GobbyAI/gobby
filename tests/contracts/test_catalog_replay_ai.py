"""Replay target for the catalog_ai family's embedding, provider and usage HTTP cases.

The named cases cover POST /api/embeddings, the embeddings status and doctor reads, the
provider list, the provider model list and provider usage, each with its admission matrix.
Every case replays on its group's daemon.
"""

from __future__ import annotations

import json
from collections.abc import Iterator
from itertools import groupby
from pathlib import Path

import pytest

from tests.contracts import pilot_family, pilot_policy, pilot_replay
from tests.contracts.catalog.fakes.stubs import read_stub_calls
from tests.contracts.recorder_v3_isolation import stub_call_log

FAMILY = "catalog_ai"
FAMILIES = (FAMILY,)
CASES = {str(case["name"]): case for case in pilot_family.family_cases(*FAMILIES)}
POLICY = pilot_policy.load_policy()
HTTP_CASES = Path(__file__).resolve().parent / "http"
# The one parameter while no case is recorded, so the replay test fails rather than skipping.
NO_CASE = "no_recorded_case"

MANIFEST = pilot_family.manifest()
GROUP_PLAN = pilot_replay.plan_groups(list(CASES.values()), MANIFEST)
REPLAY_NAMES = [name for names in GROUP_PLAN.groups.values() for name in names]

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
}


STALE_EPOCH_REASON = (
    "harness pair 6w/6x: the invalid:stale_epoch credential form (mint a grant, bump the fencing"
    " epoch, present the earlier grant) is not built yet"
)
# Named cases that cannot be recorded until their harness pair lands, each with its reason. A
# case leaves this mapping in the commit that records it.
DEFERRED: dict[str, str] = {
    f"{FAMILY}_embeddings_grant_stale_epoch": STALE_EPOCH_REASON,
    f"{FAMILY}_embeddings_status_grant_stale_epoch": STALE_EPOCH_REASON,
    f"{FAMILY}_embeddings_doctor_grant_stale_epoch": STALE_EPOCH_REASON,
}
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


@pytest.fixture(scope="module")
def groups(tmp_path_factory: pytest.TempPathFactory) -> Iterator[CurrentReplayGroup]:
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


def test_split_names_only_named_cases() -> None:
    unknown = sorted((set(DEFERRED) | set(CANNOT_RECORD)) - set(EXPECTED))
    assert not unknown, f"deferred or cannot-record names that no surface names: {unknown}"
    assert len(RECORDED) == len(EXPECTED) - len(DEFERRED) - len(CANNOT_RECORD), (
        "a recorded name collides after the 43-character rename"
    )


@pytest.mark.parametrize("name", sorted(RECORDED))
def test_named_case_is_recorded(name: str) -> None:
    assert name in CASES, f"{name} is not recorded"
    assert CASES[name].get("ledger_key") == RECORDED[name], (
        f"{name} records ledger key {CASES[name].get('ledger_key')!r}, not {RECORDED[name]!r}"
    )


@pytest.mark.parametrize("name", sorted(DEFERRED))
def test_deferred_case_is_not_recorded(name: str) -> None:
    assert recorded_name(name) not in CASES, f"{name} is recorded, so it leaves DEFERRED"
    assert DEFERRED[name], f"{name} is deferred without a reason"


@pytest.mark.parametrize("name", sorted(CANNOT_RECORD))
def test_cannot_record_case_has_an_owned_row(name: str) -> None:
    assert recorded_name(name) not in CASES, f"{name} is recorded, so it is not cannot_record"
    rows = pilot_policy.load_family_policies()[FAMILY]["cannot_record"]
    owned = [row for row in rows if name in str(row.get("item", ""))]
    assert len(owned) == 1, f"{name} has no single cannot_record row in the family policy"
    assert owned[0].get("owner"), f"{name}'s cannot_record row names no owner"
    assert CANNOT_RECORD[name] in str(owned[0].get("reason", "")), (
        f"{name}'s cannot_record row does not name its in-process twin {CANNOT_RECORD[name]}"
    )


@pytest.mark.parametrize("key", sorted(REFERENCED_GRANT_CASES))
def test_referenced_grant_case_holds(key: tuple[str, str]) -> None:
    stem, method, path, code = REFERENCED_GRANT_CASES[key]
    case_file = HTTP_CASES / f"{stem}.json"
    assert case_file.is_file(), f"{key} references {stem}.json, which is not recorded"
    case = json.loads(case_file.read_text())
    request, response = case["request"], case["response"]
    assert (request["method"], request["path"]) == (method, path), (
        f"{stem}.json does not send {method} {path}"
    )
    assert response["status"] == 401, f"{stem}.json answers {response['status']}, not 401"
    assert response["body"].get("code") == code, f"{stem}.json does not refuse with {code}"


def test_replay_groups_are_contiguous_in_manifest_order() -> None:
    def key(name: str) -> str:
        return pilot_replay.group_key(CASES[name], MANIFEST)

    manifest_groups: dict[str, list[str]] = {}
    for name in CASES:
        manifest_groups.setdefault(key(name), []).append(name)
    assert [(group, list(names)) for group, names in groupby(REPLAY_NAMES, key)] == list(
        manifest_groups.items()
    )


@pytest.mark.parametrize("name", REPLAY_NAMES or [NO_CASE])
def test_replay_case(name: str, request: pytest.FixtureRequest, groups: CurrentReplayGroup) -> None:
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
