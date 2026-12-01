"""Run-unique graph and vector stores, and the engine startup a recording family declares.

A family that records memory, graph, dream, code-index or web chat cases declares an ``engines``
startup key in the manifest, a map from switch to the value the family needs:
``memory``, ``graph``, ``dream`` and ``code_index`` (true turns the engine on),
``web_chat_sandbox`` (false turns the web chat sandbox off) and ``completions`` (true routes the
memory graph extraction and the dream planner to the edge's chat completions, through one named
generation endpoint whose ``api_base`` is the edge). The manifest holds only these
switches. Every value that differs per run is added at run time by ``engine_startup_entry``:
memory embeddings at the loopback LLM edge, FalkorDB and Qdrant on the docker test stack (FalkorDB
on 26379, Qdrant on 26333) with names unique to the run, and the store password the test stack
uses. ``apply_engine_startup`` writes the result before the daemon starts, after the e2e seed,
so the family's values override the seed's (which turns dream and code index off).

Each switch is applied on its own, so a family names only the switches it needs. Embeddings
point at the edge when memory or the code index is on, and Qdrant is configured for either.
The memory and tool-embedding collections are named by a completed embedding switch record,
because ``databases.qdrant.collection_prefix`` names only the code-symbol collections; the record
binds the run's physical names (``<kind>@<run id>``) to the edge embedding values, written with
them in one revision as the switch owner does. The graph is on only when a FalkorDB password
resolves, so the graph switch stores the test stack's password as the ``databases.falkordb``
secret, under the run home the daemon decrypts with.

Nothing here reaches a live store: the ports are the test stack's, and every graph name,
collection prefix and collection name carries the run token.
"""

from __future__ import annotations

import os
import re
import secrets
from collections.abc import Mapping
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from gobby.config.embedding_keys import (
    AI_EMBEDDING_API_BASE_KEY,
    AI_EMBEDDING_CATALOG_KEY,
    AI_EMBEDDING_DIM_KEY,
    AI_EMBEDDING_MODEL_KEY,
    AI_EMBEDDING_QUERY_PREFIX_KEY,
    EMBEDDING_SWITCH_COMPLETED_KEY,
)
from gobby.config.persistence import QdrantConfig
from gobby.memory.collection_names import CollectionNameResolver
from gobby.storage.config_mutations import (
    ConfigMutations,
    ConfigPatch,
    SecretUpdate,
    config_key_to_secret_name,
)
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.secrets import SecretStore

TEST_STACK_HOST = "127.0.0.1"
FALKOR_TEST_PORT = 26379
QDRANT_TEST_PORT = 26333
ENGINES_KEY = "engines"
ENGINE_SWITCHES = ("memory", "graph", "dream", "code_index", "web_chat_sandbox", "completions")
# The run-time values ``engine_startup_entry`` adds; never in a manifest, stripped before the
# family's own startup keys are applied.
ENGINE_RUN_KEY = "engine_run"
EDGE_EMBEDDING_MODEL = "corpus-embed"
EDGE_CHAT_MODEL = "corpus-chat"
EDGE_ENDPOINT = "corpus-edge"
EDGE_CANDIDATE = f"endpoint:{EDGE_ENDPOINT}/{EDGE_CHAT_MODEL}"
# The model-backed memory features the completions switch routes to the edge endpoint.
COMPLETION_FEATURE_KEYS = ("memory.kg.candidates", "memory.dream.candidates")
# The test stack's FalkorDB password: docker-compose.test.yml's default, or the override the
# stack was started with (CONTRIBUTING.md, isolated test services).
FALKOR_PASSWORD_VARIABLES = ("GOBBY_TEST_FALKOR_PASSWORD", "GOBBY_FALKORDB_TEST_PASSWORD")
FALKOR_TEST_PASSWORD_DEFAULT = "gobby_test"
FALKOR_PASSWORD_KEY = "databases.falkordb.password"
_TOKEN = re.compile(r"[a-z0-9_]+")
_SWITCH_CONFIG = {
    "memory": "memory.enabled",
    "dream": "memory.dream.enabled",
    "code_index": "code_index.enabled",
    "web_chat_sandbox": "web_chat_sandbox.enabled",
}


class EngineStartupError(ValueError):
    """An engines block is malformed, or startup names a key the engines own."""


def uses_vector_store(switches: Mapping[str, bool]) -> bool:
    """Whether the selected engines use the harness embedding edge and Qdrant."""
    return switches.get("memory", False) or switches.get("code_index", False)


