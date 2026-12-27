use std::fs;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use gobby_test_support::full_daemon::SeedContext;
use serde_json::{Value, json};

use crate::common::gw2_harness::{
    GatewayHarness, HarnessOptions, POLICY_PROBE_BOOTSTRAP, SEED_PROJECT_ID,
};
use crate::mcp_gw2_agent::{CALL_PATH, assert_blocked, post};
use crate::mcp_gw2_harness::create_rule;

const STATS: &str = "memory_stats";
const RECORDS: &str = "gobby-memory";
const REVIEW: &str = "gobby-review-learning";
const REBUILD_STATUS: &str = "/api/memories/graph/rebuild/status";
const MAINTENANCE_WRITES: [&str; 6] = [
    "/api/memories/reconcile",
    "/api/memories/embeddings/reindex",
    "/api/memories/crossrefs/rebuild",
    "/api/memories/invalidate",
    "/api/memories/graph/rebuild",
    "/api/memories/graph/clear",
];

#[test]
fn native_mem2_writes_obey_gateway_policy_before_dispatch() {
    const RULE: &str = "fixture-block-memory-maintenance";
    let writes = [
        "densify_knowledge_graph_cooccurrence",
        "rebuild_crossrefs",
        "rebuild_knowledge_graph",
        "recluster_knowledge_graph_entities",
        "reindex_embeddings",
    ];
    let keys = writes.map(|tool| format!("{RECORDS}:{tool}"));
    let daemon = memory_serve(false, &keys.each_ref().map(String::as_str));
    let agent = daemon.agent_session(SEED_PROJECT_ID);
    create_rule(
        &daemon,
        RULE,
        json!({
            "event": "before_tool",
            "when": format!(
                "tool_input.get('server_name') == '{RECORDS}' and tool_input.get('tool_name') in {writes:?}"
            ),
            "effects": [{"type": "block", "reason": "Fixture denies memory maintenance"}],
        }),
    );
    for name in writes {
        let answer = post(
            &daemon,
            CALL_PATH,
            &agent.headers(),
            &json!({"server_name": RECORDS, "tool_name": name, "arguments": {}}),
        );
        assert_blocked(&answer, RULE);
        assert!(!ran_in_python(&daemon, RECORDS, name), "{name} relayed");
    }
    daemon.teardown();
}

#[test]
fn memory_maintenance_missing_project_matches_worker() {
    let missing = uuid::Uuid::new_v4();
    let paths = [
        "/api/memories/embeddings/reindex",
        "/api/memories/crossrefs/rebuild",
        "/api/memories/invalidate",
    ];
    let exercise = |native| {
        let daemon = memory_serve(native, &[]);
        let results = paths.map(|path| {
            daemon.request(
                "POST",
                &format!("{path}?project_id={missing}"),
                operator(&daemon),
                json!({}),
            )
        });
        let relayed = paths.map(|path| {
            daemon.backend_log().iter().any(|event| {
                event["event"] == "request" && event["method"] == "POST" && event["path"] == path
            })
        });
        daemon.teardown();
        (results, relayed)
    };
    let (worker, worker_relayed) = exercise(false);
    let (native, native_relayed) = exercise(true);
    // The Python crossref query permits an absent UUID, and index invalidation
    // allows an empty scoped clear. Embedding reindex uses project write admission
    // when configured with a fenced vector store.
    let mut differences = Vec::new();
    let mut observations = Vec::new();
    for (index, path) in paths.iter().enumerate() {
        let worker_status = worker[index].0;
        let native_status = native[index].0;
        let worker_body = missing_project_fields(path, &worker[index].1, missing);
        let native_body = missing_project_fields(path, &native[index].1, missing);
        let worker_expected = match *path {
            "/api/memories/crossrefs/rebuild" => {
                worker_status == 200
                    && worker_body["memories_processed"] == 0
                    && worker_body["crossrefs_created"] == 0
            }
            "/api/memories/invalidate" => {
                worker_status == 200
                    && worker_body["crossrefs_cleared"] == 0
                    && worker_body["rebuild_started"] == true
            }
            _ => matches!(worker_status, 200 | 500),
        };
        observations.push(format!(
            "{path}: Worker {worker_status} {worker_body} Python={} | Native selection {native_status} {native_body} Python={}",
            worker_relayed[index], native_relayed[index],
        ));
        if worker_status != native_status
            || !worker_expected
            || worker_body != native_body
            || !worker_relayed[index]
            || native_relayed[index]
        {
            differences.push(*path);
        }
    }
    assert!(
        differences.is_empty(),
        "differing routes: {differences:?}\n{}",
        observations.join("\n"),
    );
}

