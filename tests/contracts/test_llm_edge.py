"""The loopback LLM edge, the run-unique stores and the engine startup of a recording family.

The edge tests run in-process against a started edge. The startup test runs on the isolated
test hub: it writes the e2e seed the recorder's daemon home gets (which turns dream and code index
off), then a family's engine startup, and resolves the daemon configuration the way the daemon's
storage phase does, from the stored overrides and secret bindings
(``src/gobby/runner_init/storage.py``). The bootstrap overlay that follows it there carries only
ports, the database URL and the files home, so it is left out.
"""

from __future__ import annotations

import dataclasses
import hashlib
import json
import logging
import math
import socket
from collections.abc import Iterator, Mapping
from pathlib import Path
from typing import Any
from unittest.mock import Mock

import httpx
import pytest
from redis.exceptions import ConnectionError as RedisConnectionError

from gobby.agents.sandbox import web_chat_sandbox_config
from gobby.ai.embedding_switch import (
    CompletedSwitchRecord,
    managed_embedding_projection,
)
from gobby.ai.embeddings import EmbeddingService, clear_cache
from gobby.config.ai import GenerationEndpointConfig
from gobby.config.app import DaemonConfig
from gobby.config.embedding_keys import EMBEDDING_SWITCH_COMPLETED_KEY
from gobby.config.persistence import EmbeddingsConfig, is_falkordb_enabled
from gobby.llm.local_provider_adapters import OpenAICompatibleLocalProviderAdapter
from gobby.storage.config_repository import ConfigReadSnapshot, ConfigRepository
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.secrets import SecretStore
from tests.contracts import llm_edge, recorder_v3_engines, recorder_v3_startup, recorder_v3_stores
from tests.contracts.llm_edge import (
    COMPLETIONS_PATH,
    EMBEDDINGS_PATH,
    LlmEdge,
    LlmEdgeError,
    embedding_for_text,
    load_completions,
)
from tests.contracts.recorder_v3_support import E2E_MACHINE_ID
from tests.e2e import conftest as e2e

DIM = 8
EMBED_MODEL = "corpus-embed"
CHAT_MODEL = "corpus-chat"
EXTRACTION_MARKER = "You are a corpus entity extraction function."
DREAM_MARKER = "You are a corpus dream planner."
EXTRACTION_PAGES = (
    {"entities": [{"entity": "Qdrant", "entity_type": "tool"}]},
    {"entities": [{"entity": "FalkorDB", "entity_type": "tool"}]},
)
DREAM_PAGE = {"summary": "nothing to change", "actions": []}
ROUTES = (
    {"route": "entity_extraction", "marker": EXTRACTION_MARKER, "pages": list(EXTRACTION_PAGES)},
    {"route": "dream_plan", "marker": DREAM_MARKER, "pages": [DREAM_PAGE]},
)
ENGINES_BLOCK = {
    "engines": {
        "memory": True,
        "graph": True,
        "dream": True,
        "code_index": True,
        "web_chat_sandbox": False,
    }
}
DEFAULT_GRAPH_NAMES = {"gobby_kg", "gobby_code"}
DEFAULT_COLLECTIONS = {"memories", "tool_embeddings", "code_symbols_"}


@pytest.fixture
def edge() -> Iterator[LlmEdge]:
    with LlmEdge(dim=DIM, completions=ROUTES) as running:
        yield running


def _client(edge: LlmEdge) -> httpx.Client:
    return httpx.Client(base_url=edge.base_url.removesuffix("/v1"), timeout=10.0, trust_env=False)


def _chat_body(system: str, user: str) -> bytes:
    return json.dumps(
        {
            "model": CHAT_MODEL,
            "messages": [{"role": "system", "content": system}, {"role": "user", "content": user}],
            "max_tokens": 64,
            "response_format": {"type": "json_object"},
        }
    ).encode()


def test_embedding_for_text_is_a_deterministic_text_distinct_unit_vector() -> None:
    first = embedding_for_text("alpha", DIM)
    assert math.isclose(math.fsum(value * value for value in first), 1.0, rel_tol=1e-9), (
        "the pinned embedding is not a unit vector"
    )
    assert embedding_for_text("alpha", DIM) == first
    assert embedding_for_text("beta", DIM) != first
    assert len(embedding_for_text("alpha", 1024)) == 1024