def refuse_engine_owned_keys(block: Mapping[str, Any], *, seed_dir: Path | None = None) -> None:
    """Refuse a startup block with ``engines`` that also declares what the engines own.

    The run-time key and every engine-owned config key come from the harness alone, so a
    block declaring one is refused before anything of it is written.
    """
    if ENGINES_KEY not in block:
        return
    if ENGINE_RUN_KEY in block:
        raise EngineStartupError(f"{ENGINE_RUN_KEY} is added at run time, never declared")
    switches = _switches(block[ENGINES_KEY])
    exact_keys = {key for switch, key in _SWITCH_CONFIG.items() if switch in switches}
    prefixes: list[str] = []
    if uses_vector_store(switches):
        prefixes.extend(("ai.embeddings.", "databases.qdrant."))
    if switches.get("graph"):
        prefixes.append("databases.falkordb.")
    if switches.get("completions"):
        prefixes.append(f"ai.generation.endpoints.{EDGE_ENDPOINT}.")
        exact_keys.update(COMPLETION_FEATURE_KEYS)
    namespaces = tuple(prefixes)

    def owns_key(key: str) -> bool:
        return key in exact_keys or key.startswith(namespaces)

    for key in sorted(block.get("config") or {}):
        if owns_key(key):
            raise EngineStartupError(f"the family config names {key!r}, which the engines own")

    secret_names = (
        {config_key_to_secret_name(FALKOR_PASSWORD_KEY)} if switches.get("graph") else set()
    )
    for name in sorted(block.get("secrets") or []):
        if name in secret_names or owns_key(name):
            raise EngineStartupError(f"the family secrets names {name!r}, which the engines own")

    if sql := block.get("sql"):
        from tests.contracts.corpus_v3 import V3_DIR
        from tests.contracts.recorder_v3_startup import _startup_sql_paths

        if seed_dir is None or "code_index_project" in block:
            seed_dir = V3_DIR / "seeds"
        for name, path in _startup_sql_paths(sql, seed_dir):
            # Startup SQL may name a key in a SQL literal or inside a JSON value.
            for key in re.findall(r"[\w.-]+", path.read_text(encoding="utf-8")):
                if key in secret_names or owns_key(key):
                    raise EngineStartupError(
                        f"the startup sql file {name} names {key!r}, which the engines own"
                    )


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
    has_qdrant: bool = True
    has_graph: bool = True


def new_run_token() -> str:
    """A fresh run token: ``run_`` and 12 hex digits."""
    return f"run_{secrets.token_hex(6)}"


def _embedding_run_id(token: str) -> str:
    return f"corpus_{token}"


def run_stores(token: str) -> RunStores:
    """The run-unique store names for the run ``token`` (lower-case letters, digits, ``_``)."""
    if not _TOKEN.fullmatch(token):
        raise EngineStartupError(f"run token {token!r} is not lower-case letters, digits and _")
    resolver = CollectionNameResolver()
    run_id = _embedding_run_id(token)
    qdrant_url = QdrantConfig(url=f"http://{TEST_STACK_HOST}:{QDRANT_TEST_PORT}").url
    assert qdrant_url is not None
    return RunStores(
        token=token,
        falkor_host=TEST_STACK_HOST,
        falkor_port=FALKOR_TEST_PORT,
        graph_name=f"corpus_kg_{token}",
        qdrant_url=qdrant_url,
        collection_prefix=f"code_symbols_{token}_",
        memory_collection=resolver.physical_name("memories", run_id),
        tool_collection=resolver.physical_name("tool_embeddings", run_id),
    )


def _switches(value: Any) -> dict[str, bool]:
    if not isinstance(value, Mapping) or not value:
        raise EngineStartupError("engines must be a non-empty object of switches")
    unknown = sorted(set(value) - set(ENGINE_SWITCHES))
    if unknown:
        raise EngineStartupError(f"engines has unknown switch {unknown[0]!r}")
    if not all(isinstance(flag, bool) for flag in value.values()):
        raise EngineStartupError("each engines switch is true or false")
    return {str(name): bool(flag) for name, flag in value.items()}