fn missing_project_fields(path: &str, body: &Value, missing: uuid::Uuid) -> Value {
    match path {
        "/api/memories/embeddings/reindex" => {
            let absent_detail = format!("Project {missing} is absent or deleted");
            let is_absent_detail = body["detail"].as_str() == Some(absent_detail.as_str());
            json!({
                "success": body["success"].as_bool(),
                "total_memories": body["total_memories"].as_u64(),
                "embeddings_generated": body["embeddings_generated"].as_u64(),
                "vector_store_unconfigured": body["error"] == "Vector store or embedding function not configured",
                "absent_project_detail": is_absent_detail,
                "has_other_detail": !body["detail"].is_null() && !is_absent_detail,
            })
        }
        "/api/memories/crossrefs/rebuild" => json!({
            "memories_processed": body["memories_processed"].as_u64(),
            "crossrefs_created": body["crossrefs_created"].as_u64(),
        }),
        "/api/memories/invalidate" => json!({
            "crossrefs_cleared": body["crossrefs_cleared"].as_u64(),
            "vectors_cleared": body["vectors_cleared"].as_bool(),
            "rebuild_started": body["rebuild_status"] == "started",
            "has_vector_error": !body["vectors_error"].is_null(),
        }),
        _ => unreachable!("unexpected missing-project fixture route"),
    }
}

fn memory_serve(native: bool, tools: &[&str]) -> GatewayHarness {
    memory_serve_seeded(native, tools, |_| Ok(()))
}

fn memory_serve_seeded(
    native: bool,
    tools: &[&str],
    seed: impl FnOnce(&SeedContext<'_>) -> Result<(), String> + 'static,
) -> GatewayHarness {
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
                seed(context)
            })),
            backend_script: Some(POLICY_PROBE_BOOTSTRAP),
            native_mount: true,
            ..HarnessOptions::default()
        },
        tools,
    )
}

#[test]
fn memory_recovery_has_one_owner_for_each_serve_selection() {
    let mut differences = Vec::new();
    let mut observations = Vec::new();
    for (label, native_http, tools, expected_owner) in [
        ("Proxy", false, &[][..], "Python worker"),
        ("HTTP only", true, &[][..], "Rust daemon"),
        (
            "MCP only",
            false,
            &["gobby-memory:memory_stats"][..],
            "Rust daemon",
        ),
        (
            "both Native",
            true,
            &["gobby-memory:memory_stats"][..],
            "Rust daemon",
        ),
    ] {
        let orphan = uuid::Uuid::new_v4().to_string();
        let seed_orphan = orphan.clone();
        let (observed, witness) = mpsc::channel();
        let daemon = memory_serve_seeded(native_http, tools, move |context| {
            let (connection, locker) = lock_recovery_fixture(context.database_url, &seed_orphan)
                .map_err(|error| error.to_string())?;
            thread::spawn(move || {
                let result = observe_recovery_owner(connection, locker);
                let _ = observed.send(result);
            });
            Ok(())
        });
        let owners = witness
            .recv_timeout(Duration::from_secs(90))
            .expect("orphan lock observer finished")
            .expect("read orphan lock waiters");
        let statuses: Vec<String> = daemon
            .query(
                "SELECT status FROM memory_dream_runs WHERE id = $1::text::uuid",
                &[&orphan],
            )
            .into_iter()
            .map(|row| row.get(0))
            .collect();
        let python_calls = daemon
            .backend_log()
            .iter()
            .filter(|event| event["event"] == "memory_recovery")
            .count();
        observations.push(format!(
            "{label}: first observed claimants {owners:?}, final statuses {statuses:?}, Python recovery calls {python_calls}",
        ));
        if owners != [expected_owner]
            || statuses != ["interrupted"]
            || python_calls != usize::from(expected_owner == "Python worker")
        {
            differences.push(label);
        }
        daemon.teardown();
    }
    assert!(
        differences.is_empty(),
        "differing selections: {differences:?}\n{}",
        observations.join("\n"),
    );
}

fn lock_recovery_fixture(
    database_url: &str,
    orphan: &str,
) -> Result<(postgres::Client, i32), postgres::Error> {
    let mut connection = postgres::Client::connect(database_url, postgres::NoTls)?;
    connection.execute(
        "INSERT INTO memory_dream_runs (id, project_id, status)
         VALUES ($1::text::uuid, $2::text::uuid, 'running')",
        &[&orphan, &SEED_PROJECT_ID],
    )?;
    connection.batch_execute("BEGIN")?;
    let locker = connection
        .query_one(
            "SELECT pg_backend_pid() FROM memory_dream_runs WHERE id = $1::text::uuid FOR UPDATE",
            &[&orphan],
        )?
        .get(0);
    Ok((connection, locker))
}

