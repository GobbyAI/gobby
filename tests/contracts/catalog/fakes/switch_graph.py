"""Seed and observe the isolated Falkor graph for embedding-switch recovery."""

from __future__ import annotations

from collections.abc import Mapping, Sequence
from contextlib import closing
from dataclasses import dataclass
from typing import Any
from uuid import UUID

from falkordb import FalkorDB

from gobby.storage.config_repository import ConfigRepository
from gobby.storage.hub.postgres import PostgresHubDatabase
from tests.contracts.recorder_v3_engines import issued_stores
from tests.contracts.recorder_v3_stores import (
    FALKOR_TEST_PORT,
    TEST_STACK_HOST,
    RunStores,
    falkor_test_password,
)
from tests.contracts.recorder_v3_support import RecorderError

OLD_DIM = 384
TARGET_DIM = 1024
OLD = [1.0] + [0.0] * (OLD_DIM - 1)
PROMOTED = [1.0] + [0.0] * (TARGET_DIM - 1)
CURRENT = [0.0, 1.0] + [0.0] * (TARGET_DIM - 2)
ACTIVE = {"current": CURRENT, "obsolete": None, "staged": PROMOTED}


def switch_graph_store(config: Mapping[str, Any], issued: Sequence[RunStores]) -> RunStores:
    """Resolve the effective config to a graph-only store issued by this process."""
    host = config.get("databases.falkordb.host")
    port = config.get("databases.falkordb.port")
    graph_name = config.get("databases.falkordb.graph_name")
    if (host, port) != (TEST_STACK_HOST, FALKOR_TEST_PORT) or not isinstance(graph_name, str):
        raise RecorderError("switch_graph needs an isolated Falkor test endpoint and graph")
    try:
        identity = UUID(graph_name)
    except ValueError as error:
        raise RecorderError("switch_graph needs a run-issued project UUID") from error
    if identity.version == 4 and str(identity) == graph_name:
        for stores in issued:
            if (
                stores.has_graph
                and not stores.has_qdrant
                and (stores.falkor_host, stores.falkor_port, stores.graph_name)
                == (host, port, graph_name)
            ):
                return stores
    raise RecorderError("switch_graph needs a run-issued graph-only project UUID")


@dataclass(frozen=True)
class SwitchGraphCapture:
    """Observe stable vector state inside a single owned graph."""

    store: RunStores

    def _client(self) -> FalkorDB:
        return FalkorDB(
            host=self.store.falkor_host,
            port=self.store.falkor_port,
            password=falkor_test_password(),
            socket_connect_timeout=5,
            socket_timeout=10,
        )

    def seed(self, *, promoted: bool) -> None:
        with closing(self._client()) as client:
            graph = client.select_graph(self.store.graph_name)
            for label, target in ACTIVE.items():
                graph.query(
                    "CREATE (n:_Entity {project_id: $project_id, entity_key: $label})",
                    {"project_id": self.store.graph_name, "label": label},
                )
                active = target if promoted or label == "current" else OLD
                if active is not None:
                    graph.query(
                        "MATCH (n:_Entity {entity_key: $label}) "
                        "SET n.embedding = vecf32($vector), n.embedding_dim = $dim",
                        {"label": label, "vector": active, "dim": len(active)},
                    )
            if not promoted:
                graph.query(
                    "MATCH (n:_Entity {entity_key: 'staged'}) "
                    "SET n.embedding_next = vecf32($vector), n.embedding_next_dim = $dim",
                    {"vector": PROMOTED, "dim": TARGET_DIM},
                )
            graph.create_node_vector_index(
                "_Entity",
                "embedding",
                dim=TARGET_DIM if promoted else OLD_DIM,
                similarity_function="cosine",
            )

    def snapshot(self) -> dict[str, Any]:
        with closing(self._client()) as client:
            graph = client.select_graph(self.store.graph_name)
            rows = graph.ro_query(
                "MATCH (n:_Entity) "
                "RETURN n.entity_key, n.embedding_dim, n.embedding, "
                "n.embedding_next_dim, n.embedding_next ORDER BY n.entity_key"
            ).result_set
            indexes = graph.ro_query(
                "CALL db.indexes() YIELD label, types, options, entitytype "
                "WHERE label = '_Entity' AND entitytype = 'NODE' AND 'VECTOR' IN types.embedding "
                "RETURN options.embedding.dimension AS dimension ORDER BY dimension"
            ).result_set
        entities = [
            {
                "label": label,
                "embedding_dim": dim,
                "embedding_matches_expected": None
                if vector is None
                else vector == ACTIVE.get(label),
                "staged_dim": staged_dim,
                "staged_vector_absent": staged is None,
            }
            for label, dim, vector, staged_dim, staged in rows
        ]
        return {"entities": entities, "index_dims": [row[0] for row in indexes]}


def prepare_switch_graph(database_url: str, state: str) -> SwitchGraphCapture:
    """Verify ownership with the run's config before opening a graph connection."""
    with closing(PostgresHubDatabase(database_url)) as database:
        config = ConfigRepository(database).read(resolve_secrets=False).values
    capture = SwitchGraphCapture(switch_graph_store(config, issued_stores()))
    capture.seed(promoted=state == "promoted")
    return capture
