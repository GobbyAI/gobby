"""In-process cases of the source-control family: the status outcomes a daemon case cannot drive.

A daemon case has no node double and no clock seam (rulings K2 b and K5), and the isolated
recorder's git cannot be made to fail or time out per case. These cases call the status route's
handlers in process instead, with the git runner or the node command client replaced by the
family's builders, and record the answer plus the ordered calls into those collaborators:

- the local status git failure (a non-zero exit with unrecognized stderr, and git that cannot
  start, both 503) and the git timeout (504);
- a checkout that is not a repository (git's exit 128 with its not-a-repository message), which
  answers a neutral status; the daemon recorder cannot reach it, because every run root is a
  repository and git finds the enclosing one;
- the remote node's status reply, its refusal and its lost reply after the 15000 ms command
  timeout;
- the 30 s status debounce: a second call inside the window answers the cached value after the
  git state changed.
"""

from __future__ import annotations

from collections.abc import Callable
from typing import Any

import pytest

from tests.contracts import pilot_policy
from tests.contracts.catalog import corpus
from tests.contracts.catalog.catalog_src import merge_targets, targets

pytestmark = pytest.mark.unit

FAMILY = "catalog_src"
CASES = {str(case["id"]): case for case in corpus.load_family(FAMILY)}
# The family's replay builders, keyed by the target names its cases use.
TARGETS: dict[str, Callable[..., Any]] = {
    **targets.status_targets(),
    "merge_fault": merge_targets.observe_merge_fault,
}
# The one parameter while no case is recorded, so the replay test fails rather than skipping.
NO_CASE = "no_recorded_case"
NODE_STATUS_TIMEOUT_MS = 15_000

# Each in-process case of the family: (case id, recorded outcome). An outcome is "result" for a
# returned status, or the HTTP status code the handler raises.
EXPECTED_INPROC: tuple[tuple[str, str | int], ...] = (
    ("catalog_src_inproc_status_git_exit_failure", 503),
    ("catalog_src_inproc_status_git_not_started", 503),
    ("catalog_src_inproc_status_git_timeout", 504),
    ("catalog_src_inproc_status_not_a_repository", "result"),
    ("catalog_src_inproc_remote_status_reply", "result"),
    ("catalog_src_inproc_remote_status_refusal", "result"),
    ("catalog_src_inproc_remote_status_reply_lost_after_timeout", "result"),
    ("catalog_src_inproc_status_debounce_within_window", "result"),
)
EXPECTED_INPROC_IDS = tuple(case_id for case_id, _ in EXPECTED_INPROC)
REMOTE_IDS = tuple(case_id for case_id in EXPECTED_INPROC_IDS if "_remote_" in case_id)


def test_inproc_has_cases() -> None:
    assert CASES, f"the {FAMILY} family has no recorded in-process case"


@pytest.mark.parametrize(("case_id", "outcome"), EXPECTED_INPROC)
def test_inproc_case_is_recorded(case_id: str, outcome: str | int) -> None:
    assert case_id in CASES, f"{case_id} is not a recorded {FAMILY} in-process case"
    case = CASES[case_id]
    assert case.get("kind") == "call_log", f"{case_id} is not a call_log case"
    expect = case.get("expect", {})
    if outcome == "result":
        assert "result" in expect, f"{case_id} records no returned status"
    else:
        raised = expect.get("raises", {})
        assert raised.get("type") == "HTTPException", f"{case_id} records no HTTPException"
        assert str(raised.get("message", "")).startswith(f"{outcome}:"), (
            f"{case_id} records no {outcome} refusal"
        )


def test_recorded_inproc_cases_are_exactly_the_named_cases() -> None:
    gaps = pilot_policy.load_family_policies()[FAMILY]["cannot_record"]
    merge_ids = {
        row["evidence"] for row in gaps if row["evidence"].startswith("catalog_src_inproc_")
    }
    assert set(CASES) == set(EXPECTED_INPROC_IDS) | merge_ids


@pytest.mark.parametrize("case_id", REMOTE_IDS)
def test_remote_case_sends_the_node_status_timeout(case_id: str) -> None:
    assert case_id in CASES, f"{case_id} is not a recorded {FAMILY} in-process case"
    timeouts = [
        call.get("kwargs", {}).get("timeout_ms") for call in CASES[case_id]["expect"]["calls"]
    ]
    assert NODE_STATUS_TIMEOUT_MS in timeouts, f"{case_id} records no 15000 ms node command"


@pytest.mark.parametrize("case_id", list(CASES) or [NO_CASE])
def test_replay_inproc_case(case_id: str) -> None:
    assert case_id in CASES, f"the {FAMILY} family has no recorded in-process case to replay"
    case = CASES[case_id]
    assert corpus.replay_case(case, targets=TARGETS) == case["expect"], (
        f"{case_id} replays a different answer"
    )
