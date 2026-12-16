"""Worker registrations query the active Python spawn owner sets."""

import inspect
from types import SimpleNamespace
from unittest.mock import Mock

import pytest

from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.workspaces import WorkspaceManager
from gobby.terminals import in_doubt
from gobby.worker.gate import owner_scope
from gobby.worker.ops import OPS, resolve

pytestmark = pytest.mark.unit

PANE = "a3110000-0000-4000-8000-0000000000b1"
TERMINAL = "a3110000-0000-4000-8000-0000000000b2"
UNREQUESTED = "a3110000-0000-4000-8000-0000000000b3"
UNHELD = "a3110000-0000-4000-8000-0000000000b4"


@pytest.mark.asyncio
async def test_workspace_ops_use_live_single_owner_sets(monkeypatch: pytest.MonkeyPatch) -> None:
    probes = {
        "workspace_spawns_in_flight": ("pane_ids", PANE),
        "terminal_spawns_in_doubt": ("terminal_ids", TERMINAL),
    }
    assert probes.keys() <= OPS.keys(), "both workspace owner probes must be registered"

    db = Mock(spec=HubDatabase)
    workspace_manager = WorkspaceManager(db)
    workspace_manager.mark_spawn_in_flight(PANE)
    workspace_manager.mark_spawn_in_flight(UNREQUESTED)
    in_doubt_spawns = in_doubt.InDoubtRegistry()
    assert in_doubt_spawns.claim(TERMINAL)
    assert in_doubt_spawns.claim(UNREQUESTED)
    monkeypatch.setattr(in_doubt, "in_doubt_spawns", in_doubt_spawns)

    with owner_scope(SimpleNamespace(workspace_manager=workspace_manager)):
        for name, (parameter, held) in probes.items():
            op = OPS[name]
            assert op.params.keys() == {parameter}
            candidates = op.params[parameter].decode([UNHELD, held])
            answer = resolve(op)(**{parameter: candidates})
            assert inspect.isawaitable(answer)
            assert await answer == [held], name

    assert db.mock_calls == []
