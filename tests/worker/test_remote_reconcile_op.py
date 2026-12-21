"""Worker contract for ``agents.reconcile_remote_runs`` (#26965 A1, RED 5139).

The native unhealthy-run sweep calls this op once after each pass, in place of the remote
run reconcile Python's own sweep runs at the end of the same pass. The op runs the owner's
reconciler once, answers that nothing is available when the owner has none, and never
raises.
"""

import logging
from types import SimpleNamespace
from unittest.mock import AsyncMock

import pytest

from tests.worker.op_invoke import invoke_op

pytestmark = pytest.mark.unit

OP = "agents.reconcile_remote_runs"


def _owner(reconciler: object) -> SimpleNamespace:
    """An owner whose lifecycle monitor holds ``reconciler`` where Python's sweep keeps it."""
    health = SimpleNamespace(_remote_reconciler=reconciler)
    return SimpleNamespace(agent_lifecycle_monitor=SimpleNamespace(_health_monitor=health))


@pytest.mark.parametrize(
    "owner",
    [
        pytest.param(SimpleNamespace(), id="no-monitor-attribute"),
        pytest.param(SimpleNamespace(agent_lifecycle_monitor=None), id="monitor-unset"),
        pytest.param(
            SimpleNamespace(agent_lifecycle_monitor=SimpleNamespace()), id="no-health-monitor"
        ),
        pytest.param(
            SimpleNamespace(
                agent_lifecycle_monitor=SimpleNamespace(_health_monitor=SimpleNamespace())
            ),
            id="no-reconciler-attribute",
        ),
        pytest.param(_owner(None), id="reconciler-unset"),
    ],
)
async def test_an_owner_without_a_reconciler_answers_unavailable(owner: SimpleNamespace) -> None:
    response = await invoke_op(owner, OP, {})

    assert response.error is None, response
    assert response.result == {"available": False}


async def test_the_op_runs_the_reconciler_once_and_answers_its_count() -> None:
    reconcile = AsyncMock(return_value=2)
    owner = _owner(SimpleNamespace(reconcile=reconcile))

    response = await invoke_op(owner, OP, {})

    assert response.error is None, response
    assert response.result == {"available": True, "cleaned": 2}
    reconcile.assert_awaited_once_with()


async def test_a_failed_reconcile_is_logged_and_counts_nothing(
    caplog: pytest.LogCaptureFixture,
) -> None:
    reconcile = AsyncMock(side_effect=RuntimeError("synthetic reconcile failure"))
    owner = _owner(SimpleNamespace(reconcile=reconcile))

    with caplog.at_level(logging.WARNING, logger="gobby.worker.remote_reconcile"):
        response = await invoke_op(owner, OP, {})

    assert response.error is None, response
    assert response.result == {"available": True, "cleaned": 0}
    reconcile.assert_awaited_once_with()
    logged = [record for record in caplog.records if record.name == "gobby.worker.remote_reconcile"]
    assert [record.levelno for record in logged] == [logging.WARNING]


async def test_the_op_takes_no_params() -> None:
    reconcile = AsyncMock(return_value=0)
    owner = _owner(SimpleNamespace(reconcile=reconcile))

    response = await invoke_op(owner, OP, {"machine_id": "unexpected"})

    assert response.error is not None
    reconcile.assert_not_awaited()
