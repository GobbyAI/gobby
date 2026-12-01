"""The daemon reads the code-index graph's project namespaces itself, for maintenance."""

from __future__ import annotations

import re
import uuid
from pathlib import Path

import pytest
from falkordb import FalkorDB

from gobby.code_index.graph_namespaces import (
    CODE_GRAPH_NAME,
    CODE_GRAPH_NODE_LABELS,
    list_graph_namespaces,
)
from tests.fixtures.falkor_store import isolated_falkor_or_skip

pytestmark = pytest.mark.unit

_CRATES = Path(__file__).resolve().parents[2] / "crates"


def test_node_labels_match_the_rust_namespace_clear() -> None:
    source = (_CRATES / "gcode/src/graph/code_graph/write/deletion.rs").read_text()
    match = re.search(
        r"pub\(crate\) const NODE_LABELS: \[&str; \d+\] = \[(?P<body>[^\]]*)\];", source
    )
    assert match is not None, "the Rust NODE_LABELS declaration moved"
    rust_labels = tuple(re.findall(r'"([A-Za-z_]+)"', match["body"]))
    assert CODE_GRAPH_NODE_LABELS == rust_labels


def test_graph_name_matches_the_rust_code_graph_name() -> None:
    source = (_CRATES / "gcore/src/config/mod.rs").read_text()
    match = re.search(r'pub const CODE_GRAPH_NAME: &str = "([^"]+)";', source)
    assert match is not None, "the Rust CODE_GRAPH_NAME declaration moved"
    assert CODE_GRAPH_NAME == match[1]


@pytest.mark.integration
@pytest.mark.asyncio
async def test_lists_code_label_namespaces_only_without_creating_the_graph() -> None:
    store = isolated_falkor_or_skip()
    graph_name = f"gobby_code_namespaces_{uuid.uuid4().hex}"
    client = FalkorDB(host=store.host, port=store.port, password=store.password, socket_timeout=10)

    async def listed() -> list[str]:
        return await list_graph_namespaces(
            host=store.host, port=store.port, password=store.password, graph_name=graph_name
        )

    try:
        assert await listed() == []
        assert graph_name not in client.list_graphs(), "a listing never creates the graph"

        expected = sorted(str(uuid.uuid4()) for _ in CODE_GRAPH_NODE_LABELS)
        graph = client.select_graph(graph_name)
        for label, project_id in zip(CODE_GRAPH_NODE_LABELS, expected, strict=True):
            graph.query(f"CREATE (:{label} {{project: $id}})", {"id": project_id})
        graph.query("CREATE (:MemoryEntity {project: $id})", {"id": str(uuid.uuid4())})
        graph.query("CREATE (:CodeFile {path: 'no-project'})")

        assert await listed() == expected
    finally:
        if graph_name in client.list_graphs():
            client.select_graph(graph_name).delete()
        client.close()
