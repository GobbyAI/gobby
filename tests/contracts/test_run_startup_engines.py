"""A run startup's engines key: its stores are issued for removal at exit, and its memory
switch embeds at the recording process's shared LLM edge."""

from pathlib import Path

import pytest

from gobby.config.embedding_keys import AI_EMBEDDING_API_BASE_KEY
from gobby.storage.config_mutations import ConfigMutations
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.secrets import SecretStore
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


@pytest.mark.integration
def test_a_memory_engines_startup_embeds_at_the_shared_llm_edge(
    tmp_path: Path, postgres_db: PostgresHubDatabase
) -> None:
    home = tmp_path / "home"
    apply_run_startup(
        {ENGINES_KEY: {"memory": True}},
        database=postgres_db,
        home=home,
        project_root=tmp_path,
        machine_id="test-machine",
    )
    secrets = SecretStore(postgres_db, gobby_home=home)
    values = ConfigMutations(postgres_db, secret_store=secrets).repository.read().values
    assert values.get(AI_EMBEDDING_API_BASE_KEY) == recorder_v3_engines.shared_edge().base_url
