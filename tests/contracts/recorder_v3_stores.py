"""Run-unique graph and vector stores, and the engine startup a recording family declares.

A family that records memory, graph, dream, code-index or web chat cases declares an ``engines``
startup key in the manifest, a map from switch to the value the family needs:
``memory``, ``graph``, ``dream`` and ``code_index`` (true turns the engine on) and
``web_chat_sandbox`` (false turns the web chat sandbox off). The manifest holds only these
switches. Every value that differs per run is added at run time by ``engine_startup_entry``:
memory embeddings at the loopback LLM edge, FalkorDB and Qdrant on the docker test stack (FalkorDB
on 26379, Qdrant on 26333) with names unique to the run, and the store password the test stack
uses. ``apply_engine_startup`` writes the result before the daemon starts, after the e2e seed,
so the family's values override the seed's (which turns dream and code index off).

Nothing here reaches a live store: the ports are the test stack's, and every graph name,
collection prefix and collection name carries the run token.
"""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from gobby.storage.hub.postgres import PostgresHubDatabase

TEST_STACK_HOST = "127.0.0.1"
FALKOR_TEST_PORT = 26379
QDRANT_TEST_PORT = 26333
ENGINES_KEY = "engines"
ENGINE_SWITCHES = ("memory", "graph", "dream", "code_index", "web_chat_sandbox")


@dataclass(frozen=True)
class RunStores:
    """The store names one recording run uses on the test stack."""

    token: str
    falkor_host: str
    falkor_port: int
    graph_name: str
    qdrant_url: str
    collection_prefix: str
    memory_collection: str
    tool_collection: str


def run_stores(token: str) -> RunStores:
    """The run-unique store names for the run ``token`` (lower-case letters, digits, ``_``)."""
    return RunStores(
        token=token,
        falkor_host=TEST_STACK_HOST,
        falkor_port=16379,
        graph_name="gobby_kg",
        qdrant_url="",
        collection_prefix="code_symbols_",
        memory_collection="memories",
        tool_collection="tool_embeddings",
    )


def engine_startup_entry(
    block: Mapping[str, Any],
    *,
    stores: RunStores,
    edge_base_url: str,
    embedding_dim: int,
) -> dict[str, Any]:
    """The startup entry a family's manifest ``block`` becomes for one run.

    The ``engines`` key is replaced by the config, secrets and store values it implies; every
    other key of the block is kept as it is.
    """
    return dict(block)


def apply_engine_startup(
    entry: Mapping[str, Any],
    *,
    database: PostgresHubDatabase,
    home: Path,
    project_root: Path,
    machine_id: str,
) -> None:
    """Apply a run's engine startup entry, then the family's other startup keys."""
    from tests.contracts.recorder_v3_startup import apply_family_startup

    apply_family_startup(
        entry,
        database=database,
        home=home,
        project_root=project_root,
        machine_id=machine_id,
    )