def test_embeddings_answer_pinned_vectors_in_input_order(edge: LlmEdge) -> None:
    texts = ["gamma", "alpha", "beta"]
    with _client(edge) as client:
        response = client.post(EMBEDDINGS_PATH, json={"model": EMBED_MODEL, "input": texts})
    assert response.status_code == 200, f"the edge answered HTTP {response.status_code}"
    body = response.json()
    assert body["model"] == EMBED_MODEL
    assert [row["index"] for row in body["data"]] == [0, 1, 2]
    assert [row["embedding"] for row in body["data"]] == [
        embedding_for_text(text, DIM) for text in texts
    ]


async def test_product_embedding_client_accepts_the_edge_vectors(edge: LlmEdge) -> None:
    with _client(edge) as client:
        probe = client.post(EMBEDDINGS_PATH, json={"model": EMBED_MODEL, "input": ["probe"]})
    assert probe.status_code == 200, f"the edge answered HTTP {probe.status_code}"
    clear_cache()
    service = EmbeddingService.from_config(
        EmbeddingsConfig(model=EMBED_MODEL, dim=DIM, api_base=edge.base_url)
    )
    vectors = await service.generate_embeddings(["one", "two"], max_retries=1)
    assert vectors == [embedding_for_text("one", DIM), embedding_for_text("two", DIM)]


def test_completion_answers_the_scripted_pages_of_its_marker_in_order(edge: LlmEdge) -> None:
    with _client(edge) as client:
        answers = [
            client.post(COMPLETIONS_PATH, content=_chat_body(EXTRACTION_MARKER, f"text {n}"))
            for n in range(2)
        ]
    assert [answer.status_code for answer in answers] == [200, 200], "a scripted page was refused"
    contents = [json.loads(answer.json()["choices"][0]["message"]["content"]) for answer in answers]
    assert contents == list(EXTRACTION_PAGES)
    routed = [(hit["route"], hit["page"]) for hit in edge.hits()]
    assert routed == [("entity_extraction", 0), ("entity_extraction", 1)]
    assert [hit["response_format"] for hit in edge.hits()] == [{"type": "json_object"}] * 2


async def test_product_json_adapter_parses_the_scripted_page(edge: LlmEdge) -> None:
    with _client(edge) as client:
        probe = client.post(COMPLETIONS_PATH, content=_chat_body(DREAM_MARKER, "probe"))
    assert probe.status_code == 200, f"the edge answered HTTP {probe.status_code}"
    edge.clear()
    adapter = OpenAICompatibleLocalProviderAdapter(
        GenerationEndpointConfig(api_base=edge.base_url, model=CHAT_MODEL)
    )
    extraction = await adapter.generate_json(
        "the memory text", system_prompt=EXTRACTION_MARKER, model=CHAT_MODEL
    )
    assert extraction == EXTRACTION_PAGES[0]


def test_unscripted_completion_is_refused_and_logged(edge: LlmEdge) -> None:
    with _client(edge) as client:
        answer = client.post(COMPLETIONS_PATH, content=_chat_body("no marker here", "text"))
    assert answer.status_code == 404, f"the edge answered HTTP {answer.status_code}"
    assert [(hit["path"], hit["route"], hit["page"]) for hit in edge.hits()] == [
        (COMPLETIONS_PATH, None, None)
    ]


def test_hits_hold_body_digests_never_raw_text_and_clear_opens_a_generation(
    edge: LlmEdge,
) -> None:
    raw = json.dumps({"model": EMBED_MODEL, "input": ["a private sentence"]}).encode()
    with _client(edge) as client:
        client.post(EMBEDDINGS_PATH, content=raw)
        hits = edge.hits()
        assert [(hit["method"], hit["path"], hit["route"]) for hit in hits] == [
            ("POST", EMBEDDINGS_PATH, "embeddings")
        ]
        assert hits[0]["body_sha256"] == hashlib.sha256(raw).hexdigest()
        assert "a private sentence" not in json.dumps(hits)
        edge.clear()
        assert edge.hits() == []
        client.post(COMPLETIONS_PATH, content=_chat_body(DREAM_MARKER, "text"))
    assert [hit["route"] for hit in edge.hits()] == ["dream_plan"]


def test_completion_script_file_loads_its_routes(tmp_path: Path) -> None:
    script = tmp_path / "case.json"
    script.write_text(json.dumps({"completions": list(ROUTES)}))
    assert load_completions(script) == list(ROUTES)


