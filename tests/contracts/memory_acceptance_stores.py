"""Use the recorder's isolated engines and grouping with the Rust serving harness."""

from __future__ import annotations

import asyncio
import json
import os
import sys
from pathlib import Path
from urllib.parse import unquote, urlsplit

from gobby.ai.embedding_switch import managed_embedding_projection
from gobby.config.embedding_keys import (
    AI_EMBEDDING_CATALOG_KEY,
    EMBEDDING_SWITCH_COMPLETED_KEY,
)
from gobby.config.runtime import ConfigRuntime
from gobby.config.runtime_active_state import ActiveStatePublisher
from gobby.deployment import deployment_token
from gobby.storage.config_mutations import ConfigMutations, ConfigPatch
from gobby.storage.config_repository import ConfigRepository
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.secrets import SecretStore
from tests.contracts.corpus_v3 import load_manifest
from tests.contracts.llm_edge import LlmEdge
from tests.contracts.pilot_replay import group_startup, select_plan
from tests.contracts.recorder_v3 import read_template
from tests.contracts.recorder_v3_engines import (
    EDGE_EMBEDDING_DIM,
    remove_collections,
    remove_graph,
    store_cleanup_client,
)
from tests.contracts.recorder_v3_stores import (
    RunStores,
    apply_engine_startup,
    engine_startup_entry,
    new_run_token,
    run_stores,
)
from tests.fixtures.hub_guard import check_derived_url, check_test_hub

CORPUS = Path(__file__).parent / "v3"
SWITCH_CATALOG_KEY = "qwen3-0.6b-q8"


def print_groups(names: list[str]) -> None:
    inventory = load_manifest(CORPUS)
    selected = {f"{name}.json" for name in names}
    documents = [
        read_template(CORPUS / "templates" / path)
        for path in inventory["cases"]
        if path in selected
    ]
    plan = select_plan(documents, inventory, family="memory", cases=names)
    print(json.dumps(list(plan.groups.items())), flush=True)


def own_qdrant_inventory(stores: RunStores) -> tuple[set[str], set[str]]:
    with store_cleanup_client(stores.qdrant_url) as client:
        collections = client.get("/collections").raise_for_status().json()["result"]["collections"]
        aliases = client.get("/aliases").raise_for_status().json()["result"]["aliases"]
    owned = {item["name"] for item in collections if stores.token in item["name"]}
    owned_aliases = {row["alias_name"] for row in aliases if stores.token in row["alias_name"]}
    if any(
        row["collection_name"] in owned and row["alias_name"] not in owned_aliases
        for row in aliases
    ):
        raise RuntimeError("a foreign alias names a Memory acceptance collection")
    return owned, owned_aliases


def clean_stores(stores: RunStores, before: tuple[set[str], set[str]]) -> None:
    try:
        _, aliases = own_qdrant_inventory(stores)
        if aliases:
            with store_cleanup_client(stores.qdrant_url) as client:
                operations = [{"delete_alias": {"alias_name": name}} for name in sorted(aliases)]
                client.post("/collections/aliases", json={"actions": operations}).raise_for_status()
        remove_collections(stores)
        if own_qdrant_inventory(stores) != before:
            raise RuntimeError("run-owned Qdrant inventory differs after cleanup")
    finally:
        remove_graph(stores)


def isolated_fixture_url(home: Path, project: Path) -> str:
    check_test_hub(os.environ["DATABASE_URL"], os.environ)
    url = os.environ["MEMORY_REPLAY_DATABASE_URL"]
    dbname = unquote(urlsplit(url).path.lstrip("/"))
    if not dbname.startswith(f"gobby_harness_{os.getppid()}_"):
        raise RuntimeError("Memory acceptance requires its Rust harness database")
    check_derived_url(url, dbname)
    home, project = home.resolve(), project.resolve()
    gateway = home.parent == project.parent and home.parent.name.startswith("gobby-full-daemon-")
    workerless = project == home / "files" and (home / ".memory-no-worker-fixture").is_file()
    if not gateway and not workerless:
        raise RuntimeError("Memory acceptance requires a disposable home and checkout")
    return url


