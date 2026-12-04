from __future__ import annotations

from datetime import datetime
from types import SimpleNamespace
from typing import Any, cast
from unittest.mock import AsyncMock

import pytest

from gobby import runner_lifecycle_subsystems as lifecycle
from gobby import runner_startup_code_index as startup_code_index
from gobby.code_index import bm25_health
from gobby.config.bootstrap import BootstrapConfig
from gobby.runner import GobbyRunner
from gobby.runner_hook_replay import HookReplayBarrierOutcome
from gobby.storage.hub.write_fence import RawRoute, WriteFence


def _runner() -> SimpleNamespace:
    code_index = SimpleNamespace(
        enabled=True,
        maintenance_index_timeout_seconds=17,
    )
    return SimpleNamespace(
        bootstrap_config=BootstrapConfig(),
        startup_config=SimpleNamespace(database_url="postgres://db"),
        config_runtime=SimpleNamespace(
            capture=lambda: SimpleNamespace(
                snapshot=SimpleNamespace(active=SimpleNamespace(code_index=code_index))
            )
        ),
        degraded_services=set(),
        code_index_bm25_verification=None,
        database=None,
    )


@pytest.mark.asyncio
async def test_startup_bm25_failure_marks_service_degraded(monkeypatch: Any) -> None:
    runner = _runner()
    status = bm25_health.unavailable_bm25_status("invalid chunk style tag: 254")
    monkeypatch.setattr(bm25_health, "repair_bm25_indexes", lambda *_args, **_kwargs: status)

    ready = await startup_code_index._repair_code_index_bm25(cast(GobbyRunner, runner), None)

    assert ready is False
    assert runner.degraded_services == {"code_index_bm25"}
    # Daemon status reports this startup verification instead of re-verifying per request.
    assert runner.code_index_bm25_verification["healthy"] is False
    verified_at = datetime.fromisoformat(runner.code_index_bm25_verification["verified_at"])
    assert verified_at.tzinfo is not None


@pytest.mark.asyncio
async def test_startup_bm25_repair_allows_workers(monkeypatch: Any) -> None:
    runner = _runner()
    status = {
        "healthy": True,
        "repair_command": bm25_health.BM25_REPAIR_COMMAND,
        "indexes": [
            {
                "name": bm25_health.BM25_INDEXES[0],
                "state": "healthy",
                "repaired": True,
                "checks": [],
                "error": None,
            }
        ],
    }
    fence = WriteFence(epoch=7, deployment_token="token")
    runner.database = SimpleNamespace(application_name="gobby-hub-token-1", write_fence=fence)
    routes: list[object] = []

    def repair(*_args: object, route: object, **_kwargs: object) -> dict[str, object]:
        routes.append(route)
        return status

    monkeypatch.setattr(bm25_health, "repair_bm25_indexes", repair)

    ready = await startup_code_index._repair_code_index_bm25(cast(GobbyRunner, runner), None)

    assert ready is True
    assert runner.degraded_services == set()
    assert runner.code_index_bm25_verification["healthy"] is True
    # The repair connection is named and fenced from the runner's own database.
    assert routes == [RawRoute(application_name="gobby-hub-token-1-bm25-repair", fence=fence)]


@pytest.mark.asyncio
async def test_init_subsystems_skips_code_index_workers_after_failed_repair(
    monkeypatch: Any,
) -> None:
    runner = _runner()
    runner.http_server = SimpleNamespace(
        services=SimpleNamespace(shutdown_in_progress=False, startup_ready=False)
    )
    runner.http_bound_at_ms = 1_700_000_000_000
    runner.wake_dispatcher = SimpleNamespace(
        reconcile_restart_active_sessions=AsyncMock(return_value=())
    )
    async_steps = [
        "_connect_mcp_servers",
        "_check_embedding_service",
        "_cleanup_metrics_on_startup",
        "_cleanup_stale_expansion_runs_on_startup",
        "_initialize_vector_store",
        "_start_core_services",
        "_start_agent_lifecycle_monitor",
        "_start_cron_scheduler",
        "_recover_pipelines",
        "_start_system_automation_loop",
        "_run_agent_hook_replay_barrier",
    ]
    for name in async_steps:
        result = (
            HookReplayBarrierOutcome(settled=True, session_recovery_safe=True)
            if name == "_run_agent_hook_replay_barrier"
            else None
        )
        monkeypatch.setattr(lifecycle, name, AsyncMock(return_value=result))
    monkeypatch.setattr(lifecycle, "_repair_code_index_bm25", AsyncMock(return_value=False))
    monkeypatch.setattr(lifecycle, "_schedule_workflow_skill_prewarm", lambda *_args: None)
    tracked: list[str] = []
    monkeypatch.setattr(
        lifecycle,
        "_run_tracked_start",
        lambda _operation, label, _tracker: tracked.append(label),
    )

    await lifecycle.init_subsystems(
        cast(GobbyRunner, runner),
        AsyncMock(),
        None,
        reap_orphaned_srt_runners=AsyncMock(),
        recover_agent_completion_subscribers=AsyncMock(return_value=0),
    )

    assert "Code index tasks" not in tracked
    assert runner.http_server.services.startup_ready is True
