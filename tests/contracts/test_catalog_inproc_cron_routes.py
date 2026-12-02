"""The cron route and tool legs a live daemon cannot reach, as in-process cases.

A running daemon always has a runner and builds its cron scheduler unconditionally, and its
scheduler owner is a fresh id per process. So the admin protected-runs answers with no runner,
with no scheduler, for this scheduler's own protected run and for a lease past its action
timeout at a fixed instant, and the run route's and run tool's answers with no scheduler, are
recorded in ``catalog/catalog_cron/routes.json`` by calling the route and tool handlers with
stand-in services on the isolated test hub, with the clock fixed in process.
"""

from __future__ import annotations

from collections.abc import Callable
from typing import Any

import pytest

from tests.contracts.catalog import corpus
from tests.contracts.catalog.catalog_cron import targets

pytestmark = pytest.mark.unit

FAMILY = "catalog_cron"
ROUTES_FILE = "routes.json"
TARGETS_FACTORY = "route_targets"

ROUTE_CASE_IDS = (
    "route_protected_runs_no_runner",
    "route_protected_runs_no_scheduler",
    "route_protected_runs_own_protected_run",
    "route_protected_runs_own_unprotected_run_excluded",
    "route_protected_runs_expired_lease_is_excluded",
    "route_run_now_scheduler_unavailable",
    "tool_run_cron_job_scheduler_unavailable",
)


def _route_cases() -> dict[str, dict[str, Any]]:
    """The recorded routes.json cases by id, or none while the file is not recorded."""
    for path, document in corpus.load_family_files(FAMILY):
        if path.name == ROUTES_FILE:
            return {str(case["id"]): case for case in document["cases"]}
    return {}


ROUTES = _route_cases()


def test_routes_file_has_cases() -> None:
    assert ROUTES, f"{FAMILY} records no case in {ROUTES_FILE}"


def test_routes_file_records_exactly_the_named_cases() -> None:
    assert list(ROUTES) == list(ROUTE_CASE_IDS), (
        f"{ROUTES_FILE} records other cases than the named ones: {list(ROUTES)}"
    )


@pytest.mark.parametrize("case_id", ROUTE_CASE_IDS)
def test_route_case_replays(case_id: str, request: pytest.FixtureRequest) -> None:
    assert case_id in ROUTES, f"{ROUTES_FILE} records no case {case_id}"
    case = ROUTES[case_id]
    assert "expect" in case, f"{case_id} carries no recorded expect block"
    factory: Callable[..., dict[str, Callable[..., Any]]] | None = getattr(
        targets, TARGETS_FACTORY, None
    )
    assert factory is not None, f"catalog_cron.targets defines no {TARGETS_FACTORY}"
    db = request.getfixturevalue("temp_db")
    observed = corpus.replay_case(case, targets=factory(db))
    assert observed == case["expect"], f"{case_id} replays differently: {observed}"
