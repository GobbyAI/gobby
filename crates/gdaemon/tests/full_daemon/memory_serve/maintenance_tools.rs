use serde_json::json;
use uuid::Uuid;

use super::{CALL_PATH, RECORDS, SEED_PROJECT_ID, memory_serve, post, ran_in_python, tool};

#[test]
fn native_memory_maintenance_tools_reach_their_engines() {
    const CROSSREFS: &str = "rebuild_crossrefs";
    let unavailable = [
        (
            "densify_knowledge_graph_cooccurrence",
            "Knowledge graph service not available",
        ),
        (
            "rebuild_knowledge_graph",
            "KnowledgeGraphService not initialized",
        ),
        (
            "recluster_knowledge_graph_entities",
            "Knowledge graph service not available",
        ),
        (
            "reindex_embeddings",
            "Vector store or embedding function not configured",
        ),
    ];
    let keys = [
        "gobby-memory:rebuild_crossrefs",
        "gobby-memory:densify_knowledge_graph_cooccurrence",
        "gobby-memory:rebuild_knowledge_graph",
        "gobby-memory:recluster_knowledge_graph_entities",
        "gobby-memory:reindex_embeddings",
    ];
    let daemon = memory_serve(true, &keys);
    let arguments = json!({"project_id": SEED_PROJECT_ID, "limit": 1});

    // The caller identity is bound before project-scoped maintenance can run.
    let agent = daemon.agent_session(SEED_PROJECT_ID);
    let mut headers = agent.headers();
    let (_, project_header) = headers
        .iter_mut()
        .find(|(name, _)| *name == "x-gobby-caller-project-id")
        .expect("fixture supplies a caller project");
    *project_header = Uuid::new_v4().to_string();
    let (status, refusal) = post(
        &daemon,
        CALL_PATH,
        &headers,
        &json!({
            "server_name": RECORDS,
            "tool_name": CROSSREFS,
            "arguments": &arguments,
        }),
    );
    assert_eq!(status, 401, "{refusal}");
    assert_eq!(refusal["code"], "identity_mismatch", "{refusal}");

    let crossrefs = tool(&daemon, RECORDS, CROSSREFS, arguments);
    let replies = unavailable
        .map(|(name, expected)| (name, expected, tool(&daemon, RECORDS, name, json!({}))));
    let relayed = std::iter::once(CROSSREFS)
        .chain(unavailable.map(|(name, _)| name))
        .any(|name| ran_in_python(&daemon, RECORDS, name));
    daemon.teardown();

    let outcomes = std::iter::once((CROSSREFS, &crossrefs))
        .chain(replies.iter().map(|(name, _, reply)| (*name, reply)))
        .map(|(name, (status, reply))| (name, status, &reply["success"], &reply["error_code"]))
        .collect::<Vec<_>>();
    assert!(!relayed, "maintenance tool relayed to Python: {outcomes:?}");
    assert_eq!(crossrefs.0, 200, "{outcomes:?}");
    assert_eq!(crossrefs.1["success"], true, "{outcomes:?}");
    assert_eq!(crossrefs.1["result"]["memories_processed"], 0);
    assert_eq!(crossrefs.1["result"]["crossrefs_created"], 0);
    for (name, expected, (status, reply)) in replies {
        assert_eq!(status, 200, "{name}");
        assert_eq!(reply["success"], false, "{name}");
        assert_eq!(reply["error"], expected, "{name}");
    }
}
