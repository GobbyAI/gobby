//! Inert descriptor parity against the frozen Python v3 listing and schema recordings.

use gobby_memory::mcp::descriptors::descriptors;
use serde_json::{Value, json};

const LISTING: &str = include_str!("../../../tests/contracts/v3/memory_mcp_list_tools_memory.json");

// Hashes are computed from Python's compute_schema_hash contract on each recorded
// schema: sha256(json.dumps({description, input_schema}, sort_keys=True,
// separators=(",", ":")))[:16].
macro_rules! case {
    ($file:literal, $hash:literal) => {
        (
            include_str!(concat!(
                "../../../tests/contracts/v3/memory_mcp_schema_",
                $file,
                ".json"
            )),
            $hash,
        )
    };
}

const CASES: [(&str, &str); 26] = [
    case!("create_memory", "18b96b09e08dab4c"),
    case!("update_memory", "42037dc72d858309"),
    case!("delete_memory", "0b2a5e13252f3f68"),
    case!("restore_memory", "f25b5cfc0c985124"),
    case!("review_task_memories", "d3ac32bd0fdd9726"),
    case!("surface_memories", "78be9eaf7088af98"),
    case!("search_memories", "5108d7b0adf8d3ed"),
    case!("promote_memory_to_global", "fe1d26f434e3c161"),
    case!("demote_from_global", "89075ef266beb2a8"),
    case!("move_memory", "99593675bf605f70"),
    case!("list_memories", "69f1f9edec8195af"),
    case!("get_memory", "207050597c34cf7a"),
    case!("get_related_memories", "98d36540ae382fbc"),
    case!("memory_stats", "960dbb3328d941e3"),
    case!("search_knowledge_graph", "1e8f75b8cfc6ff56"),
    case!("recluster_knowledge_graph_entities", "2cfbb53831921d1e"),
    case!("densify_knowledge_graph_cooccurrence", "2908e956a181d961"),
    case!("rebuild_crossrefs", "49a91d03ef849f73"),
    case!("rebuild_knowledge_graph", "cb76534a64d572b7"),
    case!("reindex_embeddings", "bbf4901cf4f63657"),
    case!("restore_memories", "29f35b2731e8fadd"),
    case!("backup_memories", "e409e644362e20b1"),
    case!("memory_dream", "b74310aa318810f8"),
    // MEM-3's prefix selector covers these three additional Dream tools.
    case!("memory_dream_status", "655c50c38c339c2a"),
    case!("memory_dream_decisions", "f630dbba1e3c7010"),
    case!("memory_dream_revert", "382fa158625e7b8b"),
];

fn response(recording: &str) -> Value {
    let fixture: Value = serde_json::from_str(recording).expect("frozen recording");
    fixture["response"]["result"]["structuredContent"].clone()
}

#[test]
fn descriptor_catalog_matches_python() {
    let listing = response(LISTING);
    let actual = descriptors();
    assert_eq!(actual.len(), CASES.len());
    let summaries: Vec<_> = actual
        .iter()
        .map(|tool| json!({"name": tool.name, "brief": tool.brief}))
        .collect();
    assert_eq!(json!(summaries), listing["tools"]);
    assert_eq!(json!(actual.len()), listing["tool_count"]);

    for (tool, (recording, hash)) in actual.iter().zip(CASES) {
        let mut expected = response(recording);
        if tool.name == "review_task_memories" {
            // Accepted difference: Python's operator-coordinator admission is not ported,
            // so the native description does not promise it. CASES holds the native hash.
            let recorded = expected["tool"]["description"]
                .as_str()
                .expect("recorded description");
            let (before, after) = recorded
                .split_once(", or reviewed by an operator coordinator")
                .expect("recorded operator review clause");
            expected["tool"]["description"] = json!(format!("{before}{after}"));
        }
        assert_eq!(
            json!({"name": tool.name, "description": tool.description, "inputSchema": tool.input_schema}),
            expected["tool"],
            "schema and description for {}",
            tool.name,
        );
        assert_eq!(tool.definition_hash(), hash, "hash for {}", tool.name);
    }
}
