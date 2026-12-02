"""Tests for code index maintenance."""

from __future__ import annotations

import asyncio
import json
import logging
import threading
import uuid
from collections.abc import Callable, Iterator
from contextlib import AbstractContextManager, contextmanager
from pathlib import Path
from types import SimpleNamespace
from typing import Any, Protocol, TypeVar, cast
from unittest.mock import AsyncMock, MagicMock, call, patch

import pytest

from gobby.code_index.context import CodeIndexContext
from gobby.code_index.eligibility import code_index_id_for_root, resolve_indexed_project
from gobby.code_index.gcode_gateway import (
    GcodeCommandResult,
    GcodeDaemonConfigUnavailableError,
)
from gobby.code_index.maintenance import (
    _registry_state,
    _run_maintenance,
    _summarize_unsummarized,
    _sweep_orphaned_index_projects,
    _update_symbol_summaries,
)
from gobby.code_index.models import IndexedFile, IndexedProject, IndexWriteMode
from gobby.code_index.storage import CodeIndexStorage
from gobby.code_index.sync_breaker import BreakerState, SyncCircuitBreaker
from gobby.runtime_grants.launch import ManagedLaunch
from gobby.storage.projects import CHECKOUT_FREE_PROJECT_IDS
from gobby.utils.machine_id import require_machine_id

pytestmark = [pytest.mark.unit, pytest.mark.usefixtures("isolate_maintenance_logs")]


T = TypeVar("T")
DAEMON_CONFIG_STDERR = (
    "Error: daemon effective config unavailable "
    "(timeout; url=http://127.0.0.1:60887/api/config/effective)"
)


class _MaintenanceConfig(Protocol):
    graph_enabled: bool
    embedding_enabled: bool
    missing_root_purge_observations: int
    maintenance_index_timeout_seconds: int


def _gcode_result(
    command: tuple[str, ...] = ("/tmp/gcode", "index", "--project", "/repo", "--quiet"),
    *,
    returncode: int | None = 0,
    stdout: str = "",
    stderr: str = "",
    timed_out: bool = False,
    timeout_seconds: float | None = 120,
) -> GcodeCommandResult:
    return GcodeCommandResult(
        command=command,
        returncode=returncode,
        stdout=stdout,
        stderr=stderr,
        started_at="2026-01-01T00:00:00+00:00",
        completed_at="2026-01-01T00:00:01+00:00",
        duration_seconds=1.0,
        timeout_seconds=timeout_seconds,
        timed_out=timed_out,
    )


class _MaintenanceContext(Protocol):
    storage: Any
    gcode_gateway: Any | None
    daemon_config_breaker: SyncCircuitBreaker
    config: _MaintenanceConfig

    async def run_db(self, func: Callable[..., T], *args: Any, **kwargs: Any) -> T: ...

    async def clear_graph(self, project_id: str) -> dict[str, Any]: ...


@contextmanager
def _dummy_launch(project_id: str, *, timeout_seconds: float) -> Iterator[ManagedLaunch]:
    del project_id, timeout_seconds
    yield ManagedLaunch(
        grant_path=Path("/tmp/grant.json"),
        env={"GOBBY_MANAGED_EXECUTION_BOOTSTRAP": "/tmp/grant.json"},
    )


class DummyLaunchFactory:
    def open(
        self,
        project_id: str,
        *,
        timeout_seconds: float,
        code_overlay_project_id: str | None = None,
    ) -> AbstractContextManager[ManagedLaunch]:
        del code_overlay_project_id
        return _dummy_launch(project_id, timeout_seconds=timeout_seconds)


def _write_project_marker(root: Path, project_id: str) -> None:
    marker = root / ".gobby"
    marker.mkdir(parents=True, exist_ok=True)
    (marker / "project.json").write_text(json.dumps({"id": project_id, "name": "test"}))


class RecordingGcodeGateway:
    def __init__(
        self,
        *,
        vector_sync_result: dict[str, Any] | None = None,
        vector_clear_result: dict[str, Any] | None = None,
        maintenance_result: GcodeCommandResult | None = None,
        maintenance_exception: BaseException | None = None,
        graph_clear_failures: frozenset[str] = frozenset(),
        graph_clear_result: dict[str, Any] | None = None,
        graph_project_ids: list[str] | None = None,
    ) -> None:
        self.graph_clear_failures = graph_clear_failures
        self.graph_clear_result = graph_clear_result or {"success": True}
        self.graph_project_ids = graph_project_ids or []
        self.graph_projects_calls: list[tuple[Path, dict[str, str] | None]] = []
        self.rootless_graph_projects_calls: list[tuple[str, dict[str, str] | None]] = []
        self.vector_sync_result = vector_sync_result or {"success": True}
        self.vector_clear_result = vector_clear_result or {"success": True}
        self.maintenance_result = maintenance_result
        self.maintenance_exception = maintenance_exception
        self.vector_synced_files: list[tuple[Path, str]] = []
        self.vector_cleared_roots: list[Path] = []
        self.graph_cleared: list[str] = []
        self.dropped_collections: list[str] = []
        self.maintenance_calls: list[tuple[Path, float | None]] = []

    async def maintenance_index(
        self,
        project_root: Path,
        *,
        timeout: float | None = None,
        env: dict[str, str] | None = None,
    ) -> GcodeCommandResult:
        del env
        self.maintenance_calls.append((project_root, timeout))
        if self.maintenance_exception is not None:
            raise self.maintenance_exception
        return self.maintenance_result or _gcode_result(
            (
                "/tmp/gcode",
                "index",
                "--project",
                str(project_root),
                "--skip-if-locked",
            ),
            timeout_seconds=timeout,
        )

    async def vector_sync_file(self, project_root: Path, file_path: str) -> dict[str, Any]:
        self.vector_synced_files.append((project_root, file_path))
        return self.vector_sync_result

    async def vector_clear(
        self,
        project_root: Path | None = None,
        *,
        project_id: str | None = None,
        drop_collection: bool = False,
        orphan_only: bool = False,
        env: dict[str, str] | None = None,
    ) -> dict[str, Any]:
        del env, orphan_only
        if project_root is not None:
            self.vector_cleared_roots.append(project_root)
        if project_id is not None:
            self.graph_cleared.append(f"vector:{project_id}")
            if drop_collection:
                self.dropped_collections.append(project_id)
        return self.vector_clear_result

    async def graph_clear(
        self,
        project_id: str,
        *,
        orphan_only: bool = False,
        env: dict[str, str] | None = None,
    ) -> dict[str, Any]:
        del env, orphan_only
        self.graph_cleared.append(project_id)
        if project_id in self.graph_clear_failures:
            return {"success": False, "error": "graph clear timed out"}
        return self.graph_clear_result

    async def graph_projects(
        self, project_root: Path, *, env: dict[str, str] | None = None
    ) -> list[str]:
        self.graph_projects_calls.append((project_root, env))
        return list(self.graph_project_ids)

    async def graph_projects_for_id(
        self, project_id: str, *, env: dict[str, str] | None = None
    ) -> list[str]:
        self.rootless_graph_projects_calls.append((project_id, env))
        return list(self.graph_project_ids)


@pytest.mark.asyncio
async def test_maintenance_purges_indexed_project_after_missing_threshold(
    tmp_path: Path,
) -> None:
    """Missing indexed roots reconcile immediately without deleting the path."""
    missing_root = tmp_path / "missing"
    project = IndexedProject(
        id="proj-missing",
        root_path=str(missing_root),
        total_files=2,
        total_symbols=3,
    )
    storage = MagicMock()
    storage.get_registry_project.return_value = (True, False)
    storage.list_projection_cleanup_pending.return_value = []
    storage.list_indexed_projects.return_value = [project]
    storage.delete_project_index.return_value = {
        "files": 2,
        "symbols": 3,
        "imports": 0,
        "calls": 0,
        "content_chunks": 0,
        "projects": 1,
    }
    gcode_gateway = RecordingGcodeGateway()

    async def run_db(func: Callable[..., T], *args: Any, **kwargs: Any) -> T:
        return func(*args, **kwargs)

    context = SimpleNamespace(
        storage=storage,
        gcode_gateway=gcode_gateway,
        launch_factory=DummyLaunchFactory(),
        daemon_config_breaker=SyncCircuitBreaker(
            name="test",
            probe_target="daemon config",
            operation="maintenance",
        ),
        config=SimpleNamespace(
            graph_enabled=True,
            embedding_enabled=True,
            missing_root_purge_observations=2,
            maintenance_index_timeout_seconds=900,
        ),
        run_db=run_db,
        graph_namespace_lister=None,
    )

    await _run_maintenance(cast(CodeIndexContext, context))

    storage.delete_project_index.assert_called_once_with("proj-missing")
    assert gcode_gateway.maintenance_calls == []
    assert "proj-missing" in gcode_gateway.graph_cleared
    assert not missing_root.exists()


