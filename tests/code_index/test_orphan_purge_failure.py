"""One orphan's failed purge is logged and counted, and the sweep and the pass go on."""

from __future__ import annotations

import json
import logging
import uuid
from pathlib import Path
from unittest.mock import call, patch

import pytest

from gobby.code_index.gcode_errors import GcodeProjectNoLongerOrphanedError
from gobby.code_index.maintenance import _run_maintenance, _sweep_orphaned_index_projects
from gobby.code_index.storage import CodeIndexStorage
from tests.code_index.test_code_index_maintenance import (
    RecordingGcodeGateway,
    _active_registry_project,
    _hub_row_exists,
    _orphan_storage,
    _orphan_sweep_context,
)

pytestmark = [pytest.mark.unit, pytest.mark.usefixtures("isolate_maintenance_logs")]

_PURGED_COUNTS = {
    "files": 1,
    "symbols": 2,
    "calls": 0,
    "content_chunks": 0,
    "imports": 0,
    "projects": 1,
}


def _maintenance_log_records(home: Path) -> list[dict[str, object]]:
    log_file = home / ".gobby" / "logs" / "code-index-maintenance.log"
    if not log_file.exists():
        return []
    return [json.loads(line) for line in log_file.read_text().splitlines() if line]


@pytest.mark.parametrize("store", ["graph", "vector"])
async def test_orphan_sweep_skips_a_typed_clear_refusal(
    store: str, caplog: pytest.LogCaptureFixture
) -> None:
    storage = _orphan_storage(["orphan-1"])
    gateway = RecordingGcodeGateway()
    error = GcodeProjectNoLongerOrphanedError(
        ["gcode", store, "clear"], 1, '{"error":"code_project_no_longer_orphaned"}'
    )

    with (
        caplog.at_level(logging.INFO),
        patch.object(gateway, f"{store}_clear", side_effect=error) as clear,
    ):
        purged = await _sweep_orphaned_index_projects(_orphan_sweep_context(storage, gateway))

    clear_call = clear.await_args
    assert clear_call is not None
    assert clear_call.kwargs["orphan_only"] is True
    assert purged == 0
    storage.purge_index_project.assert_not_called()
    assert gateway.graph_cleared == (["orphan-1"] if store == "vector" else [])
    assert "came back alive; clear refused" in caplog.text
    assert "retaining for retry" not in caplog.text


async def test_one_orphans_purge_failure_is_logged_and_the_sweep_continues(
    isolate_maintenance_logs: Path,
) -> None:
    """The first orphan's purge raises; the second orphan is still cleared and purged."""
    storage = _orphan_storage(["orphan-1", "orphan-2"])
    storage.purge_index_project.side_effect = [
        RuntimeError("purge transaction failed"),
        dict(_PURGED_COUNTS),
    ]
    gateway = RecordingGcodeGateway()

    escaped: RuntimeError | None = None
    purged = -1
    try:
        purged = await _sweep_orphaned_index_projects(_orphan_sweep_context(storage, gateway))
    except RuntimeError as error:
        escaped = error

    assert escaped is None, f"one orphan's purge failure escaped the sweep: {escaped!r}"
    assert storage.purge_index_project.call_args_list == [call("orphan-1"), call("orphan-2")]
    assert gateway.graph_cleared == ["orphan-1", "vector:orphan-1", "orphan-2", "vector:orphan-2"]
    assert purged == 1, "the orphan after the failed one is purged"
    failures = [
        record
        for record in _maintenance_log_records(isolate_maintenance_logs)
        if record.get("project_id") == "orphan-1"
    ]
    assert len(failures) == 1, "the failed purge leaves one maintenance-log record"
    assert failures[0]["status"] == "failed"
    assert failures[0]["exception_type"] == "RuntimeError"
    assert failures[0]["exception_message"] == "purge transaction failed"


async def test_orphan_sweep_counts_every_failed_orphan_in_its_report(
    caplog: pytest.LogCaptureFixture,
) -> None:
    """A failed graph clear and a failed purge are both counted in the sweep's warning."""
    storage = _orphan_storage(["orphan-1", "orphan-2", "orphan-3"])
    storage.purge_index_project.side_effect = [
        RuntimeError("purge transaction failed"),
        dict(_PURGED_COUNTS),
    ]
    gateway = RecordingGcodeGateway(graph_clear_failures=frozenset({"orphan-1"}))

    escaped: RuntimeError | None = None
    purged = -1
    with caplog.at_level(logging.WARNING, logger="gobby.code_index.maintenance"):
        try:
            purged = await _sweep_orphaned_index_projects(_orphan_sweep_context(storage, gateway))
        except RuntimeError as error:
            escaped = error

    assert escaped is None, f"one orphan's purge failure escaped the sweep: {escaped!r}"
    assert purged == 1
    reports = [
        record.getMessage()
        for record in caplog.records
        if record.levelno == logging.WARNING
        and "2 orphaned code-index project(s) failed" in record.getMessage()
    ]
    assert reports, "the sweep reports how many orphans failed this pass"


async def test_an_orphans_purge_failure_leaves_the_maintenance_pass_running(
    code_storage: CodeIndexStorage, tmp_path: Path
) -> None:
    """The pass still reindexes the active project and keeps the failed orphan for retry."""
    root = tmp_path / "repo"
    _active_registry_project(code_storage, root)
    orphan_id = str(uuid.uuid4())
    code_storage.db.execute("INSERT INTO code_indexed_projects (id) VALUES (%s)", (orphan_id,))
    gateway = RecordingGcodeGateway()
    context = _orphan_sweep_context(code_storage, gateway)

    escaped: RuntimeError | None = None
    with patch.object(
        code_storage,
        "purge_index_project",
        side_effect=RuntimeError("purge transaction failed"),
    ):
        try:
            await _run_maintenance(context)
        except RuntimeError as error:
            escaped = error

    assert escaped is None, f"an orphan's purge failure aborted the pass: {escaped!r}"
    assert gateway.maintenance_calls == [(root, 900)], "the pass reindexes the active project"
    assert orphan_id in gateway.graph_cleared
    assert _hub_row_exists(code_storage, orphan_id), "the failed orphan keeps its hub row"
