"""A run startup's engines key: its stores are issued for removal at exit, and its memory
switch embeds at the recording process's shared LLM edge."""

from pathlib import Path

import httpx
import pytest

from gobby.config.embedding_keys import AI_EMBEDDING_API_BASE_KEY
from gobby.storage.config_mutations import ConfigMutations
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.secrets import SecretStore
from tests.contracts import recorder_v3_engines
from tests.contracts.recorder_v3_agents import FAKE_AGENTS_KEY, apply_run_startup
from tests.contracts.recorder_v3_isolation import PATH_BIN_NAME
from tests.contracts.recorder_v3_stores import ENGINES_KEY, EngineStartupError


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


@pytest.mark.integration
@pytest.mark.parametrize(
    ("engine", "owned_key", "owned_value"),
    [
        ("graph", "databases.falkordb.host", "fixture.invalid"),
        ("memory", "databases.qdrant.url", "http://fixture.invalid:6333"),
        ("code_index", "databases.qdrant.url", "http://fixture.invalid:6333"),
    ],
)
def test_an_engines_startup_refuses_an_engine_owned_family_config_key_before_any_write(
    tmp_path: Path,
    postgres_db: PostgresHubDatabase,
    engine: str,
    owned_key: str,
    owned_value: str,
) -> None:
    home = tmp_path / "home"
    config = ConfigMutations(postgres_db, secret_store=SecretStore(postgres_db, gobby_home=home))
    config_before = dict(config.repository.read().values)
    before = recorder_v3_engines.issued_stores()
    with pytest.raises(EngineStartupError, match=owned_key):
        apply_run_startup(
            {
                ENGINES_KEY: {engine: True},
                "config": {owned_key: owned_value},
                FAKE_AGENTS_KEY: {"claude": "agents/chat_ws_claude.json"},
            },
            database=postgres_db,
            home=home,
            project_root=tmp_path,
            machine_id="test-machine",
        )
    assert recorder_v3_engines.issued_stores() == before, "a refused startup issued stores"
    assert not (tmp_path / PATH_BIN_NAME).exists(), "a refused startup installed fake agents"
    config_after = dict(config.repository.read().values)
    assert config_after == config_before, "a refused startup wrote the family config"


# The test stack's Qdrant closes an idle connection after about 4.8 s, so a pooled connection
# kept that long can carry the next request onto a socket the server has already closed.
QDRANT_IDLE_CLOSE_SECONDS = 4.7


def test_the_store_cleanup_client_drops_idle_connections_before_the_store_closes_them() -> None:
    with recorder_v3_engines.store_cleanup_client("http://127.0.0.1:1") as client:
        transport = client._transport
        assert isinstance(transport, httpx.HTTPTransport), "the cleanup client is not pooled"
        expiry = transport._pool._keepalive_expiry
    assert expiry is not None, "the cleanup client keeps idle connections with no expiry"
    assert expiry < QDRANT_IDLE_CLOSE_SECONDS, (
        f"the cleanup client keeps idle connections {expiry} s, past the store's idle close"
    )