@pytest.mark.asyncio
async def test_maintenance_leaves_live_worktree_overlay_selectors_alone(
    tmp_path: Path,
) -> None:
    """An unregistered selector that is its root's derived id is not reconciled (#20889)."""
    from gobby.code_index.eligibility import code_index_id_for_root

    worktree = tmp_path / "worktree"
    worktree.mkdir()
    overlay_id = code_index_id_for_root(worktree)
    project = IndexedProject(
        id=overlay_id,
        root_path=str(worktree),
        total_files=2,
        total_symbols=3,
    )
    storage = MagicMock()
    storage.get_registry_project.return_value = (False, False)
    storage.list_projection_cleanup_pending.return_value = []
    storage.list_indexed_projects.return_value = [project]
    gcode_gateway = RecordingGcodeGateway()

    async def run_db(func: Callable[..., T], *args: Any, **kwargs: Any) -> T:
        return func(*args, **kwargs)

    context = SimpleNamespace(
        storage=storage,
        gcode_gateway=gcode_gateway,
        launch_factory=DummyLaunchFactory(),
        daemon_config_breaker=SyncCircuitBreaker(
            name="test",
            probe_target="daemon config",
            operation="maintenance",
        ),
        config=SimpleNamespace(
            graph_enabled=True,
            embedding_enabled=True,
            missing_root_purge_observations=2,
            maintenance_index_timeout_seconds=900,
        ),
        run_db=run_db,
        graph_namespace_lister=None,
    )

    await _run_maintenance(cast(CodeIndexContext, context))

    storage.delete_project_index.assert_not_called()
    assert gcode_gateway.maintenance_calls == []
    assert gcode_gateway.graph_cleared == []
    assert worktree.is_dir()


