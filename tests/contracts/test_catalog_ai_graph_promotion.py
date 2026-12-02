"""Live control for the persisted embedding-switch graph-promotion recording."""

from __future__ import annotations

from contextlib import closing
from pathlib import Path

import pytest

from gobby.ai.embedding_switch import CompletedSwitchRecord
from gobby.config.embedding_keys import (
    AI_EMBEDDING_CATALOG_KEY,
    AI_EMBEDDING_DIM_KEY,
    AI_EMBEDDING_MODEL_KEY,
    EMBEDDING_SWITCH_COMPLETED_KEY,
    EMBEDDING_SWITCH_JOURNAL_KEY,
)
from gobby.storage.config_repository import ConfigRepository
from gobby.storage.hub.postgres import PostgresHubDatabase
from tests.contracts import corpus_v3, pilot_replay, recorder_v3

CASE = "catalog_ai_switch_start_crash_promote_staged_vectors"
TARGETS = {
    "memories": "memories@1024-cafe4080",
    "tool_embeddings": "tool_embeddings@1024-cafe4080",
}


@pytest.mark.integration
def test_switch_resume_promotes_staged_graph_vectors(tmp_path: Path) -> None:
    template = recorder_v3.read_template(recorder_v3.TEMPLATE_DIR / f"{CASE}.json")
    template["side_effects"][0]["match"]["switch_graph"] = "staged"
    manifest = corpus_v3.load_manifest(recorder_v3.V3_DIR)
    with (
        pilot_replay.provider_edge(tmp_path / "edge") as edge,
        closing(
            pilot_replay.GroupDaemon(f"own:{CASE}", "catalog_ai", manifest, tmp_path, edge=edge)
        ) as group,
    ):
        result = recorder_v3.record_template(
            group.run,
            group.daemon,
            template,
            operator=group.daemon.operator_headers(),
            scratch=tmp_path,
            edge=edge,
            registry=group.registry,
        )
        with closing(PostgresHubDatabase(group.run.url)) as database:
            values = ConfigRepository(database).read(resolve_secrets=False).values

    assert result["response"]["status"] == 200
    assert result["response"]["body"]["status"] == "resumed"
    state = result["side_effects"][0]["recorded"][0]
    assert state["graph"]["index_dims"] == [1024]
    assert {
        row["label"]: (row["embedding_dim"], row["embedding_matches_expected"])
        for row in state["graph"]["entities"]
    } == {"current": (1024, True), "obsolete": (None, None), "staged": (1024, True)}
    assert all(
        row["staged_dim"] is None and row["staged_vector_absent"]
        for row in state["graph"]["entities"]
    )
    assert {row["alias_name"]: row["collection_name"] for row in state["aliases"]} == TARGETS
    assert state["collections"] == [
        {"name": name, "points_count": 0} for name in sorted(TARGETS.values())
    ]
    assert values[AI_EMBEDDING_DIM_KEY] == 1024
    assert values[AI_EMBEDDING_MODEL_KEY] == "synthetic-switch-model"
    assert values[AI_EMBEDDING_CATALOG_KEY] == "qwen3-0.6b-q8"
    assert EMBEDDING_SWITCH_JOURNAL_KEY not in values
    completed = values[EMBEDDING_SWITCH_COMPLETED_KEY]
    assert isinstance(completed, dict)
    record = CompletedSwitchRecord.from_dict(completed)
    assert record.run_id == "1024-cafe4080"
    assert record.physical_names == TARGETS
