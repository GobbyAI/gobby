"""Storage coverage for compact identity ownership reconciliation."""

from __future__ import annotations

import json
import threading
import time
from collections.abc import Iterator
from typing import Any
from unittest.mock import MagicMock, patch

import pytest

from gobby.sessions.compact_identity import (
    MAX_COMPACT_CONTINUATION_CANDIDATES,
    resolve_compact_continuation,
)
from gobby.storage import session_activity
from gobby.storage.hub.protocol import HubDatabase, SessionRegistration
from gobby.storage.session_activity import (
    ProviderIdentityRebind,
    SessionActivityResolution,
    reconcile_compact_session_activity,
)
from gobby.storage.sessions import SessionManager
from tests.fixtures.postgres import TEST_MACHINE_ID_PREFIX

LOCAL_MACHINE_ID = f"{TEST_MACHINE_ID_PREFIX}000000000006"


@pytest.fixture(autouse=True)
def _local_machine_identity() -> Iterator[None]:
    with patch("gobby.utils.machine_id._cached_machine_id", LOCAL_MACHINE_ID):
        yield


TERMINAL_CONTEXT = {
    "gobby_terminal_id": "%214",
    "socket_path": "/tmp/terminal-compact-test",
    "parent_pid": 25098,
    "parent_create_time": 1785221537.612984,
}


def _register(
    manager: SessionManager,
    *,
    project_id: str,
    external_id: str,
    terminal_context: dict[str, Any] | None = None,
) -> str:
    return manager.register_session(
        external_id=external_id,
        machine_id=LOCAL_MACHINE_ID,
        source="claude",
        project_id=project_id,
        terminal_context=terminal_context or dict(TERMINAL_CONTEXT),
    )


def _mark_compact(
    db: HubDatabase,
    session_id: str,
    *,
    message_count: int = 0,
    status: str = "expired",
) -> None:
    db.execute(
        """
        UPDATE sessions
        SET status = %s,
            message_count = %s
        WHERE id = %s
        """,
        (status, message_count, session_id),
    )
    db.execute(
        """
        INSERT INTO session_variables (session_id, variables)
        VALUES (%s, %s::jsonb)
        ON CONFLICT (session_id)
        DO UPDATE SET variables = EXCLUDED.variables
        """,
        (session_id, json.dumps({"handoff_source": "compact"})),
    )


def test_explicit_compact_activity_restores_canonical_row_and_deletes_empty_ghost(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
) -> None:
    manager = SessionManager(temp_db)
    canonical_id = _register(
        manager,
        project_id=sample_project["id"],
        external_id="canonical-provider-id",
    )
    ghost_id = _register(
        manager,
        project_id=sample_project["id"],
        external_id="observed-ghost-id",
    )
    _mark_compact(temp_db, canonical_id, message_count=1838)

    resolution = reconcile_compact_session_activity(manager, canonical_id)

    assert resolution.success
    assert resolution.session is not None
    assert resolution.session.id == canonical_id
    stored = manager.get(canonical_id)
    assert stored is not None
    assert resolution.session.ref == stored.ref
    assert resolution.session.status == "active"
    assert resolution.deleted_ghost_ids == (ghost_id,)
    assert manager.get(ghost_id) is None

    restarted_manager = SessionManager(temp_db)
    restarted = restarted_manager.find_by_external_id(
        "canonical-provider-id",
        sample_project["id"],
        "claude",
    )
    assert restarted is not None
    assert restarted.id == canonical_id
    assert restarted.ref == resolution.session.ref