@pytest.mark.asyncio
async def test_run_maintenance_offloads_resolve_indexed_project(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    root = tmp_path / "repo"
    root.mkdir()
    _write_project_marker(root, "proj-offload")
    project = IndexedProject(
        id="proj-offload",
        root_path=str(root),
        total_files=1,
        total_symbols=1,
    )
    storage = MagicMock()
    storage.get_registry_project.return_value = (True, False)
    storage.list_projection_cleanup_pending.return_value = []
    storage.list_indexed_projects.return_value = [project]
    seen: list[object] = []

    async def fake_to_thread(func: Callable[..., T], *args: Any, **kwargs: Any) -> T:
        seen.append(func)
        return func(*args, **kwargs)

    monkeypatch.setattr(asyncio, "to_thread", fake_to_thread)

    async def run_db(func: Callable[..., T], *args: Any, **kwargs: Any) -> T:
        return func(*args, **kwargs)

    context = SimpleNamespace(
        storage=storage,
        gcode_gateway=None,
        launch_factory=DummyLaunchFactory(),
        daemon_config_breaker=SyncCircuitBreaker(
            name="test",
            probe_target="daemon config",
            operation="maintenance",
        ),
        config=SimpleNamespace(
            graph_enabled=False,
            embedding_enabled=False,
            missing_root_purge_observations=2,
            maintenance_index_timeout_seconds=900,
        ),
        run_db=run_db,
        graph_namespace_lister=None,
    )

    await _run_maintenance(cast(CodeIndexContext, context))

    assert seen == [resolve_indexed_project]


@pytest.mark.asyncio
async def test_registry_state_requires_get_registry_project() -> None:
    class Storage:
        pass

    async def run_db(func: Callable[..., T], *args: Any, **kwargs: Any) -> T:
        return func(*args, **kwargs)

    context = SimpleNamespace(storage=Storage(), run_db=run_db)

    with pytest.raises(AttributeError, match="get_registry_project"):
        await _registry_state(cast(CodeIndexContext, context), "proj-x")


@pytest.mark.asyncio
async def test_maintenance_retries_pending_vector_projection_cleanup(tmp_path: Path) -> None:
    class Storage:
        def __init__(self) -> None:
            self.cleared: list[tuple[str, str]] = []
            self.failures: list[tuple[str, str, str]] = []

        def list_projection_cleanup_pending(self, _limit: int) -> list[Any]:
            return [SimpleNamespace(project_id="proj-retry", store="vector")]

        def list_indexed_projects(self) -> list[Any]:
            return []

        def list_orphaned_index_projects(self) -> list[str]:
            return []

        def graph_listing_maintenance_targets(self, _active_local_ids: list[str]) -> list[str]:
            return ["proj-retry"]

        def get_project_stats(self, project_id: str) -> IndexedProject:
            assert project_id == "proj-retry"
            return IndexedProject(
                id="proj-retry",
                root_path=str(tmp_path),
                total_files=1,
                total_symbols=1,
            )

        def clear_projection_cleanup_pending(self, project_id: str, store: str) -> bool:
            self.cleared.append((project_id, store))
            return True

        def record_projection_cleanup_failure(
            self,
            project_id: str,
            store: str,
            error: str,
        ) -> None:
            self.failures.append((project_id, store, error))

    storage = Storage()
    gcode_gateway = RecordingGcodeGateway()

    async def run_db(func: Callable[..., T], *args: Any, **kwargs: Any) -> T:
        return func(*args, **kwargs)

    context: _MaintenanceContext = SimpleNamespace(
        storage=storage,
        clear_graph=AsyncMock(return_value={"success": True}),
        gcode_gateway=gcode_gateway,
        launch_factory=DummyLaunchFactory(),
        daemon_config_breaker=SyncCircuitBreaker(
            name="test",
            probe_target="daemon config",
            operation="maintenance",
        ),
        config=SimpleNamespace(
            graph_enabled=True,
            embedding_enabled=True,
            maintenance_index_timeout_seconds=900,
        ),
        run_db=run_db,
        graph_namespace_lister=None,
    )

    await _run_maintenance(cast(CodeIndexContext, context))

    assert gcode_gateway.vector_cleared_roots == [tmp_path]
    assert storage.cleared == [("proj-retry", "vector")]
    assert storage.failures == []


@pytest.mark.asyncio
async def test_maintenance_purges_indexed_project_when_gcode_rejects_existing_root(
    tmp_path: Path,
    caplog: pytest.LogCaptureFixture,
) -> None:
    root = tmp_path / "repo"
    root.mkdir()
    project = IndexedProject(
        id="proj-stale",
        root_path=str(root),
        total_files=2,
        total_symbols=3,
    )
    storage = MagicMock()
    storage.get_registry_project.return_value = (True, False)
    storage.list_projection_cleanup_pending.return_value = []
    storage.list_indexed_projects.return_value = [project]
    storage.delete_project_index.return_value = {
        "files": 2,
        "symbols": 3,
        "imports": 0,
        "calls": 0,
        "content_chunks": 0,
        "projects": 1,
    }
    clear_graph = AsyncMock(return_value={"success": True})
    gcode_gateway = RecordingGcodeGateway(
        maintenance_result=_gcode_result(
            (
                "/tmp/gcode",
                "index",
                "--project",
                str(root),
                "--quiet",
            ),
            returncode=1,
            stderr=(
                '{"error":"checkout_required","message":"no Gobby project is registered at '
                f'{root}: .gobby/project.json is missing","recovery":"run `gobby init` in {root}"}}\n'
            ),
        )
    )
    summarizer = SimpleNamespace(summarize_batch=AsyncMock())
    run_db_calls: list[str] = []

    async def run_db(func: Callable[..., T], *args: Any, **kwargs: Any) -> T:
        func_name = getattr(func, "__name__", None)
        if not isinstance(func_name, str):
            mock_name = getattr(func, "_mock_name", None)
            func_name = mock_name if isinstance(mock_name, str) else repr(func)
        run_db_calls.append(func_name)
        return func(*args, **kwargs)

    _write_project_marker(root, "proj-stale")
    context: _MaintenanceContext = SimpleNamespace(
        storage=storage,
        clear_graph=clear_graph,
        gcode_gateway=gcode_gateway,
        launch_factory=DummyLaunchFactory(),
        daemon_config_breaker=SyncCircuitBreaker(
            name="test",
            probe_target="daemon config",
            operation="maintenance",
        ),
        config=SimpleNamespace(
            graph_enabled=True,
            embedding_enabled=True,
            maintenance_index_timeout_seconds=30,
        ),
        run_db=run_db,
        graph_namespace_lister=None,
    )

    with caplog.at_level(logging.WARNING, logger="gobby.code_index.maintenance"):
        await _run_maintenance(
            cast(CodeIndexContext, context),
            summarizer=cast(Any, summarizer),
        )

    assert gcode_gateway.maintenance_calls == [(root, 30)]
    storage.delete_project_index.assert_called_once_with("proj-stale")
    storage.get_unsummarized_symbols.assert_not_called()
    clear_graph.assert_not_awaited()
    assert gcode_gateway.vector_cleared_roots == []
    summarizer.summarize_batch.assert_not_called()
    assert "Maintenance reindex failed" not in caplog.text
    assert run_db_calls == [
        "list_projection_cleanup_pending",
        "list_orphaned_index_projects",
        "list_indexed_projects",
        "get_registry_project",
        "delete_project_index",
    ]


@pytest.mark.asyncio
async def test_maintenance_logs_unexpected_reindex_failure_at_error(
    tmp_path: Path,
    caplog: pytest.LogCaptureFixture,
) -> None:
    root = tmp_path / "repo"
    root.mkdir()
    project = IndexedProject(
        id="proj-failed",
        root_path=str(root),
        total_files=2,
        total_symbols=3,
    )
    storage = MagicMock()
    storage.get_registry_project.return_value = (True, False)
    storage.list_projection_cleanup_pending.return_value = []
    storage.list_indexed_projects.return_value = [project]
    diagnostic = 'ERROR: invalid byte sequence for encoding "UTF8": 0x00'
    gcode_gateway = RecordingGcodeGateway(
        maintenance_result=_gcode_result(
            (
                "/tmp/gcode",
                "index",
                "--project",
                str(root),
                "--quiet",
            ),
            returncode=1,
            stderr=diagnostic,
        )
    )

    async def run_db(func: Callable[..., T], *args: Any, **kwargs: Any) -> T:
        return func(*args, **kwargs)

    _write_project_marker(root, "proj-failed")
    context: _MaintenanceContext = SimpleNamespace(
        storage=storage,
        clear_graph=AsyncMock(return_value={"success": True}),
        gcode_gateway=gcode_gateway,
        launch_factory=DummyLaunchFactory(),
        daemon_config_breaker=SyncCircuitBreaker(
            name="test",
            probe_target="daemon config",
            operation="maintenance",
        ),
        config=SimpleNamespace(
            graph_enabled=True,
            embedding_enabled=True,
            maintenance_index_timeout_seconds=30,
        ),
        run_db=run_db,
        graph_namespace_lister=None,
    )

    with caplog.at_level(logging.ERROR, logger="gobby.code_index.maintenance"):
        await _run_maintenance(cast(CodeIndexContext, context))

    assert "Maintenance reindex failed for proj-failed (exit code 1)" in caplog.text
    assert diagnostic in caplog.text
    assert any(record.levelno == logging.ERROR for record in caplog.records)
    storage.delete_project_index.assert_not_called()


@pytest.mark.asyncio
async def test_maintenance_lock_busy_is_expected_and_continues_summaries(
    tmp_path: Path,
    caplog: pytest.LogCaptureFixture,
) -> None:
    root = tmp_path / "repo"
    root.mkdir()
    project = IndexedProject(
        id="proj-busy",
        root_path=str(root),
        total_files=1,
        total_symbols=1,
    )
    storage = MagicMock()
    storage.get_registry_project.return_value = (True, False)
    storage.list_projection_cleanup_pending.return_value = []
    storage.list_indexed_projects.return_value = [project]
    storage.get_unsummarized_symbols.return_value = []
    gateway = RecordingGcodeGateway(
        maintenance_result=_gcode_result(
            (
                "/tmp/gcode",
                "index",
                "--project",
                str(root),
                "--skip-if-locked",
            ),
            returncode=3,
            stderr="index lock busy",
        )
    )
    breaker = SyncCircuitBreaker(
        name="test",
        probe_target="daemon config",
        operation="maintenance",
        failure_threshold=1,
        base_backoff_seconds=0.0,
    )
    breaker.record_failure()
    caplog.clear()
    _write_project_marker(root, "proj-busy")

    async def run_db(func: Callable[..., T], *args: Any, **kwargs: Any) -> T:
        return func(*args, **kwargs)

    context: _MaintenanceContext = SimpleNamespace(
        storage=storage,
        clear_graph=AsyncMock(return_value={"success": True}),
        gcode_gateway=gateway,
        launch_factory=DummyLaunchFactory(),
        daemon_config_breaker=breaker,
        config=SimpleNamespace(
            graph_enabled=True,
            embedding_enabled=True,
            maintenance_index_timeout_seconds=900,
        ),
        run_db=run_db,
        graph_namespace_lister=None,
    )

    with caplog.at_level(logging.WARNING):
        await _run_maintenance(
            cast(CodeIndexContext, context),
            summarizer=cast(Any, SimpleNamespace(summarize_batch=AsyncMock())),
        )

    assert gateway.maintenance_calls == [(root, 900)]
    assert breaker.state is BreakerState.CLOSED
    storage.get_unsummarized_symbols.assert_called_once()
    assert not [record for record in caplog.records if record.levelno >= logging.WARNING]


@pytest.mark.asyncio
async def test_maintenance_rls_failure_is_logged_at_error(
    tmp_path: Path,
    caplog: pytest.LogCaptureFixture,
) -> None:
    root = tmp_path / "repo"
    root.mkdir()
    _write_project_marker(root, "proj-isolated")
    project = IndexedProject(
        id="proj-isolated",
        root_path=str(root),
        total_files=1,
        total_symbols=1,
    )
    storage = MagicMock()
    storage.get_registry_project.return_value = (True, False)
    storage.list_projection_cleanup_pending.return_value = []
    storage.list_indexed_projects.return_value = [project]
    storage.get_unsummarized_symbols.return_value = []
    diagnostic = (
        'ERROR: new row violates row-level security policy for table "code_indexed_projects"'
    )
    gateway = RecordingGcodeGateway(
        maintenance_result=_gcode_result(
            (
                "/tmp/gcode",
                "index",
                "--project",
                str(root),
                "--skip-if-locked",
            ),
            returncode=1,
            stderr=diagnostic,
        )
    )

    async def run_db(func: Callable[..., T], *args: Any, **kwargs: Any) -> T:
        return func(*args, **kwargs)

    context: _MaintenanceContext = SimpleNamespace(
        storage=storage,
        clear_graph=AsyncMock(return_value={"success": True}),
        gcode_gateway=gateway,
        launch_factory=DummyLaunchFactory(),
        daemon_config_breaker=SyncCircuitBreaker(
            name="test",
            probe_target="daemon config",
            operation="maintenance",
        ),
        config=SimpleNamespace(
            graph_enabled=True,
            embedding_enabled=True,
            maintenance_index_timeout_seconds=30,
        ),
        run_db=run_db,
        graph_namespace_lister=None,
    )

    with caplog.at_level(logging.ERROR, logger="gobby.code_index.maintenance"):
        await _run_maintenance(cast(CodeIndexContext, context))

    assert "Maintenance reindex failed for proj-isolated (exit code 1)" in caplog.text
    assert diagnostic in caplog.text
    assert any(record.levelno == logging.ERROR for record in caplog.records)
    storage.delete_project_index.assert_not_called()


@pytest.mark.asyncio
async def test_maintenance_daemon_config_failure_opens_shared_breaker_once(
    tmp_path: Path,
    caplog: pytest.LogCaptureFixture,
) -> None:
    root = tmp_path / "repo"
    root.mkdir()
    _write_project_marker(root, "proj-config-down")
    project = IndexedProject(
        id="proj-config-down",
        root_path=str(root),
        total_files=1,
        total_symbols=1,
    )
    storage = MagicMock()
    storage.get_registry_project.return_value = (True, False)
    storage.list_projection_cleanup_pending.return_value = []
    storage.list_indexed_projects.return_value = [project]
    gateway = RecordingGcodeGateway(
        maintenance_exception=GcodeDaemonConfigUnavailableError(
            ("gcode", "index"),
            1,
            DAEMON_CONFIG_STDERR,
        )
    )
    breaker = SyncCircuitBreaker(
        name="test",
        probe_target="daemon config",
        operation="maintenance",
        failure_threshold=1,
    )

    async def run_db(func: Callable[..., T], *args: Any, **kwargs: Any) -> T:
        return func(*args, **kwargs)

    context: _MaintenanceContext = SimpleNamespace(
        storage=storage,
        clear_graph=AsyncMock(return_value={"success": True}),
        gcode_gateway=gateway,
        launch_factory=DummyLaunchFactory(),
        daemon_config_breaker=breaker,
        config=SimpleNamespace(
            graph_enabled=True,
            embedding_enabled=True,
            maintenance_index_timeout_seconds=900,
        ),
        run_db=run_db,
        graph_namespace_lister=None,
    )

    with caplog.at_level(logging.WARNING):
        await _run_maintenance(cast(CodeIndexContext, context))
        await _run_maintenance(cast(CodeIndexContext, context))

    assert breaker.state is BreakerState.OPEN
    assert gateway.maintenance_calls == [(root, 900)]
    assert caplog.text.count("breaker open") == 1
    assert "Maintenance reindex failed" not in caplog.text
    assert DAEMON_CONFIG_STDERR not in caplog.text


@pytest.mark.asyncio
async def test_maintenance_calls_delete_project_index_once_on_unexpected_delete_counts(
    tmp_path: Path,
) -> None:
    missing_root = tmp_path / "missing"
    project = IndexedProject(
        id="proj-missing",
        root_path=str(missing_root),
        total_files=2,
        total_symbols=3,
    )
    storage = MagicMock()
    storage.get_registry_project.return_value = (True, False)
    storage.list_projection_cleanup_pending.return_value = []
    storage.list_indexed_projects.return_value = [project]
    storage.delete_project_index.return_value = ["bad"]

    async def run_db(func: Callable[..., T], *args: Any, **kwargs: Any) -> T:
        return func(*args, **kwargs)

    context: _MaintenanceContext = SimpleNamespace(
        storage=storage,
        clear_graph=AsyncMock(return_value={"success": True}),
        gcode_gateway=None,
        launch_factory=DummyLaunchFactory(),
        daemon_config_breaker=SyncCircuitBreaker(
            name="test",
            probe_target="daemon config",
            operation="maintenance",
        ),
        config=SimpleNamespace(
            graph_enabled=True,
            embedding_enabled=True,
            missing_root_purge_observations=1,
            maintenance_index_timeout_seconds=900,
        ),
        run_db=run_db,
        graph_namespace_lister=None,
    )

    await _run_maintenance(cast(CodeIndexContext, context))

    assert storage.delete_project_index.call_count == 1
    assert storage.delete_project_index.call_args == call("proj-missing")
    assert storage.delete_project_index.return_value == ["bad"]


@pytest.mark.asyncio
def _orphan_sweep_context(
    storage: Any,
    gcode_gateway: RecordingGcodeGateway | None,
    *,
    graph_enabled: bool = True,
    embedding_enabled: bool = True,
) -> CodeIndexContext:
    async def run_db(func: Callable[..., T], *args: Any, **kwargs: Any) -> T:
        return func(*args, **kwargs)

    return cast(
        CodeIndexContext,
        SimpleNamespace(
            storage=storage,
            gcode_gateway=gcode_gateway,
            launch_factory=DummyLaunchFactory(),
            daemon_config_breaker=SyncCircuitBreaker(
                name="test",
                probe_target="daemon config",
                operation="maintenance",
            ),
            config=SimpleNamespace(
                graph_enabled=graph_enabled,
                embedding_enabled=embedding_enabled,
                maintenance_index_timeout_seconds=900,
                maintenance_log_file="~/.gobby/logs/code-index-maintenance.log",
            ),
            run_db=run_db,
            graph_namespace_lister=None,
        ),
    )


def _orphan_storage(orphan_ids: list[str]) -> MagicMock:
    storage = MagicMock()
    storage.list_projection_cleanup_pending.return_value = []
    storage.list_indexed_projects.return_value = []
    storage.list_orphaned_index_projects.return_value = orphan_ids
    storage.purge_index_project.return_value = {
        "files": 1,
        "symbols": 2,
        "calls": 0,
        "content_chunks": 0,
        "imports": 0,
        "projects": 1,
    }
    return storage


async def test_maintenance_purges_orphaned_index_projects_projections_first() -> None:
    """Orphans (no selector anywhere, no registry row) lose projections, then the hub row."""
    storage = _orphan_storage(["orphan-1", "orphan-2"])
    gcode_gateway = RecordingGcodeGateway()
    cleared_before_purge: list[list[str]] = []

    def purge(project_id: str) -> dict[str, int]:
        del project_id
        cleared_before_purge.append(list(gcode_gateway.graph_cleared))
        return {
            "files": 1,
            "symbols": 2,
            "calls": 0,
            "content_chunks": 0,
            "imports": 0,
            "projects": 1,
        }

    storage.purge_index_project.side_effect = purge

    await _run_maintenance(_orphan_sweep_context(storage, gcode_gateway))

    assert gcode_gateway.graph_cleared == [
        "orphan-1",
        "vector:orphan-1",
        "orphan-2",
        "vector:orphan-2",
    ]
    assert gcode_gateway.dropped_collections == ["orphan-1", "orphan-2"]
    assert storage.purge_index_project.call_args_list == [call("orphan-1"), call("orphan-2")]
    assert cleared_before_purge[0] == ["orphan-1", "vector:orphan-1"]


async def test_maintenance_retains_orphaned_index_project_when_projection_cleanup_fails(
    caplog: pytest.LogCaptureFixture,
) -> None:
    storage = _orphan_storage(["orphan-1"])
    gcode_gateway = RecordingGcodeGateway(
        vector_clear_result={"success": False, "error": "qdrant unavailable"}
    )

    with caplog.at_level(logging.WARNING, logger="gobby.code_index.maintenance"):
        await _run_maintenance(_orphan_sweep_context(storage, gcode_gateway))

    storage.purge_index_project.assert_not_called()
    assert gcode_gateway.graph_cleared == ["orphan-1", "vector:orphan-1"]
    assert "orphan-1 projection cleanup failed; retaining for retry" in caplog.text
    assert "qdrant unavailable" in caplog.text


async def test_maintenance_orphan_sweep_skips_when_both_projection_stores_are_disabled() -> None:
    storage = _orphan_storage(["orphan-1"])
    gcode_gateway = RecordingGcodeGateway()

    await _run_maintenance(
        _orphan_sweep_context(storage, gcode_gateway, graph_enabled=False, embedding_enabled=False)
    )

    storage.list_orphaned_index_projects.assert_not_called()
    storage.purge_index_project.assert_not_called()
    assert gcode_gateway.graph_cleared == []
    assert gcode_gateway.dropped_collections == []


async def test_orphan_sweep_clears_vectors_and_keeps_the_row_when_the_graph_is_disabled() -> None:
    """Vector clear needs only the embedding store; the purge waits for both stores."""
    storage = _orphan_storage(["orphan-1"])
    gcode_gateway = RecordingGcodeGateway()

    purged = await _sweep_orphaned_index_projects(
        _orphan_sweep_context(storage, gcode_gateway, graph_enabled=False)
    )

    assert gcode_gateway.graph_cleared == ["vector:orphan-1"], (
        "no graph clear runs while the graph store is disabled"
    )
    assert gcode_gateway.dropped_collections == ["orphan-1"]
    storage.purge_index_project.assert_not_called()
    assert purged == 0


async def test_reconciling_unregistered_selector_purges_the_orphan_in_the_same_pass(
    tmp_path: Path,
) -> None:
    """A vanished path-derived overlay is purged in the pass that drops its selector."""
    project = IndexedProject(
        id="overlay-1",
        root_path=str(tmp_path / "gone-worktree"),
        total_files=1,
        total_symbols=1,
    )
    storage = _orphan_storage([])
    storage.get_registry_project.return_value = (False, False)
    storage.list_indexed_projects.return_value = [project]
    storage.delete_project_index.return_value = {"projects": 1}
    # The pass-opening sweep sees nothing; the selector delete makes overlay-1 an orphan.
    storage.list_orphaned_index_projects.side_effect = [[], ["overlay-1"]]
    gcode_gateway = RecordingGcodeGateway()

    await _run_maintenance(_orphan_sweep_context(storage, gcode_gateway))

    storage.delete_project_index.assert_called_once_with("overlay-1")
    storage.purge_index_project.assert_called_once_with("overlay-1")
    names = [name for name, _args, _kwargs in storage.mock_calls]
    assert names.index("delete_project_index") < names.index("purge_index_project")
    assert gcode_gateway.graph_cleared == ["overlay-1", "vector:overlay-1"]
    assert gcode_gateway.dropped_collections == ["overlay-1"]
    assert gcode_gateway.maintenance_calls == []


def _pin_count(storage: CodeIndexStorage, overlay_project_id: str) -> int:
    row = storage.db.fetchone(
        "SELECT COUNT(*) AS cnt FROM code_overlay_pins WHERE overlay_project_id = %s",
        (overlay_project_id,),
    )
    return int(row["cnt"]) if row else -1


async def test_orphan_sweep_deletes_a_purged_overlays_pins_and_keeps_a_failed_clears(
    code_storage: CodeIndexStorage,
) -> None:
    """A dead overlay's pin rows go once its graph clear succeeded; a failed clear keeps them.

    Pins have no foreign key to the overlay's hub row, so purging that row alone leaves them
    behind, still naming the parent's content version.
    """
    parent_id = str(uuid.uuid4())
    purged_id = str(uuid.uuid4())
    failed_id = str(uuid.uuid4())
    code_storage.upsert_project_stats(
        IndexedProject(id=parent_id, root_path="/tmp/gobby-orphan-pin-parent"),
        mode=IndexWriteMode.OVERLAY,
    )
    code_storage.upsert_file(
        IndexedFile(
            id=IndexedFile.make_id(parent_id, "src/pinned.py", "pinned-hash"),
            project_id=parent_id,
            file_path="src/pinned.py",
            language="python",
            content_hash="pinned-hash",
        ),
        root_path="/tmp/gobby-orphan-pin-parent",
        mode=IndexWriteMode.OVERLAY,
    )
    with code_storage.db.transaction() as conn:
        for overlay_id in (purged_id, failed_id):
            conn.execute("INSERT INTO code_indexed_projects (id) VALUES (%s)", (overlay_id,))
            conn.execute(
                """INSERT INTO code_overlay_pins
                   (machine_id, overlay_project_id, file_path, source_project_id, content_hash)
                   VALUES (%s, %s, %s, %s, %s)""",
                (require_machine_id(), overlay_id, "src/pinned.py", parent_id, "pinned-hash"),
            )
    gcode_gateway = RecordingGcodeGateway(graph_clear_failures=frozenset({failed_id}))

    purged = await _sweep_orphaned_index_projects(
        _orphan_sweep_context(code_storage, gcode_gateway)
    )

    assert purged == 1
    assert code_storage.list_orphaned_index_projects() == [failed_id]
    assert _pin_count(code_storage, failed_id) == 1, (
        "an overlay whose graph clear failed keeps its pins for the retry"
    )
    assert _pin_count(code_storage, purged_id) == 0, (
        "the purged overlay's pin rows are deleted with its hub row"
    )


def _gap_count(storage: CodeIndexStorage, overlay_project_id: str) -> int:
    row = storage.db.fetchone(
        "SELECT COUNT(*) AS cnt FROM code_overlay_pin_gaps WHERE overlay_project_id = %s",
        (overlay_project_id,),
    )
    return int(row["cnt"]) if row else -1


@pytest.mark.parametrize("failing_step", ["vector_clear", "purge"])
async def test_orphan_sweep_converges_after_a_failed_step_following_the_graph_clear(
    code_storage: CodeIndexStorage, failing_step: str
) -> None:
    """A pass whose graph clear succeeded but whose vector clear or purge failed is retried.

    The overlay stays an orphan with its pins still flagged projected; the next pass clears
    it again, purges it and removes its pin and gap rows.
    """
    parent_id = str(uuid.uuid4())
    overlay_id = str(uuid.uuid4())
    code_storage.upsert_project_stats(
        IndexedProject(id=parent_id, root_path="/tmp/gobby-orphan-retry-parent"),
        mode=IndexWriteMode.OVERLAY,
    )
    code_storage.upsert_file(
        IndexedFile(
            id=IndexedFile.make_id(parent_id, "src/pinned.py", "pinned-hash"),
            project_id=parent_id,
            file_path="src/pinned.py",
            language="python",
            content_hash="pinned-hash",
        ),
        root_path="/tmp/gobby-orphan-retry-parent",
        mode=IndexWriteMode.OVERLAY,
    )
    with code_storage.db.transaction() as conn:
        conn.execute("INSERT INTO code_indexed_projects (id) VALUES (%s)", (overlay_id,))
        conn.execute(
            """INSERT INTO code_overlay_pins
               (machine_id, overlay_project_id, file_path, source_project_id, content_hash,
                graph_projected)
               VALUES (%s, %s, %s, %s, %s, true)""",
            (require_machine_id(), overlay_id, "src/pinned.py", parent_id, "pinned-hash"),
        )
        conn.execute(
            """INSERT INTO code_overlay_pin_gaps (machine_id, overlay_project_id, file_path)
               VALUES (%s, %s, %s)""",
            (require_machine_id(), overlay_id, "src/unpinned.py"),
        )
    if failing_step == "vector_clear":
        gateway = RecordingGcodeGateway(
            vector_clear_result={"success": False, "error": "qdrant unavailable"}
        )
        context = _orphan_sweep_context(code_storage, gateway)
        assert await _sweep_orphaned_index_projects(context) == 0
        gateway.vector_clear_result = {"success": True}
    else:
        gateway = RecordingGcodeGateway()
        context = _orphan_sweep_context(code_storage, gateway)
        with patch.object(
            code_storage,
            "purge_index_project",
            side_effect=RuntimeError("purge transaction failed"),
        ):
            assert await _sweep_orphaned_index_projects(context) == 0
    assert gateway.graph_cleared[0] == overlay_id, "the first pass's graph clear ran"
    assert _hub_row_exists(code_storage, overlay_id), "the failed pass keeps the hub row"
    assert _pin_count(code_storage, overlay_id) == 1, "the failed pass keeps the pins"
    assert _gap_count(code_storage, overlay_id) == 1, "the failed pass keeps the gaps"

    purged = await _sweep_orphaned_index_projects(context)

    assert purged == 1
    assert gateway.graph_cleared.count(overlay_id) == 2, "the next pass clears the graph again"
    assert not _hub_row_exists(code_storage, overlay_id), "the next pass purges the hub row"
    assert _pin_count(code_storage, overlay_id) == 0, "the next pass deletes the pin rows"
    assert _gap_count(code_storage, overlay_id) == 0, (
        "the next pass deletes the overlay's gap rows with its pin rows"
    )


_LAUNCH_ENV = {"GOBBY_MANAGED_EXECUTION_BOOTSTRAP": "/tmp/grant.json"}


def _active_registry_project(storage: CodeIndexStorage, root: Path) -> str:
    project_id = str(uuid.uuid4())
    storage.db.execute(
        "INSERT INTO projects (id, name, created_at) VALUES (%s, %s, NOW())",
        (project_id, f"registry-{project_id}"),
    )
    root.mkdir(parents=True)
    _write_project_marker(root, project_id)
    storage.upsert_project_stats(
        IndexedProject(id=project_id, root_path=str(root)), mode=IndexWriteMode.OVERLAY
    )
    return project_id


def _hub_row_exists(storage: CodeIndexStorage, project_id: str) -> bool:
    row = storage.db.fetchone(
        "SELECT 1 AS present FROM code_indexed_projects WHERE id = %s", (project_id,)
    )
    return row is not None


async def test_adopts_graph_ids_unknown_to_hub(
    code_storage: CodeIndexStorage, tmp_path: Path
) -> None:
    """A graph namespace the hub has no row for is adopted, cleared and purged.

    The graph is listed once per pass, inside the first active project's launch. Listed ids
    that are alive (a registry project, a live worktree overlay) are never cleared.
    """
    root = tmp_path / "repo"
    project_id = _active_registry_project(code_storage, root)
    worktree = tmp_path / "worktree"
    worktree.mkdir()
    overlay_id = code_index_id_for_root(worktree)
    code_storage.upsert_project_stats(
        IndexedProject(id=overlay_id, root_path=str(worktree)), mode=IndexWriteMode.OVERLAY
    )
    unknown_id = str(uuid.uuid4())
    gcode_gateway = RecordingGcodeGateway(graph_project_ids=[project_id, overlay_id, unknown_id])

    await _run_maintenance(_orphan_sweep_context(code_storage, gcode_gateway))

    assert unknown_id in gcode_gateway.graph_cleared, (
        "a graph project id unknown to the hub is cleared in the pass that lists it"
    )
    assert gcode_gateway.graph_projects_calls == [(root, _LAUNCH_ENV)]
    assert gcode_gateway.rootless_graph_projects_calls == []
    assert project_id not in gcode_gateway.graph_cleared
    assert overlay_id not in gcode_gateway.graph_cleared
    assert gcode_gateway.dropped_collections == [unknown_id]
    assert not _hub_row_exists(code_storage, unknown_id), (
        "the adopted row is purged after its clear"
    )
    assert code_storage.get_project_stats(overlay_id) is not None


@pytest.mark.asyncio
@pytest.mark.parametrize("target_kind", ["live_overlay", "stale_selector", "deleted_registry"])
async def test_adopts_unknown_graph_id_with_only_a_rootless_listing_target(
    code_storage: CodeIndexStorage, tmp_path: Path, target_kind: str
) -> None:
    root = tmp_path / "root"
    if target_kind == "live_overlay":
        _live_registry_row(code_storage)  # the overlay's parent project
        root.mkdir()
        target_id = code_index_id_for_root(root)
    else:
        target_id = str(uuid.uuid4())
        code_storage.db.execute(
            """INSERT INTO projects (id, name, created_at, deleted_at)
               VALUES (%s, %s, NOW(), CASE WHEN %s THEN NOW() END)""",
            (target_id, f"registry-{target_id}", target_kind == "deleted_registry"),
        )
    if target_kind != "deleted_registry":
        code_storage.upsert_project_stats(
            IndexedProject(id=target_id, root_path=str(root)), mode=IndexWriteMode.OVERLAY
        )
    unknown_id = str(uuid.uuid4())
    gateway = RecordingGcodeGateway(graph_project_ids=[unknown_id])

    await _run_maintenance(_orphan_sweep_context(code_storage, gateway))

    assert gateway.rootless_graph_projects_calls == [(target_id, _LAUNCH_ENV)]
    assert gateway.graph_projects_calls == []
    assert gateway.maintenance_calls == []
    assert unknown_id in gateway.graph_cleared
    assert gateway.dropped_collections == [unknown_id]
    assert not _hub_row_exists(code_storage, unknown_id)


def _soft_deleted_listing_target(storage: CodeIndexStorage, project_id: str) -> str:
    storage.db.execute(
        "INSERT INTO projects (id, name, created_at, deleted_at) VALUES (%s, %s, NOW(), NOW())",
        (project_id, f"registry-{project_id}"),
    )
    return project_id


class _RecordingListingLaunchFactory(DummyLaunchFactory):
    def __init__(self, errors: dict[str, Exception] | None = None) -> None:
        self.errors = errors or {}
        self.calls: list[tuple[str, float]] = []

    def open(
        self,
        project_id: str,
        *,
        timeout_seconds: float,
        code_overlay_project_id: str | None = None,
    ) -> AbstractContextManager[ManagedLaunch]:
        self.calls.append((project_id, timeout_seconds))
        if project_id in self.errors:
            raise self.errors[project_id]
        return super().open(
            project_id,
            timeout_seconds=timeout_seconds,
            code_overlay_project_id=code_overlay_project_id,
        )


@pytest.mark.asyncio
async def test_rootless_listing_excludes_the_active_project_after_reindex_error(
    code_storage: CodeIndexStorage, tmp_path: Path
) -> None:
    root = tmp_path / "repo"
    active_id = _active_registry_project(code_storage, root)
    target_id = _soft_deleted_listing_target(code_storage, str(uuid.UUID(int=2**128 - 1)))
    gateway = RecordingGcodeGateway(maintenance_exception=RuntimeError("reindex did not start"))
    factory = _RecordingListingLaunchFactory()
    context = _orphan_sweep_context(code_storage, gateway)
    context.launch_factory = factory

    await _run_maintenance(context)

    assert factory.calls == [(active_id, 900), (target_id, 60)]
    assert gateway.rootless_graph_projects_calls == [(target_id, _LAUNCH_ENV)]


@pytest.mark.asyncio
async def test_rootless_listing_tries_the_next_target_when_the_first_launch_fails(
    code_storage: CodeIndexStorage,
) -> None:
    refused, admitted = sorted(str(uuid.uuid4()) for _ in range(2))
    for project_id in (refused, admitted):
        _soft_deleted_listing_target(code_storage, project_id)
    gateway = RecordingGcodeGateway()
    factory = _RecordingListingLaunchFactory({refused: RuntimeError("candidate grant refused")})
    context = _orphan_sweep_context(code_storage, gateway)
    context.launch_factory = factory

    await _run_maintenance(context)

    assert factory.calls == [(refused, 60), (admitted, 60)]
    assert gateway.rootless_graph_projects_calls == [(admitted, _LAUNCH_ENV)]


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("outcome", "expected_backoff"),
    [("blocked", 10.0), ("success", 0.0), ("unavailable", 20.0), ("inconclusive", 10.0)],
)
async def test_rootless_listing_honors_and_resolves_the_breaker_probe(
    code_storage: CodeIndexStorage, outcome: str, expected_backoff: float
) -> None:
    target_id = _soft_deleted_listing_target(code_storage, str(uuid.uuid4()))
    errors: dict[str, Exception] = {}
    if outcome == "unavailable":
        errors[target_id] = GcodeDaemonConfigUnavailableError(
            ("gcode", "graph", "projects"), 1, DAEMON_CONFIG_STDERR
        )
    elif outcome == "inconclusive":
        errors[target_id] = RuntimeError("candidate grant refused")
    gateway = RecordingGcodeGateway()
    factory = _RecordingListingLaunchFactory(errors)
    context = _orphan_sweep_context(code_storage, gateway)
    now = 0.0
    breaker = SyncCircuitBreaker(
        name="test",
        probe_target="daemon config",
        operation="maintenance",
        failure_threshold=1,
        base_backoff_seconds=10.0,
        monotonic=lambda: now,
    )
    breaker.record_failure()
    if outcome != "blocked":
        now = 10.0
    lister = _RecordingNamespaceLister([])
    context.launch_factory = factory
    context.daemon_config_breaker = breaker
    context.graph_namespace_lister = lister

    await _run_maintenance(context)

    assert factory.calls == ([] if outcome == "blocked" else [(target_id, 60)])
    assert lister.calls == (0 if outcome == "success" else 1), (
        "only an admitted listing keeps the daemon from listing the namespaces itself"
    )
    assert breaker.state is (BreakerState.CLOSED if outcome == "success" else BreakerState.OPEN)
    assert breaker.retry_after_seconds() == expected_backoff
    assert gateway.rootless_graph_projects_calls == (
        [(target_id, _LAUNCH_ENV)] if outcome == "success" else []
    )