@pytest.mark.parametrize(
    ("text", "message"),
    [("[]", "is not a JSON object"), ("{not json", "is not JSON")],
    ids=["array", "garbage"],
)
def test_edge_refuses_a_reply_template_that_is_not_a_json_object(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, text: str, message: str
) -> None:
    reply = tmp_path / "llm_edge_reply.json"
    reply.write_text(text)
    monkeypatch.setattr(llm_edge, "REPLY_MESSAGE_PATH", reply)
    with pytest.raises(LlmEdgeError, match=f"llm_edge_reply.json: the reply message {message}"):
        LlmEdge(dim=DIM)


def test_edge_refuses_a_reply_template_that_is_not_utf8(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    reply = tmp_path / "llm_edge_reply.json"
    reply.write_bytes(b'{"role": "\xff\xfe"}')
    monkeypatch.setattr(llm_edge, "REPLY_MESSAGE_PATH", reply)
    with pytest.raises(LlmEdgeError, match="llm_edge_reply.json: the reply message is not UTF-8"):
        LlmEdge(dim=DIM)


def _cosine(first: list[float], second: list[float]) -> float:
    return math.fsum(a * b for a, b in zip(first, second, strict=True))


def test_pinned_texts_answer_clustered_vectors_and_others_stay_text_derived() -> None:
    pins = {"lisbon": (0,), "porto": (0,), "redis": (1,), "leaning": (0, 2), "other": (0, 3)}
    with LlmEdge(dim=DIM, embeddings=pins) as running, _client(running) as client:
        texts = [*pins, "unpinned"]
        response = client.post(EMBEDDINGS_PATH, json={"model": EMBED_MODEL, "input": texts})
    assert response.status_code == 200, f"the edge answered HTTP {response.status_code}"
    vectors = dict(zip(texts, (row["embedding"] for row in response.json()["data"]), strict=True))
    assert vectors["unpinned"] == embedding_for_text("unpinned", DIM)
    assert vectors["lisbon"] == llm_edge.clustered_embedding("lisbon", (0,), DIM)
    assert math.isclose(math.fsum(v * v for v in vectors["lisbon"]), 1.0, rel_tol=1e-9)
    assert _cosine(vectors["lisbon"], vectors["porto"]) > 0.99, "one group is not one cluster"
    assert abs(_cosine(vectors["lisbon"], vectors["redis"])) < 0.2, "two groups share a cluster"
    leaning, other = vectors["leaning"], vectors["other"]
    assert 0.85 < _cosine(leaning, vectors["lisbon"]) < 0.92, "a leaning text left its axis"
    assert _cosine(leaning, other) < 0.85, "groups leaning toward different axes stay together"


@pytest.mark.parametrize(
    ("text", "message"),
    [
        ('{"completions": [], "embeddings": [{"axis": 0}]}', "has axis, texts and maybe toward"),
        ('{"completions": [], "embeddings": [{"axis": -1, "texts": ["a"]}]}', "non-negative"),
        ('{"completions": [], "embeddings": [{"axis": 1, "toward": 1, "texts": ["a"]}]}', "own"),
        ('{"completions": [], "embeddings": [{"axis": 0, "texts": ["a", "a"]}]}', "repeated"),
        ('{"completions": [], "extra": 1}', "only the keys completions and embeddings"),
        ('{"embeddings": []}', "an object with completions"),
    ],
    ids=["no-texts", "negative-axis", "toward-own-axis", "repeated-text", "extra-key", "no-routes"],
)
def test_script_file_refuses_a_malformed_document(tmp_path: Path, text: str, message: str) -> None:
    script = tmp_path / "case.json"
    script.write_text(text)
    with pytest.raises(LlmEdgeError, match=message):
        llm_edge.load_script(script)


def test_script_file_refuses_bytes_that_are_not_utf8(tmp_path: Path) -> None:
    script = tmp_path / "case.json"
    script.write_bytes(b'{"completions": ["\xff"]}')
    with pytest.raises(LlmEdgeError, match="case.json: the script is not UTF-8"):
        llm_edge.load_script(script)


def test_script_file_loads_routes_and_pinned_groups(tmp_path: Path) -> None:
    script = tmp_path / "case.json"
    groups = [{"axis": 1, "texts": ["a", "b"]}, {"axis": 1, "toward": 2, "texts": ["c"]}]
    script.write_text(json.dumps({"completions": list(ROUTES), "embeddings": groups}))
    loaded = llm_edge.load_script(script)
    assert loaded.completions == list(ROUTES)
    assert loaded.embeddings == {"a": (1,), "b": (1,), "c": (1, 2)}
    with LlmEdge(dim=DIM) as running:
        with pytest.raises(LlmEdgeError, match="names an axis outside 8"):
            running.script([], {"far": (DIM,)})


def test_pages_left_counts_the_unserved_pages_and_script_resets_them(edge: LlmEdge) -> None:
    assert edge.pages_left() == len(EXTRACTION_PAGES) + 1
    with _client(edge) as client:
        client.post(COMPLETIONS_PATH, content=_chat_body(DREAM_MARKER, "text"))
    assert edge.pages_left() == len(EXTRACTION_PAGES)
    edge.script([])
    assert edge.pages_left() == 0


def test_a_route_whose_pages_are_used_up_is_refused(edge: LlmEdge) -> None:
    with _client(edge) as client:
        statuses = [
            client.post(COMPLETIONS_PATH, content=_chat_body(DREAM_MARKER, "text")).status_code
            for _ in range(2)
        ]
    assert statuses == [200, 404], "an exhausted route answered a page it was never given"
    assert [(hit["route"], hit["page"]) for hit in edge.hits()] == [
        ("dream_plan", 0),
        ("dream_plan", None),
    ]


def test_engine_startup_entry_maps_each_switch_on_its_own() -> None:
    stores = recorder_v3_stores.run_stores("run_d4")
    block = {"engines": {"code_index": True}, "config": {"test_mode": True}}
    entry = recorder_v3_stores.engine_startup_entry(
        block, stores=stores, edge_base_url="http://127.0.0.1:47012/v1", embedding_dim=DIM
    )
    config = entry["config"]
    assert (config["code_index.enabled"], config["test_mode"]) == (True, True)
    assert "memory.dream.enabled" not in config, "an undeclared switch was written"
    assert not any(key.startswith("databases.falkordb.") for key in config), (
        "the graph is configured although the family left it off"
    )
    assert "falkordb_password" not in entry[recorder_v3_stores.ENGINE_RUN_KEY]
    assert "engines" not in entry
    owned = {"engines": {"memory": True}, "config": {"databases.qdrant.url": "http://x:1"}}
    with pytest.raises(recorder_v3_stores.EngineStartupError, match="the engines own"):
        recorder_v3_stores.engine_startup_entry(
            owned, stores=stores, edge_base_url="http://127.0.0.1:47012/v1", embedding_dim=DIM
        )


def test_graph_only_engine_preserves_catalog_vector_config() -> None:
    stores = recorder_v3_stores.run_stores("run_d5")
    vector_config = {
        "ai.embeddings.model": "catalog-embedding",
        "databases.qdrant.url": "http://127.0.0.1:47013",
    }
    entry = recorder_v3_stores.engine_startup_entry(
        {"engines": {"graph": True}, "config": vector_config},
        stores=stores,
        edge_base_url="http://127.0.0.1:47012/v1",
        embedding_dim=DIM,
    )
    for key, value in vector_config.items():
        assert entry["config"][key] == value
    assert entry["config"]["databases.falkordb.graph_name"] == stores.graph_name


def test_graph_only_engine_refuses_family_falkor_config() -> None:
    block = {"engines": {"graph": True}, "config": {"databases.falkordb.host": "fixture.invalid"}}
    with pytest.raises(recorder_v3_stores.EngineStartupError, match="the engines own"):
        recorder_v3_stores.refuse_engine_owned_keys(block)


def test_graph_only_engine_refuses_its_canonical_secret_name() -> None:
    block = {"engines": {"graph": True}, "secrets": ["falkordb_password"]}
    with pytest.raises(
        recorder_v3_stores.EngineStartupError, match="family secrets names 'falkordb_password'"
    ):
        recorder_v3_stores.refuse_engine_owned_keys(block)


@pytest.mark.parametrize("key", ["memory.enabled", "databases.qdrant.url"])
def test_engine_startup_refuses_owned_keys_in_sql_before_writes(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, key: str
) -> None:
    startup = Mock()
    pilot = Mock()
    monkeypatch.setattr("tests.contracts.recorder_v3_support.apply_startup", startup)
    monkeypatch.setattr(recorder_v3_startup, "apply_pilot_startup", pilot)
    (tmp_path / "engine.sql").write_text(f"SELECT '{key}';\n", encoding="utf-8")

    with pytest.raises(recorder_v3_stores.EngineStartupError, match="engine.sql.*the engines own"):
        recorder_v3_startup.apply_family_startup(
            {"engines": {"memory": True}, "sql": ["engine.sql"]},
            database=Mock(spec=PostgresHubDatabase),
            home=tmp_path,
            project_root=tmp_path,
            machine_id="test-machine",
            seed_dir=tmp_path,
        )
    startup.assert_not_called()
    pilot.assert_not_called()


def test_completions_switch_routes_the_memory_features_to_one_edge_endpoint() -> None:
    stores = recorder_v3_stores.run_stores("run_c5")
    base = "http://127.0.0.1:47012/v1"
    block = {"engines": {"memory": True, "completions": True}}
    entry = recorder_v3_stores.engine_startup_entry(
        block, stores=stores, edge_base_url=base, embedding_dim=DIM
    )
    run = entry[recorder_v3_stores.ENGINE_RUN_KEY]
    assert run["completions"] == {"api_base": base, "model": recorder_v3_stores.EDGE_CHAT_MODEL}
    assert not any(key.startswith("ai.generation.") for key in entry["config"]), (
        "the endpoint is written at run time, not in the family config"
    )
    without = recorder_v3_stores.engine_startup_entry(
        {"engines": {"memory": True}}, stores=stores, edge_base_url=base, embedding_dim=DIM
    )
    assert "completions" not in without[recorder_v3_stores.ENGINE_RUN_KEY]
    owned = {"engines": {"completions": True}, "config": {"memory.kg.candidates": ["x"]}}
    with pytest.raises(recorder_v3_stores.EngineStartupError, match="the engines own"):
        recorder_v3_stores.engine_startup_entry(
            owned, stores=stores, edge_base_url=base, embedding_dim=DIM
        )


def test_run_stores_are_unique_per_run_on_the_test_stack() -> None:
    first = recorder_v3_stores.run_stores("run_a1")
    second = recorder_v3_stores.run_stores("run_b2")
    names = ("graph_name", "collection_prefix", "memory_collection", "tool_collection")
    first_names = {getattr(first, name) for name in names}
    second_names = {getattr(second, name) for name in names}
    assert first_names.isdisjoint(second_names), "two runs share a store name"
    assert first_names.isdisjoint(DEFAULT_GRAPH_NAMES | DEFAULT_COLLECTIONS)
    assert all("run_a1" in value for value in first_names)
    assert (first.falkor_host, first.falkor_port) == ("127.0.0.1", 26379)
    assert httpx.URL(first.qdrant_url).port == 26333


def _closed_loopback_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as probe:
        probe.bind(("127.0.0.1", 0))
        return int(probe.getsockname()[1])


class _FakeGraphs:
    """A FalkorDB stand-in that lists the given graphs and records each graph it deletes."""

    def __init__(self, listed: list[str], *, fail: bool = False) -> None:
        self.listed = listed
        self.fail = fail
        self.deleted: list[str] = []

    def connect(self, **_options: object) -> _FakeGraphs:
        return self

    def list_graphs(self) -> list[str]:
        if self.fail:
            raise RedisConnectionError("the graph store is unreachable")
        return list(self.listed)

    def select_graph(self, name: str) -> _FakeGraph:
        return _FakeGraph(self, name)


@dataclasses.dataclass
class _FakeGraph:
    graphs: _FakeGraphs
    name: str

    def delete(self) -> None:
        self.graphs.deleted.append(self.name)


def _unreachable_qdrant_runs(*tokens: str) -> list[recorder_v3_stores.RunStores]:
    unreachable = f"http://127.0.0.1:{_closed_loopback_port()}"
    return [
        dataclasses.replace(recorder_v3_stores.run_stores(token), qdrant_url=unreachable)
        for token in tokens
    ]


def _logged_failures(caplog: pytest.LogCaptureFixture) -> list[str]:
    return [
        record.getMessage()
        for record in caplog.records
        if record.name == recorder_v3_engines.__name__ and record.exc_info is not None
    ]


def test_graph_only_engine_cleanup_removes_only_the_owned_graph(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(recorder_v3_engines, "_stores", [])
    monkeypatch.setattr(recorder_v3_engines, "_register_cleanup", Mock())
    monkeypatch.setattr(
        recorder_v3_engines, "shared_edge", Mock(return_value=Mock(base_url="http://127.0.0.1:1"))
    )
    monkeypatch.setattr(recorder_v3_engines, "apply_engine_startup", Mock())
    qdrant_cleanup = Mock()
    monkeypatch.setattr(recorder_v3_engines, "remove_collections", qdrant_cleanup)
    stores = recorder_v3_engines.apply_engines(
        {"graph": True},
        database=Mock(spec=PostgresHubDatabase),
        home=tmp_path,
        project_root=tmp_path,
        machine_id="test-machine",
    )
    assert stores.graph_name == f"corpus_kg_{stores.token}"
    graphs = _FakeGraphs([stores.graph_name, "sibling_graph"])
    connect = Mock(side_effect=graphs.connect)
    monkeypatch.setattr(recorder_v3_engines, "FalkorDB", connect)

    assert recorder_v3_engines.remove_issued_stores(recorder_v3_engines.issued_stores()) == []
    qdrant_cleanup.assert_not_called()
    assert graphs.deleted == [stores.graph_name]
    assert connect.call_args.kwargs["host"] == "127.0.0.1"
    assert connect.call_args.kwargs["port"] == 26379


def test_store_cleanup_failures_are_logged_per_run_and_the_rest_still_run(
    caplog: pytest.LogCaptureFixture, monkeypatch: pytest.MonkeyPatch
) -> None:
    issued = _unreachable_qdrant_runs("run_e5", "run_f6")
    graphs = _FakeGraphs([])
    monkeypatch.setattr(recorder_v3_engines, "FalkorDB", graphs.connect)
    with caplog.at_level(logging.ERROR, logger=recorder_v3_engines.__name__):
        failed = recorder_v3_engines.remove_issued_stores(issued)
    assert failed == ["run_e5", "run_f6"], f"the failed cleanups are {failed}"
    logged = _logged_failures(caplog)
    assert len(logged) == 2, f"the cleanup logged {logged}"
    assert "run_e5" in logged[0] and "run_f6" in logged[1], f"the cleanup logged {logged}"


def test_a_qdrant_cleanup_failure_still_deletes_the_runs_graph(
    caplog: pytest.LogCaptureFixture, monkeypatch: pytest.MonkeyPatch
) -> None:
    issued = _unreachable_qdrant_runs("run_g7", "run_h8")
    names = [stores.graph_name for stores in issued]
    graphs = _FakeGraphs(names)
    monkeypatch.setattr(recorder_v3_engines, "FalkorDB", graphs.connect)
    with caplog.at_level(logging.ERROR, logger=recorder_v3_engines.__name__):
        failed = recorder_v3_engines.remove_issued_stores(issued)
    assert graphs.deleted == names, f"after the Qdrant failure the cleanup deleted {graphs.deleted}"
    assert failed == ["run_g7", "run_h8"], f"the failed cleanups are {failed}"
    logged = _logged_failures(caplog)
    assert len(logged) == 2, f"the cleanup logged {logged}"
    assert "Qdrant" in logged[0] and "run_g7" in logged[0], f"the cleanup logged {logged}"


def test_a_run_whose_both_stores_fail_is_reported_once_with_each_failure_logged(
    caplog: pytest.LogCaptureFixture, monkeypatch: pytest.MonkeyPatch
) -> None:
    issued = _unreachable_qdrant_runs("run_i9")
    graphs = _FakeGraphs([], fail=True)
    monkeypatch.setattr(recorder_v3_engines, "FalkorDB", graphs.connect)
    with caplog.at_level(logging.ERROR, logger=recorder_v3_engines.__name__):
        failed = recorder_v3_engines.remove_issued_stores(issued)
    assert failed == ["run_i9"], f"the failed cleanups are {failed}"
    logged = _logged_failures(caplog)
    assert [("Qdrant" in line, "FalkorDB" in line) for line in logged] == [
        (True, False),
        (False, True),
    ], f"the cleanup logged {logged}"


def _resolved_config(
    database: PostgresHubDatabase, home: Path
) -> tuple[DaemonConfig, ConfigReadSnapshot]:
    repository = ConfigRepository(database, secret_store=SecretStore(database, gobby_home=home))
    repository.reconcile_registry()
    snapshot = repository.read()
    config = repository.runtime_candidate(dict(snapshot.overrides), snapshot.secret_bindings)
    return config, snapshot


def _collection(managed: Mapping[str, object], kind: str) -> str:
    """The collection the daemon opens for ``kind``: the completed switch's, else the kind."""
    record = managed.get(EMBEDDING_SWITCH_COMPLETED_KEY)
    if not isinstance(record, CompletedSwitchRecord):
        return kind
    return record.physical_names[kind]


def test_engine_startup_turns_on_memory_graph_dream_code_index_and_sandbox_switch(
    postgres_db: PostgresHubDatabase, tmp_path: Path
) -> None:
    project_root = tmp_path / "project"
    project_root.mkdir()
    home = tmp_path / "home"
    home.mkdir()
    e2e.build_e2e_project(project_root, git=False)
    e2e._seed_e2e_runtime_state(postgres_db, project_root)
    seeded, _ = _resolved_config(postgres_db, home)
    assert (seeded.memory.dream.enabled, seeded.code_index.enabled) == (False, False)

    stores = recorder_v3_stores.run_stores("run_c3")
    edge_url = "http://127.0.0.1:47011/v1"
    entry: dict[str, Any] = recorder_v3_stores.engine_startup_entry(
        ENGINES_BLOCK, stores=stores, edge_base_url=edge_url, embedding_dim=DIM
    )
    recorder_v3_stores.apply_engine_startup(
        entry,
        database=postgres_db,
        home=home,
        project_root=project_root,
        machine_id=E2E_MACHINE_ID,
    )
    config, snapshot = _resolved_config(postgres_db, home)

    assert config.memory.dream.enabled is True, "the startup left dream off"
    assert config.code_index.enabled is True, "the startup left the code index off"
    assert config.memory.enabled is True
    assert web_chat_sandbox_config(config).enabled is False
    assert (config.embeddings.api_base, config.embeddings.dim) == (edge_url, DIM)
    falkor = config.databases.falkordb
    assert is_falkordb_enabled(config.databases), "the startup left the graph off"
    assert (falkor.host, falkor.port, falkor.graph_name) == ("127.0.0.1", 26379, stores.graph_name)
    qdrant = config.databases.qdrant
    assert (qdrant.url, qdrant.collection_prefix) == (stores.qdrant_url, stores.collection_prefix)
    managed = managed_embedding_projection(snapshot)
    assert (_collection(managed, "memories"), _collection(managed, "tool_embeddings")) == (
        stores.memory_collection,
        stores.tool_collection,
    )


def test_completions_startup_writes_the_edge_endpoint_candidates_and_bundled_prompts(
    postgres_db: PostgresHubDatabase, tmp_path: Path
) -> None:
    from gobby.prompts.loader import PromptLoader

    project_root = tmp_path / "project"
    project_root.mkdir()
    home = tmp_path / "home"
    home.mkdir()
    e2e.build_e2e_project(project_root, git=False)
    e2e._seed_e2e_runtime_state(postgres_db, project_root)
    assert not PromptLoader(postgres_db).exists("memory/extract_entities")
    edge_url = "http://127.0.0.1:47013/v1"
    entry: dict[str, Any] = recorder_v3_stores.engine_startup_entry(
        {"engines": {"memory": True, "completions": True}},
        stores=recorder_v3_stores.run_stores("run_c6"),
        edge_base_url=edge_url,
        embedding_dim=DIM,
    )
    recorder_v3_stores.apply_engine_startup(
        entry,
        database=postgres_db,
        home=home,
        project_root=project_root,
        machine_id=E2E_MACHINE_ID,
    )
    config, _ = _resolved_config(postgres_db, home)

    endpoint = config.ai.generation.endpoints[recorder_v3_stores.EDGE_ENDPOINT]
    assert (endpoint.api_base, endpoint.model) == (edge_url, recorder_v3_stores.EDGE_CHAT_MODEL)
    candidate = recorder_v3_stores.EDGE_CANDIDATE
    for feature in (config.memory.kg, config.memory.dream):
        chosen = [getattr(item, "candidate", item) for item in feature.candidates]
        assert chosen == [candidate]
    loader = PromptLoader(postgres_db)
    assert all(loader.exists(f"memory/{name}") for name in ("extract_entities", "dream"))