def complete_switch(database: PostgresHubDatabase, home: Path, stores: RunStores) -> None:
    """Leave the seeded switch as its real owner does: a catalog key and both collections.

    Rust refuses a completed switch without a catalog key and does not serve vectors while a
    physical collection is missing. The JSON debug log is the witness of the recall stages.
    """
    mutations = ConfigMutations(database, secret_store=SecretStore(database, gobby_home=home))
    snapshot = mutations.repository.read()
    completed = snapshot.overrides[EMBEDDING_SWITCH_COMPLETED_KEY]
    if not isinstance(completed, dict):
        raise RuntimeError("Memory recorder startup lacks its completed embedding switch")
    mutations.patch_internal(
        expected_revision=snapshot.revision,
        patch=ConfigPatch(
            values={
                AI_EMBEDDING_CATALOG_KEY: SWITCH_CATALOG_KEY,
                EMBEDDING_SWITCH_COMPLETED_KEY: {
                    **completed,
                    "catalog_key": SWITCH_CATALOG_KEY,
                    "committed_revision": snapshot.revision + 1,
                },
                "logging.format": "json",
                "logging.level": "debug",
            }
        ),
        source="corpus-startup",
    )
    schema = {"vectors": {"size": EDGE_EMBEDDING_DIM, "distance": "Cosine"}}
    with store_cleanup_client(stores.qdrant_url) as client:
        for name in (stores.memory_collection, stores.tool_collection):
            client.put(f"/collections/{name}", json=schema).raise_for_status()


def publish_active_config(database: PostgresHubDatabase, home: Path) -> int:
    secrets = SecretStore(database, gobby_home=home)
    secrets.ensure_ready()
    repository = ConfigRepository(database, secret_store=secrets)
    repository.reconcile_registry()

    async def activate() -> int:
        runtime = ConfigRuntime(
            repository,
            managed_resolver=managed_embedding_projection,
            active_state_publisher=ActiveStatePublisher(database, secrets, deployment_token(home)),
        )
        try:
            snapshot = await runtime.start()
            return snapshot.revision
        finally:
            await runtime.close()

    return asyncio.run(activate())


def publish_fixture_config(home: Path, project: Path) -> None:
    database = PostgresHubDatabase(isolated_fixture_url(home, project))
    try:
        revision = publish_active_config(database, home)
    finally:
        database.close()
    print(f"ACTIVE {revision}", flush=True)


def serve_group(group: str, home: Path, project: Path, machine_id: str) -> None:
    url = isolated_fixture_url(home, project)
    startup = group_startup(group, "memory", load_manifest(CORPUS))
    if startup is None:
        raise RuntimeError("Memory recorder group lacks startup")
    stores = run_stores(new_run_token())
    names = (
        stores.graph_name,
        stores.collection_prefix,
        stores.memory_collection,
        stores.tool_collection,
    )
    if (
        stores.qdrant_url != "http://127.0.0.1:26333"
        or (stores.falkor_host, stores.falkor_port) != ("127.0.0.1", 26379)
        or any(stores.token not in name for name in names)
    ):
        raise RuntimeError("Memory recorder engines must use namespaced loopback test stores")
    before = own_qdrant_inventory(stores)
    if any(before):
        raise RuntimeError("Memory recorder store token is already in use")
    print(f"TOKEN {stores.token}", flush=True)
    try:
        with LlmEdge(dim=EDGE_EMBEDDING_DIM) as edge:
            if urlsplit(edge.base_url).hostname != "127.0.0.1":
                raise RuntimeError("Memory recorder model edge must use loopback")
            entry = engine_startup_entry(
                startup,
                stores=stores,
                edge_base_url=edge.base_url,
                embedding_dim=EDGE_EMBEDDING_DIM,
            )
            database = PostgresHubDatabase(url)
            try:
                apply_engine_startup(
                    entry, database=database, home=home, project_root=project, machine_id=machine_id
                )
                if (home / ".memory-no-worker-fixture").is_file():
                    complete_switch(database, home, stores)
                    publish_active_config(database, home)
            finally:
                database.close()
            print("READY", flush=True)
            sys.stdin.buffer.read(1)
    finally:
        clean_stores(stores, before)
    print(
        "CLEAN run-owned Qdrant inventory before=0 after=0; run graph removed if present",
        flush=True,
    )


if __name__ == "__main__":
    try:
        mode, *args = sys.argv[1:]
        if mode == "plan":
            print_groups(args)
        elif mode == "serve":
            group, home, project, machine_id = args
            serve_group(group, Path(home), Path(project), machine_id)
        elif mode == "publish":
            home, project = args
            publish_fixture_config(Path(home), Path(project))
        else:
            raise ValueError("unknown Memory recorder action")
    except Exception as error:
        print(f"ERROR {type(error).__name__}", flush=True)
        raise SystemExit(1) from None