@pytest.mark.asyncio
async def test_graph_discovery_without_an_admitted_target_adopts_unknown_namespace(
    code_storage: CodeIndexStorage,
) -> None:
    unknown_id = str(uuid.uuid4())
    _live_registry_row(code_storage)
    gateway = RecordingGcodeGateway(graph_project_ids=[unknown_id])
    factory = _RecordingListingLaunchFactory()
    lister = _RecordingNamespaceLister([unknown_id])
    context = _orphan_sweep_context(code_storage, gateway)
    context.launch_factory = factory
    context.graph_namespace_lister = lister

    await _run_maintenance(context)

    assert lister.calls == 1, "the daemon lists the namespaces itself"
    assert all(project_id for project_id, _ in factory.calls), "no project-less gcode launch"
    assert gateway.rootless_graph_projects_calls == []
    assert gateway.graph_projects_calls == []
    assert gateway.graph_cleared == [unknown_id, f"vector:{unknown_id}"]
    assert gateway.dropped_collections == [unknown_id]
    assert not _hub_row_exists(code_storage, unknown_id)


@pytest.mark.asyncio
async def test_failed_daemon_namespace_listing_adopts_nothing(
    code_storage: CodeIndexStorage, caplog: pytest.LogCaptureFixture
) -> None:
    _live_registry_row(code_storage)
    gateway = RecordingGcodeGateway(graph_project_ids=[str(uuid.uuid4())])
    lister = _RecordingNamespaceLister(ConnectionError("graph store down"))
    context = _orphan_sweep_context(code_storage, gateway)
    context.graph_namespace_lister = lister

    with caplog.at_level(logging.WARNING, logger="gobby.code_index.maintenance"):
        await _run_maintenance(context)

    assert lister.calls == 1
    assert gateway.graph_cleared == []
    assert gateway.dropped_collections == []
    assert "graph store down" in caplog.text


