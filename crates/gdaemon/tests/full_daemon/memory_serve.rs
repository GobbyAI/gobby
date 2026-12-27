use std::fs;

use serde_json::{Value, json};

use crate::common::gw2_harness::{
    GatewayHarness, HarnessOptions, POLICY_PROBE_BOOTSTRAP, SEED_PROJECT_ID,
};
use crate::mcp_gw2_agent::CALL_PATH;

const STATS: &str = "memory_stats";
const RECORDS: &str = "gobby-memory";
const REVIEW: &str = "gobby-review-learning";
const MAINTENANCE_WRITES: [&str; 6] = [
    "/api/memories/reconcile",
    "/api/memories/embeddings/reindex",
    "/api/memories/crossrefs/rebuild",
    "/api/memories/invalidate",
    "/api/memories/graph/rebuild",
    "/api/memories/graph/clear",
];

fn memory_serve(native: bool, tools: &[&str]) -> GatewayHarness {
    GatewayHarness::start_with_native_tools(
        HarnessOptions {
            configure: Some(Box::new(move |context| {
                if native {
                    let path = context.home.join("bootstrap.yaml");
                    let contents = fs::read_to_string(&path).map_err(|error| error.to_string())?;
                    let yaml =
                        gobby_runtime::yaml::load(&contents).map_err(|error| error.to_string())?;
                    let mut bootstrap: Value =
                        serde_json::from_str(&gobby_runtime::json::dumps(&yaml))
                            .map_err(|error| error.to_string())?;
                    bootstrap["front_door"]["routes"]["memory"] = json!("native");
                    fs::write(path, bootstrap.to_string()).map_err(|error| error.to_string())?;
                }
                Ok(())
            })),
            backend_script: Some(POLICY_PROBE_BOOTSTRAP),
            native_mount: true,
            ..HarnessOptions::default()
        },
        tools,
    )
}

fn operator(daemon: &GatewayHarness) -> Value {
    json!({"Authorization": format!("Bearer {}", daemon.operator_key())})
}

fn tool(daemon: &GatewayHarness, server: &str, name: &str, arguments: Value) -> (u16, Value) {
    daemon.request(
        "POST",
        CALL_PATH,
        operator(daemon),
        json!({
            "server_name": server,
            "tool_name": name,
            "project_id": SEED_PROJECT_ID,
            "arguments": arguments,
        }),
    )
}

fn ran_in_python(daemon: &GatewayHarness, server: &str, name: &str) -> bool {
    daemon.backend_log().iter().any(|event| {
        event["event"] == "internal_call"
            && event["server_name"] == server
            && event["tool_name"] == name
    })
}

#[test]
fn worker_serve_connects_native_memory_routes_and_both_tool_servers() {
    let daemon = memory_serve(
        true,
        &[
            "gobby-memory:memory_stats",
            "gobby-memory:get_related_memories",
            "gobby-memory:memory_dream_status",
            "gobby-review-learning:list_check_keys",
        ],
    );

    let (status, stats) = tool(&daemon, RECORDS, STATS, json!({}));
    assert_eq!(status, 200, "{stats}");
    assert!(stats["result"]["stats"].is_object(), "{stats}");
    assert!(!ran_in_python(&daemon, RECORDS, STATS));

    let (status, review) = tool(
        &daemon,
        REVIEW,
        "list_check_keys",
        json!({"lesson_domain": "code", "lesson_type": "test"}),
    );
    assert_eq!(status, 200, "{review}");
    assert!(review["result"]["check_keys"].is_array(), "{review}");
    assert!(!ran_in_python(&daemon, REVIEW, "list_check_keys"));

    let memory_id = uuid::Uuid::new_v4().to_string();
    daemon.execute(
        "INSERT INTO memories (id, project_id, content)
         VALUES ($1::text::uuid, $2::text::uuid, 'isolated memory to look up')",
        &[&memory_id, &SEED_PROJECT_ID],
    );
    let (status, related) = tool(
        &daemon,
        RECORDS,
        "get_related_memories",
        json!({"memory_id": memory_id}),
    );
    assert_eq!(status, 200, "{related}");
    assert_eq!(related["result"]["memory_id"], memory_id, "{related}");
    assert!(!ran_in_python(&daemon, RECORDS, "get_related_memories"));

    let run_id = uuid::Uuid::new_v4().to_string();
    daemon.execute(
        "INSERT INTO memory_dream_runs (id, project_id, status)
         VALUES ($1::text::uuid, $2::text::uuid, 'completed')",
        &[&run_id, &SEED_PROJECT_ID],
    );
    let (status, dream) = tool(
        &daemon,
        RECORDS,
        "memory_dream_status",
        json!({"run_id": run_id}),
    );
    assert_eq!(status, 200, "{dream}");
    assert_eq!(dream["result"]["run"]["id"], run_id, "{dream}");
    assert!(!ran_in_python(&daemon, RECORDS, "memory_dream_status"));

    let (status, body) = daemon.get("/api/memories?limit=not-an-integer");
    assert_eq!(status, 422, "{body}");
    let (status, body) = daemon.get(&format!("/memory/dream/{run_id}"));
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["run"]["id"], run_id, "{body}");
    daemon.teardown();
}

#[test]
fn compiled_proxy_memory_tool_still_reaches_the_worker() {
    let daemon = memory_serve(false, &[]);
    let (status, stats) = tool(&daemon, RECORDS, STATS, json!({}));
    assert_eq!(status, 200, "{stats}");
    assert!(ran_in_python(&daemon, RECORDS, STATS));
    daemon.teardown();
}

#[test]
fn native_memory_maintenance_writes_refuse_nonoperators_before_readiness() {
    let daemon = memory_serve(true, &[]);
    let agent: serde_json::Map<String, Value> = daemon
        .agent_session(SEED_PROJECT_ID)
        .headers()
        .into_iter()
        .map(|(name, value)| (name.to_owned(), json!(value)))
        .collect();
    let memory_id = uuid::Uuid::new_v4().to_string();
    daemon.execute(
        "INSERT INTO memories (id, project_id, content)
         VALUES ($1::text::uuid, $2::text::uuid, 'unchanged by maintenance refusals')",
        &[&memory_id, &SEED_PROJECT_ID],
    );
    let snapshot = || {
        daemon.query(
            "SELECT to_jsonb(m)::text FROM memories m WHERE id = $1::text::uuid",
            &[&memory_id],
        )[0]
        .get::<_, String>(0)
    };
    let initial = snapshot();
    for path in MAINTENANCE_WRITES {
        for headers in [
            json!({}),
            json!({"Authorization": "Bearer unrecognized-test-credential"}),
            Value::Object(agent.clone()),
        ] {
            let (status, body) = daemon.request("POST", path, headers, json!({}));
            assert!(matches!(status, 401 | 403), "{path}: {status} {body}");
            assert_ne!(body["code"], "memory_unavailable", "{path}: {body}");
            assert_eq!(snapshot(), initial, "{path} changed the memory");
        }
    }
    let (status, response) = daemon.request(
        "POST",
        "/api/memories/reconcile?dry_run=invalid",
        operator(&daemon),
        json!({}),
    );
    assert_eq!(status, 422, "{response}");
    assert_eq!(response["detail"][0]["loc"], json!(["query", "dry_run"]));
    assert_eq!(snapshot(), initial);
    daemon.teardown();
}
