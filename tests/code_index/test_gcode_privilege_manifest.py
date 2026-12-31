"""Contract tests for the managed gcode PostgreSQL privilege inventory."""

from __future__ import annotations

import json
import re
from collections import Counter
from pathlib import Path
from typing import Any, cast

ROOT = Path(__file__).resolve().parents[2]
MANIFEST = ROOT / "crates/gcode/security/managed_postgres_privileges.json"
RUST_ROOTS = (ROOT / "crates/gcode/src", ROOT / "crates/gcore/src")
CALL_RE = re.compile(
    r"\.(query|query_one|query_opt|execute|batch_execute|prepare|prepare_cached)\s*\("
)


def _production_prefix(source: str) -> str:
    # Test-only declarations and helpers can precede more production functions.
    return re.split(r"#\[cfg\(test\)\]\s*mod\s+\w+\s*\{", source, maxsplit=1)[0]


def _postgres_call_inventory() -> dict[str, dict[str, int]]:
    inventory: dict[str, dict[str, int]] = {}
    for root in RUST_ROOTS:
        for path in sorted(root.rglob("*.rs")):
            relative = path.relative_to(ROOT).as_posix()
            if (
                "/tests/" in relative
                or "_tests/" in relative
                or path.name == "tests.rs"
                or path.name.endswith("_tests.rs")
                # External modules enabled only for tests/test support.
                or relative
                in {
                    "crates/gcode/src/graph/code_graph/read/support/falkor_store.rs",
                    "crates/gcode/src/node/hub/job_labels/serial_db.rs",
                    "crates/gcode/src/visibility/grant_fixture.rs",
                    "crates/gcode/src/visibility/pin_fixture.rs",
                    "crates/gcode/src/test_env.rs",
                }
            ):
                continue
            counts = Counter(CALL_RE.findall(_production_prefix(path.read_text())))
            if counts:
                inventory[relative] = dict(sorted(counts.items()))
    return inventory


def _load_manifest() -> dict[str, Any]:
    assert MANIFEST.exists(), "managed gcode privilege manifest is required"
    return cast(dict[str, Any], json.loads(MANIFEST.read_text()))


def test_inventory_keeps_calls_after_test_only_items() -> None:
    source = """
#[cfg(test)]
mod fixture;
#[cfg(test)]
fn reset_counter() {}
fn production() { conn.query("SELECT 1", &[]); }
#[cfg(test)]
mod tests { fn test_query() { conn.execute("SELECT 2", &[]); } }
"""
    assert Counter(CALL_RE.findall(_production_prefix(source))) == {"query": 1}


def test_manifest_covers_every_rust_database_call_at_head() -> None:
    manifest = _load_manifest()
    recorded = {entry["path"]: entry["calls"] for entry in manifest["source_inventory"]}
    assert recorded == _postgres_call_inventory()
    assert all(
        entry["classification"]
        in {"project-read", "project-write", "operator-only", "external-non-postgresql"}
        for entry in manifest["source_inventory"]
    )


def test_manifest_privileges_match_the_managed_relation_set() -> None:
    """Privilege manifest records table reads and narrow checkout updates."""
    manifest = _load_manifest()
    assert manifest["version"] == 1
    assert manifest["principal"] == "gobby_gcode_capability"
    relations = {entry["relation"]: entry for entry in manifest["relations"]}
    assert set(relations) == {
        "projects",
        "project_checkouts",
        "config_state",
        "code_indexed_projects",
        "code_indexed_project_states",
        "code_indexed_file_states",
        "code_indexed_files",
        "code_symbols",
        "code_imports",
        "code_calls",
        "code_inheritance",
        "code_content_chunks",
        "code_index_projection_cleanup_pending",
        "code_index_prune_dirty_projects",
        "code_communities",
        "code_overlay_pins",
        "code_overlay_pin_gaps",
        "tasks",
        "task_dependencies",
    }
    for relation in ("tasks", "task_dependencies"):
        assert relations[relation]["operations"] == ["SELECT"]
        assert "column_operations" not in relations[relation]
        assert relation not in manifest["explicitly_denied_relations"]
    assert relations["code_overlay_pins"] == {
        "relation": "code_overlay_pins",
        "operations": ["SELECT", "INSERT", "UPDATE", "DELETE"],
        "scope_column": "overlay_project_id",
        "machine_scope_column": "machine_id",
        "scope_note": (
            "SELECT also exposes pins referencing the bound write project's content "
            "across all machines for retention; mutations remain limited to the bound "
            "write project and issuing machine"
        ),
    }
    assert relations["code_overlay_pin_gaps"] == {
        "relation": "code_overlay_pin_gaps",
        "operations": ["SELECT", "INSERT", "DELETE"],
        "scope_column": "overlay_project_id",
        "machine_scope_column": "machine_id",
    }
    assert relations["projects"]["operations"] == ["SELECT"]
    assert "columns" not in relations["projects"]
    assert relations["project_checkouts"] == {
        "relation": "project_checkouts",
        "operations": ["SELECT"],
        "column_operations": {
            "UPDATE": ["machine_id", "project_id", "root_path"],
        },
        "scope_column": "project_id",
        "machine_scope_column": "machine_id",
    }
    assert relations["config_state"] == {
        "relation": "config_state",
        "operations": ["SELECT"],
        "columns": ["id", "revision"],
        "scope_note": "single global runtime configuration revision row; no per-project data",
    }
    assert relations["code_symbols"]["operations"] == [
        "SELECT",
        "INSERT",
        "UPDATE",
        "DELETE",
    ]
    assert relations["code_inheritance"]["operations"] == [
        "SELECT",
        "INSERT",
        "UPDATE",
        "DELETE",
    ]
    assert relations["code_inheritance"]["scope_column"] == "project_id"
    assert manifest["functions"] == [
        {
            "function": "gobby_agent_auth.code_index_project_is_orphan(uuid)",
            "operations": ["EXECUTE"],
            "result": "boolean",
            "scope_note": (
                "active rootless maintenance binding for the requested project; "
                "checks selectors on every machine"
            ),
        },
        {
            "function": "gobby_agent_auth.code_overlay_retirement_pin_hashes(uuid, text)",
            "operations": ["EXECUTE"],
            "result": "setof text",
            "scope_note": (
                "active binding for the requested overlay; "
                "returns only the requested path's pinned hashes across machines"
            ),
        },
        {
            "function": "gobby_admit_code_index_write(text, bigint)",
            "operations": ["EXECUTE"],
            "result": "boolean",
            "scope_note": (
                "migration 516: admits a managed code-index write only while the daemon epoch "
                "is current; holds the shared deployment lock until the transaction ends"
            ),
        },
    ]
    sequences = {entry["sequence"]: entry["operations"] for entry in manifest["sequences"]}
    assert sequences == {
        "code_imports_id_seq": ["USAGE", "SELECT"],
        "code_calls_id_seq": ["USAGE", "SELECT"],
        "code_inheritance_id_seq": ["USAGE", "SELECT"],
    }
    assert "config_store" in manifest["explicitly_denied_relations"]
    assert "sessions" in manifest["explicitly_denied_relations"]
    assert "schema_migrations" in manifest["explicitly_denied_relations"]


def test_terminals_is_denied_to_scoped_gcode() -> None:
    manifest = _load_manifest()
    assert "terminals" in manifest["explicitly_denied_relations"]
    relations = {entry["relation"] for entry in manifest["relations"]}
    assert "terminals" not in relations
    inventory = {entry["path"]: entry for entry in manifest["source_inventory"]}
    assert inventory["crates/gcode/src/config/runtime_contract.rs"]["classification"] == (
        "project-read"
    )