@pytest.mark.asyncio
async def test_every_refused_listing_launch_falls_back_to_the_daemon_listing(
    code_storage: CodeIndexStorage,
) -> None:
    first, second = sorted(str(uuid.uuid4()) for _ in range(2))
    for project_id in (first, second):
        _soft_deleted_listing_target(code_storage, project_id)
    unknown_id = str(uuid.uuid4())
    gateway = RecordingGcodeGateway(graph_project_ids=[unknown_id])
    factory = _RecordingListingLaunchFactory(
        {
            first: RuntimeError("candidate grant refused"),
            second: RuntimeError("candidate grant refused"),
        }
    )
    lister = _RecordingNamespaceLister([unknown_id])
    context = _orphan_sweep_context(code_storage, gateway)
    context.launch_factory = factory
    context.graph_namespace_lister = lister

    await _run_maintenance(context)

    assert factory.calls == [(first, 60), (second, 60), (unknown_id, 60)], (
        "both listing launches are refused, then the adopted orphan is swept"
    )
    assert gateway.rootless_graph_projects_calls == []
    assert lister.calls == 1, "no launch was admitted, so the daemon lists the namespaces"
    assert gateway.graph_cleared == [unknown_id, f"vector:{unknown_id}"]
    assert gateway.dropped_collections == [unknown_id]
    assert not _hub_row_exists(code_storage, unknown_id)


