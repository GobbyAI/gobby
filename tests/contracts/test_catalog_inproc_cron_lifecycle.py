"""The catalog_cron lifecycle cases: admission, dispatch and run upkeep with dispatch effects.

``catalog/catalog_cron/lifecycle.json`` holds in-process cases that drive the cron scheduler and
executor on the isolated test hub, with doubles at the dispatch boundary and the clock fixed in
process where an answer depends on time. Each case's ``expect.result`` is ``{"outcome":
<answer>, "effects": [{"op": <name>, ...}, ...]}``: the effects are the dispatch boundary calls
in order, each with the JSON-safe arguments its double saw. The op names are:

- ``readiness``: the spawn readiness check; ``resolve_agent``: the named definition lookup;
- ``register_session``: the cron session registered beneath the system session;
- ``spawn_agent``: the agent spawn, with its JSON-safe keyword arguments;
- ``load_pipeline``, ``create_execution``, ``execute_pipeline``, ``update_step_execution``,
  ``update_execution_status`` and ``close_child_session``: the pipeline loader, execution store
  and executor calls;
- ``handler``: the registered handler call;
- ``subprocess``, ``terminate`` and ``kill``: the shell child's spawn and the signals sent to it.

The tables below pin only the effects each code path guarantees; everything else is the
recorded answer. Time-bound cases replay deterministically: the default shell timeout through a
child double whose wait times out at once, races as the set of outcomes, leases and stale
sweeps at a fixed instant.
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.contracts.catalog import corpus
from tests.contracts.catalog.catalog_cron import lifecycle_targets

pytestmark = pytest.mark.unit

FAMILY = "catalog_cron"
LIFECYCLE_FILE = "lifecycle.json"
# pilot_scan's proof-shape rule refuses a case id of exactly this length.
PROOF_ID_LENGTH = 43

ADMISSION_CASES = (
    "lifecycle_run_now_admitted",
    "lifecycle_run_now_already_running",
    "lifecycle_run_now_max_concurrent",
    "lifecycle_run_now_retired_job",
    "lifecycle_run_now_job_missing",
    "lifecycle_scheduled_due_job_claimed",
    "lifecycle_scheduled_stale_claim_refused",
    "lifecycle_scheduled_max_concurrent_cap",
    "lifecycle_scheduled_backoff_one_failure",
    "lifecycle_scheduled_backoff_five_failures",
    "lifecycle_scheduled_backoff_six_failures",
    "lifecycle_scheduled_backoff_elapsed",
    "lifecycle_scheduled_once_disabled",
)
SHELL_CASES = (
    "lifecycle_shell_success_output_whole",
    "lifecycle_shell_nonzero_exit_tail",
    "lifecycle_shell_default_timeout",
    "lifecycle_shell_term_ignoring_child",
    "lifecycle_shell_command_absent",
    "lifecycle_shell_command_not_found",
    "lifecycle_action_type_unknown",
)
AGENT_CASES = (
    "lifecycle_agent_prompt_missing",
    "lifecycle_agent_readiness_blocked",
    "lifecycle_agent_runner_missing",
    "lifecycle_agent_no_git_checkout",
    "lifecycle_agent_no_session_store",
    "lifecycle_agent_session_register_fails",
    "lifecycle_agent_named_definition",
    "lifecycle_agent_provider_precedence",
    "lifecycle_agent_provider_inherit",
    "lifecycle_agent_dispatched",
    "lifecycle_agent_spawn_without_run_id",
    "lifecycle_agent_spawn_fails",
    "lifecycle_agent_overlap_default_skips",
    "lifecycle_agent_overlap_allow",
    "lifecycle_agent_overlap_invalid_policy",
)
PIPELINE_CASES = (
    "lifecycle_pipeline_executor_missing",
    "lifecycle_pipeline_disabled",
    "lifecycle_pipeline_missing",
    "lifecycle_pipeline_executor_per_project",
    "lifecycle_pipeline_system_session_restored",
    "lifecycle_pipeline_background_success",
    "lifecycle_pipeline_background_failure",
    "lifecycle_pipeline_background_cancelled",
    "lifecycle_pipeline_approval_required",
    "lifecycle_pipeline_timeout_closes_child",
    "lifecycle_pipeline_overlap_default_skips",
    "lifecycle_pipeline_overlap_allow",
)
HANDLER_CASES = (
    "lifecycle_handler_success",
    "lifecycle_handler_output_oversized",
    "lifecycle_handler_unregistered",
    "lifecycle_handler_timeout_outlives_budget",
    "lifecycle_handler_timeout_bool",
    "lifecycle_handler_timeout_nan",
    "lifecycle_handler_timeout_inf",
    "lifecycle_handler_timeout_zero",
    "lifecycle_handler_timeout_negative",
)
UPKEEP_CASES = (
    "lifecycle_timeout_envelope_agent_spawn",
    "lifecycle_timeout_envelope_pipeline",
    "lifecycle_timeout_envelope_handler",
    "lifecycle_shutdown_cancels_background",
    "lifecycle_startup_interrupted_run_failed",
    "lifecycle_startup_interrupted_job_requeued",
    "lifecycle_sweep_orphaned_active_run",
    "lifecycle_sweep_stale_running_run",
    "lifecycle_sweep_stale_within_grace_kept",
    "lifecycle_protected_lease_over_time",
    "lifecycle_protected_flag_in_action_config",
    "lifecycle_cleanup_old_runs_thirty_days",
    "lifecycle_race_heartbeat_and_run_now",
    "lifecycle_race_heartbeat_capacity",
)
NAMED_CASES = (
    *ADMISSION_CASES,
    *SHELL_CASES,
    *AGENT_CASES,
    *PIPELINE_CASES,
    *HANDLER_CASES,
    *UPKEEP_CASES,
)

SPAWN_REFUSED = ("register_session", "spawn_agent")
PIPELINE_REFUSED = ("register_session", "create_execution", "execute_pipeline")

# The effects each case's code path must show.
REQUIRED_EFFECTS: dict[str, tuple[str, ...]] = {
    "lifecycle_shell_success_output_whole": ("subprocess",),
    "lifecycle_shell_nonzero_exit_tail": ("subprocess",),
    "lifecycle_shell_default_timeout": ("subprocess", "terminate"),
    "lifecycle_shell_term_ignoring_child": ("subprocess", "terminate"),
    "lifecycle_shell_command_not_found": ("subprocess",),
    "lifecycle_agent_prompt_missing": ("readiness",),
    "lifecycle_agent_readiness_blocked": ("readiness",),
    "lifecycle_agent_runner_missing": ("readiness",),
    "lifecycle_agent_session_register_fails": ("register_session",),
    "lifecycle_agent_named_definition": ("resolve_agent", "register_session", "spawn_agent"),
    "lifecycle_agent_provider_precedence": ("resolve_agent", "spawn_agent"),
    "lifecycle_agent_provider_inherit": ("resolve_agent", "spawn_agent"),
    "lifecycle_agent_dispatched": ("register_session", "spawn_agent"),
    "lifecycle_agent_spawn_without_run_id": ("register_session", "spawn_agent"),
    "lifecycle_agent_spawn_fails": ("register_session", "spawn_agent"),
    "lifecycle_agent_overlap_allow": ("register_session", "spawn_agent"),
    "lifecycle_pipeline_disabled": ("load_pipeline",),
    "lifecycle_pipeline_missing": ("load_pipeline",),
    "lifecycle_pipeline_executor_per_project": (
        "load_pipeline",
        "register_session",
        "create_execution",
    ),
    "lifecycle_pipeline_system_session_restored": ("register_session", "create_execution"),
    "lifecycle_pipeline_background_success": (
        "load_pipeline",
        "register_session",
        "create_execution",
        "execute_pipeline",
    ),
    "lifecycle_pipeline_background_failure": ("execute_pipeline", "close_child_session"),
    "lifecycle_pipeline_background_cancelled": ("execute_pipeline",),
    "lifecycle_pipeline_approval_required": ("execute_pipeline",),
    "lifecycle_pipeline_timeout_closes_child": ("execute_pipeline", "close_child_session"),
    "lifecycle_pipeline_overlap_allow": ("load_pipeline", "register_session", "create_execution"),
    "lifecycle_handler_success": ("handler",),
    "lifecycle_handler_output_oversized": ("handler",),
    "lifecycle_handler_timeout_outlives_budget": ("handler",),
}
# The effects each case's code path must not show.
FORBIDDEN_EFFECTS: dict[str, tuple[str, ...]] = {
    # Python's shell timeout sends TERM only: it neither kills nor waits for the child.
    "lifecycle_shell_default_timeout": ("kill",),
    "lifecycle_shell_term_ignoring_child": ("kill",),
    "lifecycle_shell_command_absent": ("subprocess",),
    "lifecycle_action_type_unknown": (
        "subprocess",
        "spawn_agent",
        "load_pipeline",
        "handler",
    ),
    "lifecycle_agent_prompt_missing": SPAWN_REFUSED,
    "lifecycle_agent_readiness_blocked": SPAWN_REFUSED,
    "lifecycle_agent_runner_missing": SPAWN_REFUSED,
    "lifecycle_agent_no_git_checkout": SPAWN_REFUSED,
    "lifecycle_agent_no_session_store": SPAWN_REFUSED,
    "lifecycle_agent_session_register_fails": ("spawn_agent",),
    # The active-child check runs before the readiness check.
    "lifecycle_agent_overlap_default_skips": ("readiness", *SPAWN_REFUSED),
    "lifecycle_agent_overlap_invalid_policy": ("readiness", *SPAWN_REFUSED),
    "lifecycle_pipeline_executor_missing": ("load_pipeline", *PIPELINE_REFUSED),
    "lifecycle_pipeline_disabled": PIPELINE_REFUSED,
    "lifecycle_pipeline_missing": PIPELINE_REFUSED,
    "lifecycle_pipeline_background_success": ("close_child_session",),
    "lifecycle_pipeline_approval_required": ("close_child_session",),
    "lifecycle_pipeline_overlap_default_skips": ("load_pipeline", *PIPELINE_REFUSED),
    "lifecycle_handler_unregistered": ("handler",),
    "lifecycle_handler_timeout_bool": ("handler",),
    "lifecycle_handler_timeout_nan": ("handler",),
    "lifecycle_handler_timeout_inf": ("handler",),
    "lifecycle_handler_timeout_zero": ("handler",),
    "lifecycle_handler_timeout_negative": ("handler",),
}
EFFECT_CASES = tuple(
    name for name in NAMED_CASES if name in {*REQUIRED_EFFECTS, *FORBIDDEN_EFFECTS}
)
REGISTER_CASES = tuple(
    name for name in NAMED_CASES if "register_session" in REQUIRED_EFFECTS.get(name, ())
)
# What every cron session registration carries, whichever action registers it.
REGISTER_FIELDS = {"source": "cron", "machine_id": None, "agent_depth": 0}
NAMED_DEFINITION_CASE = "lifecycle_agent_named_definition"
DEFINITION_VARIABLES = ("_agent_type", "_agent_rules")


def _lifecycle_cases() -> dict[str, dict[str, Any]]:
    """The recorded lifecycle.json cases by id, or none while the file is not recorded."""
    for path, document in corpus.load_family_files(FAMILY):
        if path.name == LIFECYCLE_FILE:
            return {str(case["id"]): case for case in document["cases"]}
    return {}


LIFECYCLE = _lifecycle_cases()


def _effects(case_id: str) -> list[dict[str, Any]]:
    """The recorded effects of ``case_id``, asserting the case and its result shape first."""
    assert case_id in LIFECYCLE, f"{LIFECYCLE_FILE} records no case {case_id}"
    result = LIFECYCLE[case_id].get("expect", {}).get("result")
    assert isinstance(result, dict), f"{case_id} records no result object: {result!r}"
    effects = result.get("effects")
    assert isinstance(effects, list), f"{case_id} records no effects list: {effects!r}"
    return effects


def test_lifecycle_file_has_cases() -> None:
    assert LIFECYCLE, f"{FAMILY} records no case in {LIFECYCLE_FILE}"


def test_lifecycle_file_records_exactly_the_named_cases() -> None:
    proof_shaped = [name for name in NAMED_CASES if len(name) == PROOF_ID_LENGTH]
    assert proof_shaped == [], f"case ids of the refused proof length: {proof_shaped}"
    assert list(LIFECYCLE) == list(NAMED_CASES), (
        f"{LIFECYCLE_FILE} records other cases than the named ones: {list(LIFECYCLE)}"
    )


@pytest.mark.parametrize("case_id", NAMED_CASES)
def test_lifecycle_case_replays(case_id: str, request: pytest.FixtureRequest) -> None:
    assert case_id in LIFECYCLE, f"{LIFECYCLE_FILE} records no case {case_id}"
    case = LIFECYCLE[case_id]
    assert "expect" in case, f"{case_id} carries no recorded expect block"
    db = request.getfixturevalue("temp_db")
    observed = corpus.replay_case(case, targets=lifecycle_targets.lifecycle_targets(db))
    assert observed == case["expect"], f"{case_id} replays differently: {observed}"


@pytest.mark.parametrize("case_id", EFFECT_CASES)
def test_lifecycle_case_dispatch_effects(case_id: str) -> None:
    ops = [effect.get("op") for effect in _effects(case_id)]
    missing = [op for op in REQUIRED_EFFECTS.get(case_id, ()) if op not in ops]
    present = [op for op in FORBIDDEN_EFFECTS.get(case_id, ()) if op in ops]
    assert (missing, present) == ([], []), (
        f"{case_id} lacks effects {missing} and shows forbidden effects {present}: {ops}"
    )


@pytest.mark.parametrize("case_id", REGISTER_CASES)
def test_cron_session_registration_fields(case_id: str) -> None:
    registrations = [e for e in _effects(case_id) if e.get("op") == "register_session"]
    assert registrations, f"{case_id} records no register_session effect"
    for registration in registrations:
        seen = {key: registration.get(key, "<absent>") for key in REGISTER_FIELDS}
        assert seen == REGISTER_FIELDS, f"{case_id} registers its cron session with {seen}"


def test_named_definition_variables_reach_the_spawn() -> None:
    spawns = [e for e in _effects(NAMED_DEFINITION_CASE) if e.get("op") == "spawn_agent"]
    assert len(spawns) == 1, f"{NAMED_DEFINITION_CASE} records spawns {spawns}"
    variables = spawns[0].get("initial_variables")
    assert isinstance(variables, dict), f"the spawn carries initial_variables {variables!r}"
    missing = [key for key in DEFINITION_VARIABLES if key not in variables]
    assert missing == [], f"the spawn's initial_variables lack {missing}: {sorted(variables)}"