fn observe_recovery_owner(
    mut connection: postgres::Client,
    locker: i32,
) -> Result<Vec<&'static str>, postgres::Error> {
    let deadline = Instant::now() + Duration::from_secs(75);
    let owners = loop {
        let rows = connection.query(
            "SELECT application_name FROM pg_stat_activity
             WHERE datname = current_database() AND $1 = ANY(pg_blocking_pids(pid))
               AND query ILIKE '%memory_dream_runs%' ORDER BY pid",
            &[&locker],
        )?;
        if !rows.is_empty() || Instant::now() >= deadline {
            break rows
                .iter()
                .map(|row| {
                    let name: &str = row.get(0);
                    if name.starts_with("gobby-gdaemon") {
                        "Rust daemon"
                    } else if name.starts_with("gobby-hub-") {
                        "Python worker"
                    } else {
                        "unknown"
                    }
                })
                .collect();
        }
        // Refresh the transaction's statistics snapshot before observing again.
        connection.query_one("SELECT pg_stat_clear_snapshot()", &[])?;
        thread::sleep(Duration::from_millis(50));
    };
    connection.batch_execute("ROLLBACK")?;
    Ok(owners)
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
fn worker_serve_connects_native_memory_record_tools() {
    let daemon = memory_serve(false, &["gobby-memory:memory_stats"]);
    let (status, stats) = tool(&daemon, RECORDS, STATS, json!({}));
    assert_eq!(status, 200, "{stats}");
    assert!(stats["result"]["stats"].is_object(), "{stats}");
    assert!(!ran_in_python(&daemon, RECORDS, STATS));
    daemon.teardown();
}

#[test]
fn worker_serve_connects_native_review_learning() {
    let daemon = memory_serve(true, &["gobby-review-learning:list_check_keys"]);
    let (status, review) = tool(
        &daemon,
        REVIEW,
        "list_check_keys",
        json!({"lesson_domain": "code", "lesson_type": "test"}),
    );
    assert_eq!(status, 200, "{review}");
    assert!(review["result"]["check_keys"].is_array(), "{review}");
    assert!(!ran_in_python(&daemon, REVIEW, "list_check_keys"));
    daemon.teardown();
}

#[test]
fn worker_serve_connects_native_memory_crossrefs() {
    let daemon = memory_serve(true, &["gobby-memory:get_related_memories"]);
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
    daemon.teardown();
}

#[test]
fn worker_serve_connects_native_memory_dream_tools() {
    let daemon = memory_serve(true, &["gobby-memory:memory_dream_status"]);
    let run_id = seed_dream_run(&daemon);
    let (status, dream) = tool(
        &daemon,
        RECORDS,
        "memory_dream_status",
        json!({"run_id": run_id}),
    );
    assert_eq!(status, 200, "{dream}");
    assert_eq!(dream["result"]["run"]["id"], run_id, "{dream}");
    assert!(!ran_in_python(&daemon, RECORDS, "memory_dream_status"));
    daemon.teardown();
}

#[test]
fn worker_serve_connects_native_memory_dream_routes() {
    let daemon = memory_serve(true, &[]);
    let run_id = seed_dream_run(&daemon);
    let (status, body) = daemon.get(&format!("/memory/dream/{run_id}"));
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["run"]["id"], run_id, "{body}");
    daemon.teardown();
}

fn seed_dream_run(daemon: &GatewayHarness) -> String {
    let run_id = uuid::Uuid::new_v4().to_string();
    daemon.execute(
        "INSERT INTO memory_dream_runs (id, project_id, status)
         VALUES ($1::text::uuid, $2::text::uuid, 'completed')",
        &[&run_id, &SEED_PROJECT_ID],
    );
    run_id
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
fn native_memory_backup_uses_the_verified_dispatch_project() {
    let daemon = memory_serve(true, &["gobby-memory:backup_memories"]);
    let foreign_project = uuid::Uuid::new_v4().to_string();
    daemon.execute(
        "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'foreign backup project')",
        &[&foreign_project],
    );
    let local = uuid::Uuid::new_v4().to_string();
    daemon.execute(
        "INSERT INTO memories (id, project_id, content) VALUES
         ($1::text::uuid, $2::text::uuid, 'dispatch project memory'),
         (gen_random_uuid(), $3::text::uuid, 'foreign memory')",
        &[&local, &SEED_PROJECT_ID, &foreign_project],
    );

    let home = daemon.gobby_home();
    let target = home
        .join("backups")
        .join(SEED_PROJECT_ID)
        .join("memories.jsonl");
    let foreign_target = home
        .join("backups")
        .join(&foreign_project)
        .join("memories.jsonl");
    let caller_path = home.join("caller-chosen.jsonl");
    for arguments in [
        json!({"path": caller_path}),
        json!({"project_id": foreign_project}),
    ] {
        let (_, refused) = tool(&daemon, RECORDS, "backup_memories", arguments.clone());
        assert_ne!(refused["success"], true, "{arguments}: {refused}");
        for path in [&caller_path, &target, &foreign_target] {
            assert!(!path.exists(), "{arguments} created {}", path.display());
        }
    }

    let (status, body) = tool(&daemon, RECORDS, "backup_memories", json!({}));
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["result"]["backed_up"], 1, "{body}");
    let export = fs::read_to_string(target).expect("read the scoped backup");
    let memory: Value = serde_json::from_str(&export).expect("exactly one exported JSONL record");
    assert_eq!(memory["id"], local);
    assert_eq!(memory["project_id"], SEED_PROJECT_ID);
    assert!(!ran_in_python(&daemon, RECORDS, "backup_memories"));
    daemon.teardown();
}