@pytest.mark.asyncio
async def test_empty_registry_adopts_and_clears_nothing(code_storage: CodeIndexStorage) -> None:
    seeded = code_storage.db.fetchall("SELECT id::text AS id FROM projects")
    assert {row["id"] for row in seeded} <= CHECKOUT_FREE_PROJECT_IDS, (
        "a fresh hub holds only its seeded system projects"
    )
    unknown_id = str(uuid.uuid4())
    gateway = RecordingGcodeGateway(graph_project_ids=[unknown_id])
    lister = _RecordingNamespaceLister([unknown_id])
    context = _orphan_sweep_context(code_storage, gateway)
    context.graph_namespace_lister = lister

    await _run_maintenance(context)

    assert lister.calls == 1, "the graph store does hold a namespace"
    assert gateway.graph_cleared == []
    assert gateway.dropped_collections == []
    assert not _hub_row_exists(code_storage, unknown_id)


class _RecordingNamespaceLister:
    def __init__(self, outcome: list[str] | Exception) -> None:
        self.outcome = outcome
        self.calls = 0

    async def __call__(self) -> list[str]:
        self.calls += 1
        if isinstance(self.outcome, Exception):
            raise self.outcome
        return list(self.outcome)


def _live_registry_row(storage: CodeIndexStorage) -> str:
    project_id = str(uuid.uuid4())
    storage.db.execute(
        "INSERT INTO projects (id, name, created_at) VALUES (%s, %s, NOW())",
        (project_id, f"registry-{project_id}"),
    )
    return project_id


