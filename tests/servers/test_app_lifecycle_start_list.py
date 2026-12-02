"""The app lifespan's reads of the worker start list.

``services.worker_start_list`` names the lifespan starts a marked worker's ``http_serve``
switched on. ``None`` (an unmarked start) runs all three, as today. A list that omits an
entry skips only that start, and the lifespan's stop side still completes. Each test runs
the real lifespan against a fake server; the hub test reads and writes real rows.
"""

from __future__ import annotations

from collections.abc import Iterator
from dataclasses import dataclass
from types import SimpleNamespace
from typing import Any
from unittest.mock import AsyncMock, MagicMock, patch

import pytest
from fastapi import FastAPI

import gobby.servers._app_lifecycle as app_lifecycle
from gobby.servers._app_lifecycle import create_lifespan
from gobby.servers.pending_interactions import PendingInteractionManager
from gobby.storage.hub.protocol import HubDatabase
from tests.fixtures.postgres import TEST_MACHINE_ID_PREFIX

pytestmark = pytest.mark.unit

LIFESPAN_ENTRIES = (
    "pending_interaction_expire",
    "interactive_attention_monitor",
    "session_liveness_monitor",
)
# projects.id, sessions.id and pending_interactions.session_id are native uuid columns.
PROJECT_ID = "51000000-0000-4000-8000-000000000001"
SESSION_ID = "52000000-0000-4000-8000-000000000001"
# One of the machine rows the hub fixture seeds.
MACHINE_ID = f"{TEST_MACHINE_ID_PREFIX}{1:012d}"


@dataclass
class LifespanStarts:
    """Spies on the three gated lifespan starts and their stops."""

    pending: MagicMock
    attention: MagicMock
    liveness: MagicMock

    def started(self) -> dict[str, bool]:
        return {
            "pending_interaction_expire": self.pending.expire_all_pending.await_count > 0,
            "interactive_attention_monitor": self.attention.start.await_count > 0,
            "session_liveness_monitor": self.liveness.start.await_count > 0,
        }

    def reset(self) -> None:
        for spy in (self.pending, self.attention, self.liveness):
            spy.reset_mock()


def _monitor() -> MagicMock:
    monitor = MagicMock()
    monitor.start = AsyncMock()
    monitor.stop = AsyncMock()
    return monitor


@pytest.fixture
def starts() -> Iterator[LifespanStarts]:
    pending = MagicMock()
    pending.expire_all_pending = AsyncMock()
    pending.cleanup = AsyncMock()
    spies = LifespanStarts(pending=pending, attention=_monitor(), liveness=_monitor())
    with (
        patch(
            "gobby.servers.pending_interactions.PendingInteractionManager",
            return_value=spies.pending,
        ),
        patch(
            "gobby.agents.interactive_attention_monitor.InteractiveAttentionMonitor",
            return_value=spies.attention,
        ),
        patch(
            "gobby.sessions.liveness_monitor.SessionLivenessMonitor",
            return_value=spies.liveness,
        ),
    ):
        yield spies


def _server(database: object, start_list: frozenset[str] | None) -> MagicMock:
    services = MagicMock()
    services.worker_start_list = start_list
    services.database = database
    services.websocket_server = None
    services.agent_runner = None
    services.agent_lifecycle_monitor = None
    services.code_indexer = None
    services.completion_registry = None
    services.web_chat_runtime_manager = None
    server = MagicMock()
    server.test_mode = True
    server.services = services
    server.websocket_server = None
    server.session_manager = None
    server.message_processor = None
    server.codex_client = None
    server.run_db = None
    server._process_shutdown = AsyncMock()
    return server


def _hook_manager_factory() -> Any:
    def build(**_kwargs: object) -> MagicMock:
        hook_manager = MagicMock()
        hook_manager.shutdown_async = AsyncMock()
        return hook_manager

    return build