def falkor_test_password() -> str:
    for variable in FALKOR_PASSWORD_VARIABLES:
        value = os.environ.get(variable)
        if value:
            return value
    return FALKOR_TEST_PASSWORD_DEFAULT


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
    entry = {key: value for key, value in block.items() if key != ENGINES_KEY}
    if ENGINES_KEY not in block:
        return entry
    refuse_engine_owned_keys(block)
    switches = _switches(block[ENGINES_KEY])
    config: dict[str, Any] = dict(block.get("config", {}) or {})
    for switch, key in _SWITCH_CONFIG.items():
        if switch in switches:
            config[key] = switches[switch]
    run: dict[str, Any] = {}
    if uses_vector_store(switches):
        config["databases.qdrant.url"] = stores.qdrant_url
        config["databases.qdrant.collection_prefix"] = stores.collection_prefix
        run["embeddings"] = {
            "api_base": edge_base_url,
            "model": EDGE_EMBEDDING_MODEL,
            "dim": embedding_dim,
            "run_id": _embedding_run_id(stores.token),
            "physical_names": {
                "memories": stores.memory_collection,
                "tool_embeddings": stores.tool_collection,
            },
        }
    if switches.get("graph"):
        config["databases.falkordb.host"] = stores.falkor_host
        config["databases.falkordb.port"] = stores.falkor_port
        config["databases.falkordb.graph_name"] = stores.graph_name
        run["falkordb_password"] = falkor_test_password()
    if switches.get("completions"):
        run["completions"] = {"api_base": edge_base_url, "model": EDGE_CHAT_MODEL}
    entry["config"] = config
    if run:
        entry[ENGINE_RUN_KEY] = run
    return entry


def _apply_engine_run(run: Mapping[str, Any], *, database: PostgresHubDatabase, home: Path) -> None:
    """Write the run-time engine values in one revision, secrets under the run home."""
    mutations = ConfigMutations(database, secret_store=SecretStore(database, gobby_home=home))
    revision = mutations.repository.current_revision()
    values: dict[str, object] = {}
    secret_updates: dict[str, SecretUpdate] = {}
    embeddings = run.get("embeddings")
    if isinstance(embeddings, Mapping):
        current = mutations.repository.read().values
        values.update(
            {
                AI_EMBEDDING_API_BASE_KEY: embeddings["api_base"],
                AI_EMBEDDING_MODEL_KEY: embeddings["model"],
                AI_EMBEDDING_DIM_KEY: embeddings["dim"],
                EMBEDDING_SWITCH_COMPLETED_KEY: {
                    "run_id": embeddings["run_id"],
                    "committed_revision": revision + 1,
                    "physical_names": dict(embeddings["physical_names"]),
                    "old_physical_names": {},
                    "caught_up_watermark": 0,
                    "catalog_key": current.get(AI_EMBEDDING_CATALOG_KEY),
                    "target_dim": embeddings["dim"],
                    "target_model": embeddings["model"],
                    "target_query_prefix": current.get(AI_EMBEDDING_QUERY_PREFIX_KEY),
                    "target_api_base": embeddings["api_base"],
                },
            }
        )
    completions = run.get("completions")
    if isinstance(completions, Mapping):
        from gobby.prompts.sync import sync_bundled_prompts

        # The model-backed features render bundled prompts, which the e2e seed leaves unsynced.
        synced = sync_bundled_prompts(database)
        if synced.get("errors"):
            raise EngineStartupError(f"the bundled prompts did not sync: {synced['errors']}")
        endpoint = f"ai.generation.endpoints.{EDGE_ENDPOINT}"
        values.update(
            {
                f"{endpoint}.protocol": "openai-compatible",
                f"{endpoint}.wire_api": "chat-completions",
                f"{endpoint}.api_base": completions["api_base"],
                f"{endpoint}.model": completions["model"],
                # The candidates name the endpoint, so they are written in its revision.
                **{key: [EDGE_CANDIDATE] for key in COMPLETION_FEATURE_KEYS},
            }
        )
    password = run.get("falkordb_password")
    if isinstance(password, str):
        secret_updates[FALKOR_PASSWORD_KEY] = SecretUpdate(password)
    if not values and not secret_updates:
        return
    mutations.patch_internal(
        expected_revision=revision,
        patch=ConfigPatch(values=values, secrets=secret_updates),
        source="corpus-startup",
    )


def apply_engine_startup(
    entry: Mapping[str, Any],
    *,
    database: PostgresHubDatabase,
    home: Path,
    project_root: Path,
    machine_id: str,
    signer_secrets: Mapping[str, str] | None = None,
) -> None:
    """Apply a run's engine startup entry: the family's other startup keys, then the engines.

    The family's own keys go first through ``apply_family_startup``, whose config patch reads
    no secret this run stores; the run-time engine values follow in one revision of their own.
    An ``engines`` key that ``engine_startup_entry`` has not turned into run values is refused,
    so no switch is silently dropped.
    """
    from tests.contracts.recorder_v3_startup import apply_family_startup

    if ENGINES_KEY in entry:
        raise EngineStartupError("an engines block is applied through engine_startup_entry")
    family = {key: value for key, value in entry.items() if key != ENGINE_RUN_KEY}
    apply_family_startup(
        family,
        database=database,
        home=home,
        project_root=project_root,
        machine_id=machine_id,
        signer_secrets=signer_secrets,
    )
    run = entry.get(ENGINE_RUN_KEY)
    if isinstance(run, Mapping):
        _apply_engine_run(run, database=database, home=home)