class _ListingFailsGcodeGateway(RecordingGcodeGateway):
    async def graph_projects(
        self, project_root: Path, *, env: dict[str, str] | None = None
    ) -> list[str]:
        self.graph_projects_calls.append((project_root, env))
        raise RuntimeError("unrecognized subcommand 'projects'")

    async def graph_projects_for_id(
        self, project_id: str, *, env: dict[str, str] | None = None
    ) -> list[str]:
        self.rootless_graph_projects_calls.append((project_id, env))
        raise RuntimeError("graph namespace query failed")


@pytest.mark.asyncio
async def test_rootless_listing_failure_does_not_try_another_listing(
    code_storage: CodeIndexStorage, caplog: pytest.LogCaptureFixture
) -> None:
    first, second = sorted(str(uuid.uuid4()) for _ in range(2))
    for project_id in (first, second):
        _soft_deleted_listing_target(code_storage, project_id)
    gateway = _ListingFailsGcodeGateway()
    factory = _RecordingListingLaunchFactory()
    lister = _RecordingNamespaceLister([str(uuid.uuid4())])
    context = _orphan_sweep_context(code_storage, gateway)
    context.launch_factory = factory
    context.graph_namespace_lister = lister

    with caplog.at_level(logging.WARNING, logger="gobby.code_index.maintenance"):
        await _run_maintenance(context)

    assert factory.calls == [(first, 60)]
    assert gateway.rootless_graph_projects_calls == [(first, _LAUNCH_ENV)]
    assert lister.calls == 0, "an admitted listing that fails stays fail-closed"
    assert gateway.graph_cleared == []
    assert "graph namespace query failed" in caplog.text


async def test_graph_listing_failure_adopts_nothing_and_keeps_the_reindex_healthy(
    code_storage: CodeIndexStorage, tmp_path: Path, caplog: pytest.LogCaptureFixture
) -> None:
    """A gcode without the listing costs one warning; the reindex and its breaker are untouched."""
    root = tmp_path / "repo"
    _active_registry_project(code_storage, root)
    _soft_deleted_listing_target(code_storage, str(uuid.uuid4()))
    gcode_gateway = _ListingFailsGcodeGateway()
    context = _orphan_sweep_context(code_storage, gcode_gateway)

    with caplog.at_level(logging.WARNING, logger="gobby.code_index.maintenance"):
        await _run_maintenance(context)

    assert gcode_gateway.maintenance_calls == [(root, 900)]
    assert gcode_gateway.graph_projects_calls == [(root, _LAUNCH_ENV)]
    assert gcode_gateway.rootless_graph_projects_calls == []
    assert context.daemon_config_breaker.state is BreakerState.CLOSED
    assert gcode_gateway.graph_cleared == []
    assert code_storage.list_orphaned_index_projects() == []
    assert "Listing code-index graph projects failed" in caplog.text
    assert "Maintenance reindex failed" not in caplog.text


async def test_adopted_graph_id_is_purged_only_after_its_graph_clear_succeeds(
    code_storage: CodeIndexStorage, tmp_path: Path
) -> None:
    """A failed clear keeps the adopted hub row, so the next pass retries and then purges it."""
    project_id = _active_registry_project(code_storage, tmp_path / "repo")
    failing_id = str(uuid.uuid4())
    cleared_id = str(uuid.uuid4())
    first = RecordingGcodeGateway(
        graph_project_ids=[project_id, failing_id, cleared_id],
        graph_clear_failures=frozenset({failing_id}),
    )

    await _run_maintenance(_orphan_sweep_context(code_storage, first))

    assert cleared_id in first.graph_cleared, "the unknown id whose clear succeeds is cleared"
    assert failing_id in first.graph_cleared
    assert not _hub_row_exists(code_storage, cleared_id)
    assert code_storage.list_orphaned_index_projects() == [failing_id], (
        "an adopted id whose graph clear failed keeps its hub row for the retry"
    )

    second = RecordingGcodeGateway(graph_project_ids=[project_id, failing_id])
    await _run_maintenance(_orphan_sweep_context(code_storage, second))

    assert failing_id in second.graph_cleared
    assert code_storage.list_orphaned_index_projects() == []


async def test_dead_root_overlay_loses_selector_and_graph_with_embeddings_disabled(
    code_storage: CodeIndexStorage, tmp_path: Path
) -> None:
    """A gone worktree's selector is dropped and its graph cleared though vectors are off.

    The hub row stays (its vectors were never cleared), so a later pass can finish the purge.
    """
    gone = tmp_path / "gone-worktree"
    overlay_id = code_index_id_for_root(gone)
    code_storage.upsert_project_stats(
        IndexedProject(id=overlay_id, root_path=str(gone)), mode=IndexWriteMode.OVERLAY
    )
    gcode_gateway = RecordingGcodeGateway()
    context = _orphan_sweep_context(code_storage, gcode_gateway, embedding_enabled=False)

    await _run_maintenance(context)
    await _run_maintenance(context)

    assert code_storage.get_project_stats(overlay_id) is None
    assert overlay_id in gcode_gateway.graph_cleared, (
        "the dead overlay's graph namespace is cleared with embeddings disabled"
    )
    assert [entry for entry in gcode_gateway.graph_cleared if entry.startswith("vector:")] == []
    assert code_storage.list_orphaned_index_projects() == [overlay_id]


async def test_orphan_sweep_clears_graph_when_embeddings_disabled() -> None:
    """Graph clear needs only the graph store; the purge waits for both stores."""
    storage = _orphan_storage(["orphan-1"])
    gcode_gateway = RecordingGcodeGateway()

    purged = await _sweep_orphaned_index_projects(
        _orphan_sweep_context(storage, gcode_gateway, embedding_enabled=False)
    )

    assert gcode_gateway.graph_cleared == ["orphan-1"], (
        "the orphan's graph is cleared while the embedding store is disabled"
    )
    assert gcode_gateway.dropped_collections == []
    storage.purge_index_project.assert_not_called()
    assert purged == 0


async def test_reconcile_keeps_selector_when_graph_clear_reports_failure(
    code_storage: CodeIndexStorage, tmp_path: Path
) -> None:
    """A graph clear that answers success=false leaves the selector and records the retry."""
    project_id = str(uuid.uuid4())
    code_storage.db.execute(
        "INSERT INTO projects (id, name, created_at, deleted_at) VALUES (%s, %s, NOW(), NOW())",
        (project_id, f"deleted-{project_id}"),
    )
    code_storage.upsert_project_stats(
        IndexedProject(id=project_id, root_path=str(tmp_path / "deleted-project")),
        mode=IndexWriteMode.OVERLAY,
    )
    gcode_gateway = RecordingGcodeGateway(
        graph_clear_result={"success": False, "error": "graph clear failed"}
    )

    await _run_maintenance(_orphan_sweep_context(code_storage, gcode_gateway))

    assert gcode_gateway.graph_cleared[:1] == [project_id]
    assert code_storage.get_project_stats(project_id) is not None, (
        "a failed graph clear keeps the selector, so a later pass retries the clear"
    )
    pending = code_storage.list_projection_cleanup_pending(100)
    assert [(marker.project_id, marker.store) for marker in pending] == [(project_id, "graph")]