async def _run_lifespan(server: MagicMock) -> FastAPI:
    app = FastAPI()
    lifespan = create_lifespan(
        server,
        None,
        hook_manager_factory_getter=_hook_manager_factory,
        codex_adapter_cls_getter=lambda: SimpleNamespace(is_codex_available=lambda: False),
    )
    async with lifespan(app):
        pass
    return app


@pytest.mark.asyncio
@pytest.mark.parametrize("omitted", LIFESPAN_ENTRIES)
async def test_a_start_list_without_an_entry_skips_only_that_start(
    starts: LifespanStarts, omitted: str
) -> None:
    unmarked = _server(MagicMock(), None)
    await _run_lifespan(unmarked)
    assert starts.started() == dict.fromkeys(LIFESPAN_ENTRIES, True)
    unmarked._process_shutdown.assert_awaited_once()

    starts.reset()
    marked = _server(MagicMock(), frozenset(LIFESPAN_ENTRIES) - {omitted})
    app = await _run_lifespan(marked)

    expected = {entry: entry != omitted for entry in LIFESPAN_ENTRIES}
    assert starts.started() == expected
    marked._process_shutdown.assert_awaited_once()
    if omitted == "interactive_attention_monitor":
        starts.attention.stop.assert_not_awaited()
    if omitted == "session_liveness_monitor":
        starts.liveness.stop.assert_not_awaited()
    if omitted == "pending_interaction_expire":
        # The manager is still constructed; only its startup expiry is skipped.
        assert app.state.pending_interaction_manager is starts.pending
        starts.pending.cleanup.assert_awaited_once()


@pytest.mark.asyncio
async def test_the_lifespan_consults_exactly_the_gated_entries(starts: LifespanStarts) -> None:
    consulted: list[str] = []
    real_entry_on = app_lifecycle._entry_on

    def record(server: Any, name: str) -> bool:
        consulted.append(name)
        return real_entry_on(server, name)

    with patch.object(app_lifecycle, "_entry_on", record):
        await _run_lifespan(_server(MagicMock(), None))

    assert sorted(set(consulted)) == sorted(LIFESPAN_ENTRIES)


async def _seed_pending(db: HubDatabase) -> str:
    with db.transaction() as conn:
        conn.execute(
            "INSERT INTO projects (id, name) VALUES (%s, 'start-list') ON CONFLICT DO NOTHING",
            (PROJECT_ID,),
        )
        conn.execute(
            """INSERT INTO sessions (id, external_id, machine_id, source, project_id, session_type)
               VALUES (%s, %s, %s, 'claude', %s, 'web_chat') ON CONFLICT DO NOTHING""",
            (SESSION_ID, SESSION_ID, MACHINE_ID, PROJECT_ID),
        )
    return await PendingInteractionManager(db).create(
        session_id=SESSION_ID, kind="tool", provider="claude", payload={}
    )


def _status(db: HubDatabase, interaction_id: str) -> str:
    row = db.fetchone("SELECT status FROM pending_interactions WHERE id = %s", (interaction_id,))
    assert row is not None
    return str(row["status"])


@pytest.mark.asyncio
async def test_a_start_list_without_the_expire_entry_leaves_a_seeded_row_pending(
    hub_db: HubDatabase,
) -> None:
    held = await _seed_pending(hub_db)
    without_expire = frozenset(LIFESPAN_ENTRIES) - {"pending_interaction_expire"}
    with (
        patch(
            "gobby.agents.interactive_attention_monitor.InteractiveAttentionMonitor",
            return_value=_monitor(),
        ),
        patch(
            "gobby.sessions.liveness_monitor.SessionLivenessMonitor",
            return_value=_monitor(),
        ),
    ):
        await _run_lifespan(_server(hub_db, without_expire))
        assert _status(hub_db, held) == "pending"

        await _run_lifespan(_server(hub_db, None))
        assert _status(hub_db, held) == "expired"