def test_compact_reconciliation_preserves_ghost_when_owner_update_loses_race(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    manager = SessionManager(temp_db)
    canonical_id = _register(
        manager,
        project_id=sample_project["id"],
        external_id="canonical-raced-id",
    )
    ghost_id = _register(
        manager,
        project_id=sample_project["id"],
        external_id="observed-raced-ghost-id",
    )
    _mark_compact(temp_db, canonical_id, message_count=1838)
    monkeypatch.setattr(session_activity, "_updated_once", lambda cursor: False)

    resolution = reconcile_compact_session_activity(manager, canonical_id)

    assert resolution.error_code == "session_deleted"
    assert manager.get(ghost_id) is not None


def test_compact_reconciliation_ignores_post_commit_notification_failure(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
) -> None:
    manager = SessionManager(temp_db)
    canonical_id = _register(
        manager,
        project_id=sample_project["id"],
        external_id="canonical-notify-id",
    )
    ghost_id = _register(
        manager,
        project_id=sample_project["id"],
        external_id="observed-notify-ghost-id",
    )
    _mark_compact(temp_db, canonical_id, message_count=1838)
    caplog.set_level("WARNING", logger="gobby.storage.session_activity")

    def fail_notification(event: str, session_id: str) -> None:
        raise RuntimeError(f"{event}:{session_id}")

    monkeypatch.setattr(manager, "_notify_session_change", fail_notification)

    resolution = reconcile_compact_session_activity(manager, canonical_id)

    assert resolution.success
    assert resolution.deleted_ghost_ids == (ghost_id,)
    assert manager.get(ghost_id) is None
    assert "Session change notification failed" in caplog.text


@pytest.mark.parametrize("terminal_process", [True, False], ids=["terminal-process", "no-terminal"])
def test_compact_rebind_waits_for_the_target_threads_registration_lock(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    terminal_process: bool,
) -> None:
    manager = SessionManager(temp_db)
    canonical_id = manager.register_session(
        external_id="locked-parent-id",
        machine_id=LOCAL_MACHINE_ID,
        source="claude",
        project_id=sample_project["id"],
        terminal_context=dict(TERMINAL_CONTEXT) if terminal_process else None,
    )
    _mark_compact(temp_db, canonical_id, message_count=12)
    outcome: list[SessionActivityResolution] = []
    errors: list[BaseException] = []

    def reconcile() -> None:
        try:
            outcome.append(
                reconcile_compact_session_activity(
                    manager,
                    canonical_id,
                    rebind=ProviderIdentityRebind("locked-successor-id", None),
                )
            )
        except BaseException as exc:
            errors.append(exc)

    worker = threading.Thread(target=reconcile)
    with temp_db.transaction_immediate(
        SessionRegistration(
            external_id="locked-successor-id", source="claude", session_type="terminal"
        )
    ) as holder:
        worker.start()
        # pg_locks is read live on every statement, so each poll's round trip paces the
        # loop. The deadline is a failsafe only: a rebind that waits is seen quickly.
        deadline = time.monotonic() + 30
        waited = False
        while not waited and time.monotonic() < deadline:
            row = holder.execute(
                "SELECT count(*) AS waiting FROM pg_locks "
                "WHERE locktype = 'advisory' AND NOT granted AND pid <> pg_backend_pid() "
                "AND database = (SELECT oid FROM pg_database WHERE datname = current_database())"
            ).fetchone()
            waited = row is not None and row["waiting"] > 0
    worker.join(timeout=30)

    assert waited, "the compact rebind did not wait on the thread's registration lock"
    assert not worker.is_alive()
    assert errors == []
    assert [resolution.success for resolution in outcome] == [True]
    rebound = SessionManager(temp_db).get(canonical_id)
    assert rebound is not None
    assert rebound.external_id == "locked-successor-id"


@pytest.mark.parametrize("terminal_process", [True, False], ids=["terminal-process", "no-terminal"])
def test_compact_rebind_moves_row_onto_the_rotated_provider_session(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    terminal_process: bool,
) -> None:
    manager = SessionManager(temp_db)
    if terminal_process:
        canonical_id = _register(
            manager,
            project_id=sample_project["id"],
            external_id="compress-parent-id",
        )
        # An empty ghost already holding the successor id must go before the rebind.
        ghost_ids: tuple[str, ...] = (
            _register(
                manager,
                project_id=sample_project["id"],
                external_id="compress-successor-id",
            ),
        )
    else:
        canonical_id = manager.register_session(
            external_id="compress-parent-id",
            machine_id=LOCAL_MACHINE_ID,
            source="claude",
            project_id=sample_project["id"],
        )
        ghost_ids = ()
    _mark_compact(temp_db, canonical_id, message_count=1838)

    resolution = reconcile_compact_session_activity(
        manager,
        canonical_id,
        rebind=ProviderIdentityRebind(
            "compress-successor-id", "/droid/compress-successor-id.jsonl"
        ),
    )

    assert resolution.success
    assert resolution.deleted_ghost_ids == ghost_ids
    restarted_manager = SessionManager(temp_db)
    rebound = restarted_manager.find_by_external_id(
        "compress-successor-id",
        sample_project["id"],
        "claude",
    )
    assert rebound is not None
    assert rebound.id == canonical_id
    assert rebound.status == "active"
    assert rebound.transcript_path == "/droid/compress-successor-id.jsonl"
    assert (
        restarted_manager.find_by_external_id("compress-parent-id", sample_project["id"], "claude")
        is None
    )


def test_populated_duplicate_blocks_compact_reconciliation_without_mutation(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
) -> None:
    manager = SessionManager(temp_db)
    canonical_id = _register(
        manager,
        project_id=sample_project["id"],
        external_id="canonical-provider-id",
    )
    duplicate_id = _register(
        manager,
        project_id=sample_project["id"],
        external_id="populated-duplicate-id",
    )
    _mark_compact(temp_db, canonical_id, message_count=20)
    temp_db.execute(
        "UPDATE sessions SET message_count = 1 WHERE id = %s",
        (duplicate_id,),
    )

    resolution = reconcile_compact_session_activity(manager, canonical_id)

    assert not resolution.success
    assert resolution.error_code == "compact_identity_conflict"
    assert resolution.conflicting_session_ids == (duplicate_id,)
    canonical = manager.get(canonical_id)
    assert canonical is not None
    assert canonical.status == "expired"
    assert manager.get(duplicate_id) is not None


def test_populated_historical_terminal_row_does_not_block_compact_reactivation(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
) -> None:
    manager = SessionManager(temp_db)
    historical_id = _register(
        manager,
        project_id=sample_project["id"],
        external_id="historical-provider-id",
    )
    canonical_id = _register(
        manager,
        project_id=sample_project["id"],
        external_id="canonical-provider-id",
    )
    temp_db.execute(
        """
        UPDATE sessions
        SET status = 'expired',
            message_count = 10,
            created_at = created_at - INTERVAL '1 minute'
        WHERE id = %s
        """,
        (historical_id,),
    )
    _mark_compact(temp_db, canonical_id, message_count=20)

    resolution = reconcile_compact_session_activity(manager, canonical_id)

    assert resolution.success
    assert resolution.session is not None
    assert resolution.session.id == canonical_id
    stored = manager.get(canonical_id)
    assert stored is not None
    assert resolution.session.ref == stored.ref
    assert resolution.session.status == "active"
    historical = manager.get(historical_id)
    assert historical is not None
    assert historical.status == "expired"


def test_ended_later_populated_sibling_does_not_block_compact_reactivation(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
) -> None:
    manager = SessionManager(temp_db)
    canonical_id = _register(
        manager,
        project_id=sample_project["id"],
        external_id="canonical-provider-id",
    )
    sibling_id = _register(
        manager,
        project_id=sample_project["id"],
        external_id="ended-sibling-provider-id",
    )
    _mark_compact(temp_db, canonical_id, message_count=20)
    temp_db.execute(
        """
        UPDATE sessions
        SET status = 'awaiting_handoff',
            message_count = 4,
            created_at = created_at + INTERVAL '1 second'
        WHERE id = %s
        """,
        (sibling_id,),
    )

    resolution = reconcile_compact_session_activity(manager, canonical_id)

    assert resolution.success
    assert resolution.session is not None
    assert resolution.session.id == canonical_id
    stored = manager.get(canonical_id)
    assert stored is not None
    assert resolution.session.ref == stored.ref
    assert resolution.session.status == "active"
    sibling = manager.get(sibling_id)
    assert sibling is not None
    assert sibling.status == "awaiting_handoff"
    assert sibling.id not in resolution.deleted_ghost_ids


def test_compact_resolution_uses_marker_and_exact_terminal_process(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
) -> None:
    manager = SessionManager(temp_db)
    canonical_id = _register(
        manager,
        project_id=sample_project["id"],
        external_id="canonical-provider-id",
    )
    _mark_compact(temp_db, canonical_id, message_count=20)
    _register(
        manager,
        project_id=sample_project["id"],
        external_id="different-process-id",
        terminal_context={**TERMINAL_CONTEXT, "parent_create_time": 1785221538.0},
    )

    large_body = "x" * (4 * 1024 * 1024)
    temp_db.execute(
        "UPDATE sessions SET summary_markdown = %s, original_prompt = %s WHERE id = %s",
        (large_body, large_body, canonical_id),
    )
    with patch.object(temp_db, "fetchall", wraps=temp_db.fetchall) as scan:
        resolution = resolve_compact_continuation(
            temp_db,
            source="claude",
            terminal_context=dict(TERMINAL_CONTEXT),
        )

    query = scan.call_args.args[0]
    assert "s.*" not in query
    assert "summary_markdown" not in query
    assert "original_prompt" not in query
    assert not resolution.ambiguous
    assert resolution.session is not None
    assert resolution.session.id == canonical_id
    stored = manager.get(canonical_id)
    assert stored is not None
    assert resolution.session.ref == stored.ref
    assert resolution.session == stored


def test_ambiguous_marked_terminal_process_matches_return_no_session(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
) -> None:
    manager = SessionManager(temp_db)
    first_id = _register(
        manager,
        project_id=sample_project["id"],
        external_id="first-canonical-id",
    )
    second_id = _register(
        manager,
        project_id=sample_project["id"],
        external_id="second-canonical-id",
    )
    _mark_compact(temp_db, first_id, message_count=1, status="awaiting_handoff")
    _mark_compact(temp_db, second_id, message_count=1, status="awaiting_handoff")

    resolution = resolve_compact_continuation(
        temp_db,
        source="claude",
        terminal_context=dict(TERMINAL_CONTEXT),
    )

    assert resolution.session is None
    assert set(resolution.conflicting_session_ids) == {first_id, second_id}


@pytest.mark.parametrize(
    "newer_compaction_pending",
    [True, False],
    ids=["newer-compaction-pending", "newer-session-live"],
)
def test_newer_process_session_supersedes_an_expired_compact_marker(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    newer_compaction_pending: bool,
) -> None:
    manager = SessionManager(temp_db)
    superseded_id = _register(
        manager,
        project_id=sample_project["id"],
        external_id="superseded-provider-id",
    )
    _mark_compact(temp_db, superseded_id, message_count=1)
    newer_id = _register(
        manager,
        project_id=sample_project["id"],
        external_id="newer-provider-id",
    )
    if newer_compaction_pending:
        _mark_compact(temp_db, newer_id, message_count=1, status="awaiting_handoff")

    resolution = resolve_compact_continuation(
        temp_db,
        source="claude",
        terminal_context=dict(TERMINAL_CONTEXT),
    )

    assert not resolution.ambiguous
    assert (resolution.session.id if resolution.session else None) == (
        newer_id if newer_compaction_pending else None
    )


def test_compact_resolution_bounds_newest_candidates_and_preserves_ambiguity() -> None:
    db = MagicMock()
    db.fetchall.return_value = [
        {
            "id": "newer",
            "status": "awaiting_handoff",
            "terminal_context": '{"pid": 1}',
            "compact_marker": "compact",
        },
        {
            "id": "older",
            "status": "awaiting_handoff",
            "terminal_context": '{"pid": 1}',
            "compact_marker": "compact",
        },
    ]
    with (
        patch(
            "gobby.sessions.compact_identity.terminal_process_contexts_match",
            return_value=True,
        ),
    ):
        resolution = resolve_compact_continuation(
            db,
            source="codex",
            terminal_context={"pid": 1},
        )

    query, params = db.fetchall.call_args.args
    assert "ORDER BY s.created_at DESC, s.id DESC" in query
    assert "LIMIT %s" in query
    assert params == ("codex", MAX_COMPACT_CONTINUATION_CANDIDATES)
    assert resolution.conflicting_session_ids == ("newer", "older")