async def test_summary_updates_are_concurrency_limited() -> None:
    """Summary DB writes stay bounded even when a batch contains many updates."""
    lock = threading.Lock()
    active = 0
    max_active = 0
    all_slots_busy = threading.Event()
    release_updates = threading.Event()
    waits_completed: list[bool] = []

    def update_symbol_summary(_symbol_id: str, _content_hash: str, _summary: str) -> None:
        nonlocal active, max_active
        with lock:
            active += 1
            max_active = max(max_active, active)
            if active == 4:
                all_slots_busy.set()
        try:
            waits_completed.append(release_updates.wait(timeout=1))
        finally:
            with lock:
                active -= 1

    context: _MaintenanceContext = SimpleNamespace(
        storage=SimpleNamespace(update_symbol_summary=update_symbol_summary),
        clear_graph=AsyncMock(return_value={"success": True}),
        gcode_gateway=None,
        config=SimpleNamespace(graph_enabled=True, embedding_enabled=True),
        run_db=asyncio.to_thread,
    )
    results = {f"sym-{index}": f"summary-{index}" for index in range(12)}
    content_hashes = {symbol_id: f"hash-{index}" for index, symbol_id in enumerate(results)}

    update_task = asyncio.create_task(
        _update_symbol_summaries(
            cast(CodeIndexContext, context),
            results,
            content_hashes,
        )
    )
    assert await asyncio.to_thread(all_slots_busy.wait, 1)
    release_updates.set()
    await update_task

    assert max_active <= 4
    assert all(waits_completed)


@pytest.mark.asyncio
async def test_summarize_unsummarized_marks_failures_and_logs_aggregate(
    caplog: pytest.LogCaptureFixture,
    tmp_path: Path,
) -> None:
    """Failed summary generations are cooled off with one aggregate warning."""
    source = tmp_path / "src" / "app.py"
    source.parent.mkdir()
    source.write_text("def ok():\n    return 1\n\ndef fail():\n    return 2\n", encoding="utf-8")
    symbols = [
        SimpleNamespace(
            id="sym-ok",
            file_path="src/app.py",
            line_start=1,
            line_end=2,
            content_hash="hash-ok",
        ),
        SimpleNamespace(
            id="sym-fail",
            file_path="src/app.py",
            line_start=4,
            line_end=5,
            content_hash="hash-fail",
        ),
        SimpleNamespace(
            id="sym-missing",
            file_path="src/missing.py",
            line_start=1,
            line_end=1,
            content_hash="hash-missing",
        ),
    ]
    attempts: list[list[tuple[str, str]]] = []
    updates: dict[str, tuple[str, str]] = {}

    class Storage:
        def get_unsummarized_symbols(self, _project_id: str, limit: int) -> list[Any]:
            return symbols[:limit]

        def mark_symbol_summaries_attempted(self, symbols: list[tuple[str, str]]) -> int:
            attempts.append(symbols)
            return len(symbols)

        def update_symbol_summary(self, symbol_id: str, content_hash: str, summary: str) -> bool:
            updates[symbol_id] = (content_hash, summary)
            return True

    class Summarizer:
        async def summarize_batch(
            self,
            batch: list[Any],
            read_source: Callable[[Any], str | None],
        ) -> dict[str, str]:
            assert {symbol.id for symbol in batch if read_source(symbol)} == {
                "sym-ok",
                "sym-fail",
            }
            return {"sym-ok": "Returns one."}

    async def run_db(func: Callable[..., T], *args: Any, **kwargs: Any) -> T:
        return func(*args, **kwargs)

    context: _MaintenanceContext = SimpleNamespace(
        storage=Storage(),
        clear_graph=AsyncMock(return_value={"success": True}),
        gcode_gateway=None,
        config=SimpleNamespace(graph_enabled=True, embedding_enabled=True),
        run_db=run_db,
        graph_namespace_lister=None,
    )

    with caplog.at_level(logging.WARNING, logger="gobby.code_index.maintenance"):
        await _summarize_unsummarized(
            cast(CodeIndexContext, context),
            SimpleNamespace(id="proj-1", root_path=str(tmp_path)),
            Summarizer(),  # type: ignore[arg-type]
            batch_size=3,
        )

    assert attempts == [[("sym-fail", "hash-fail")]]
    assert updates == {"sym-ok": ("hash-ok", "Returns one.")}
    assert "Summary generation failed for 1/2 symbol(s) in project proj-1" in caplog.text


@pytest.mark.asyncio
async def test_summary_update_logs_per_symbol_failures(caplog: pytest.LogCaptureFixture) -> None:
    """One summary write failure does not cancel the rest of the batch."""
    updated: list[str] = []

    def update_symbol_summary(symbol_id: str, _content_hash: str, _summary: str) -> None:
        updated.append(symbol_id)
        if symbol_id == "sym-bad":
            raise RuntimeError("write failed")

    async def run_db(func: Callable[..., T], *args: Any, **kwargs: Any) -> T:
        return func(*args, **kwargs)

    context: _MaintenanceContext = SimpleNamespace(
        storage=SimpleNamespace(update_symbol_summary=update_symbol_summary),
        clear_graph=AsyncMock(return_value={"success": True}),
        gcode_gateway=None,
        config=SimpleNamespace(graph_enabled=True, embedding_enabled=True),
        run_db=run_db,
        graph_namespace_lister=None,
    )

    with caplog.at_level(logging.WARNING, logger="gobby.code_index.maintenance"):
        await _update_symbol_summaries(
            cast(CodeIndexContext, context),
            {"sym-ok": "ok", "sym-bad": "bad", "sym-later": "later"},
            {"sym-ok": "hash-ok", "sym-bad": "hash-bad", "sym-later": "hash-later"},
        )

    assert set(updated) == {"sym-ok", "sym-bad", "sym-later"}
    assert "Failed to persist summary for symbol sym-bad: write failed" in caplog.text


class RecordingCommunityLabeler:
    def __init__(self) -> None:
        self.calls: list[tuple[str, Any, Any, Any]] = []

    async def label_batch(
        self, project_id: str, communities: Any, *, storage: Any, run_db: Any
    ) -> dict[int, Any]:
        self.calls.append((project_id, communities, storage, run_db))
        return {}


async def test_maintenance_labels_unlabeled_communities(tmp_path: Path) -> None:
    root = tmp_path / "repo"
    root.mkdir()
    project = IndexedProject(
        id="proj-labels",
        root_path=str(root),
        total_files=1,
        total_symbols=1,
    )
    communities = [SimpleNamespace(community_id=7, member_signature="0000000000000007")]
    storage = MagicMock()
    storage.get_registry_project.return_value = (True, False)
    storage.list_projection_cleanup_pending.return_value = []
    storage.list_indexed_projects.return_value = [project]
    storage.get_unsummarized_symbols.return_value = []
    storage.get_unlabeled_communities.return_value = communities
    gateway = RecordingGcodeGateway(
        maintenance_result=_gcode_result(
            ("/tmp/gcode", "index", "--project", str(root), "--skip-if-locked")
        )
    )
    _write_project_marker(root, "proj-labels")
    labeler = RecordingCommunityLabeler()

    async def run_db(func: Callable[..., T], *args: Any, **kwargs: Any) -> T:
        return func(*args, **kwargs)

    context: _MaintenanceContext = SimpleNamespace(
        storage=storage,
        clear_graph=AsyncMock(return_value={"success": True}),
        gcode_gateway=gateway,
        launch_factory=DummyLaunchFactory(),
        daemon_config_breaker=SyncCircuitBreaker(
            name="test",
            probe_target="daemon config",
            operation="maintenance",
        ),
        config=SimpleNamespace(
            graph_enabled=True,
            embedding_enabled=True,
            maintenance_index_timeout_seconds=900,
        ),
        run_db=run_db,
        graph_namespace_lister=None,
    )

    await _run_maintenance(
        cast(CodeIndexContext, context),
        summarizer=cast(Any, SimpleNamespace(summarize_batch=AsyncMock())),
        community_labeler=cast(Any, labeler),
        community_label_batch_size=3,
    )

    storage.get_unlabeled_communities.assert_called_once_with("proj-labels", limit=3)
    assert labeler.calls == [("proj-labels", communities, storage, run_db)]
    call_names = [name for name, _args, _kwargs in storage.mock_calls]
    assert call_names.index("get_unsummarized_symbols") < call_names.index(
        "get_unlabeled_communities"
    )