#[test]
fn native_memory_restore_resolves_the_configured_relative_source() {
    let daemon = memory_serve(true, &["gobby-memory:restore_memories"]);
    let (_, _, home, checkout, _) = daemon.replay_target();
    let source = checkout.join(".gobby/memories.jsonl");
    let caller_path = home.join("caller-chosen.jsonl");
    let local = uuid::Uuid::new_v4().to_string();
    let decoy = uuid::Uuid::new_v4().to_string();
    for (path, id) in [(&source, &local), (&caller_path, &decoy)] {
        let record = json!({
            "id": id,
            "project_id": SEED_PROJECT_ID,
            "content": "isolated restore source",
            "type": "fact",
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
        });
        fs::write(path, format!("{record}\n")).expect("seed the restore input");
    }

    let (_, refused) = tool(
        &daemon,
        RECORDS,
        "restore_memories",
        json!({"path": caller_path}),
    );
    assert_ne!(refused["success"], true, "{refused}");
    let (status, body) = tool(&daemon, RECORDS, "restore_memories", json!({}));
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["result"]["restored"], 1, "{body}");
    let restored = daemon.query(
        "SELECT id::text FROM memories WHERE id IN ($1::text::uuid, $2::text::uuid)",
        &[&local, &decoy],
    );
    assert_eq!(restored.len(), 1);
    assert_eq!(restored[0].get::<_, String>(0), local);
    assert!(!ran_in_python(&daemon, RECORDS, "restore_memories"));
    daemon.teardown();
}

#[test]
fn native_memory_maintenance_gate_owns_serve_requests() {
    let daemon = memory_serve(true, &[]);
    let agent = Value::Object(
        daemon
            .agent_session(SEED_PROJECT_ID)
            .headers()
            .into_iter()
            .map(|(name, value)| (name.to_owned(), json!(value)))
            .collect(),
    );
    let refusals = MAINTENANCE_WRITES.map(|path| {
        let (status, body) = daemon.request("POST", path, agent.clone(), json!({}));
        (path, status, body["code"] == "route_not_permitted")
    });
    let (read_status, job) = daemon.request("GET", REBUILD_STATUS, agent, Value::Null);
    let backend_log = daemon.backend_log();
    let relayed = |method: &str, path: &str| {
        backend_log.iter().any(|event| {
            event["event"] == "request" && event["method"] == method && event["path"] == path
        })
    };
    let post_rows = refusals.map(|(path, status, refused)| {
        format!(
            "POST {path}: {status}, route_not_permitted={refused}, relayed={}",
            relayed("POST", path)
        )
    });
    let get_relayed = relayed("GET", REBUILD_STATUS);
    let idle = job["status"] == "idle";
    daemon.teardown();

    assert!(
        refusals
            .iter()
            .all(|(path, status, refused)| *status == 401 && *refused && !relayed("POST", path))
            && read_status == 200
            && idle
            && !get_relayed,
        "expected six native route_not_permitted refusals and an idle job read\n{}\nGET {REBUILD_STATUS}: {read_status}, idle={idle}, relayed={get_relayed}",
        post_rows.join("\n"),
    );
}

#[test]
fn native_memory_maintenance_writes_refuse_nonoperators_on_a_ready_daemon() {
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
    let (status, response) =
        daemon.request("GET", REBUILD_STATUS, Value::Object(agent), Value::Null);
    assert_eq!(status, 200, "{response}");
    assert!(response["status"].is_string(), "{response}");
    assert_eq!(snapshot(), initial);
    daemon.teardown();
}
