"""The stores a run startup's edge-free engines key mints are issued for removal at exit."""

from pathlib import Path

import pytest

from gobby.storage.hub.postgres import PostgresHubDatabase
from tests.contracts import recorder_v3_engines
from tests.contracts.recorder_v3_agents import apply_run_startup
from tests.contracts.recorder_v3_stores import ENGINES_KEY


@pytest.mark.integration
def test_an_edge_free_engines_startup_issues_its_stores_for_removal(
    tmp_path: Path, postgres_db: PostgresHubDatabase
) -> None:
    before = recorder_v3_engines.issued_stores()
    apply_run_startup(
        {ENGINES_KEY: {"graph": True}},
        database=postgres_db,
        home=tmp_path / "home",
        project_root=tmp_path,
        machine_id="test-machine",
    )
    issued = recorder_v3_engines.issued_stores()
    assert issued[: len(before)] == before, "the stores issued earlier changed"
    added = issued[len(before) :]
    assert len(added) == 1, f"the engines startup issued {len(added)} stores for removal"
    assert added[0].token not in {stores.token for stores in before}, "the run reused a token"
