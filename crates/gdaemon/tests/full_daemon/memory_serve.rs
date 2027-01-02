use std::fs;
use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use gobby_test_support::full_daemon::SeedContext;
use serde_json::{Value, json};

use crate::common::gw2_harness::{
    GatewayHarness, HarnessOptions, POLICY_PROBE_BOOTSTRAP, SEED_MACHINE_ID, SEED_PROJECT_ID,
};
use crate::mcp_gw2_agent::{CALL_PATH, assert_blocked, post};
use crate::mcp_gw2_harness::create_rule;

#[path = "memory_serve/backend_change.rs"]
mod backend_change;
#[path = "memory_serve/graph_queue.rs"]
mod graph_queue;
#[path = "memory_serve/maintenance_tools.rs"]
mod maintenance_tools;
#[path = "memory_serve/python_dream.rs"]
mod python_dream;
#[path = "memory_serve/read_tools.rs"]
mod read_tools;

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
    let daemon = memory_serve(true, &[]);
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
fn memory_maintenance_missing_project_matches_python() {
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
        let native_expected = worker_status == native_status && worker_body == native_body;
        if !worker_expected || !native_expected || !worker_relayed[index] || native_relayed[index] {
            differences.push(*path);
        }
    }
    assert!(
        differences.is_empty(),
        "differing routes: {differences:?}\n{}",
        observations.join("\n"),
    );
    // No vector store address is configured. Python's store object refuses and reports it;
    // native has no store and names none. With a store, gobby-memory's
    // `absent_project_clears_nothing_and_a_deleted_one_is_refused` compares Python's recording.
    let vectors = |body: &Value| ["vectors_cleared", "vectors_error"].map(|k| body.get(k).cloned());
    let [cleared, error] = vectors(&worker[2].1);
    assert_eq!(cleared, Some(json!(false)));
    assert!(error.is_some_and(|error| error.is_string()));
    assert_eq!(vectors(&native[2].1), [None, None]);
}

#[test]
fn crossref_rebuild_with_absent_project_preserves_global_memories() {
    const REBUILD: &str = "/api/memories/crossrefs/rebuild";
    let missing = uuid::Uuid::new_v4();
    let global = uuid::Uuid::new_v4().to_string();
    for native in [false, true] {
        let daemon = memory_serve(native, &[]);
        seed_backup_memory(&daemon, &global, SEED_PROJECT_ID, true);
        let (status, memory) = daemon.get(&format!("/api/memories/{global}"));
        assert_eq!(
            (status, &memory["id"], &memory["is_global"]),
            (200, &json!(global), &json!(true))
        );
        let (status, body) = daemon.request(
            "POST",
            &format!("{REBUILD}?project_id={missing}"),
            operator(&daemon),
            json!({}),
        );
        let relayed = daemon.backend_log().iter().any(|event| {
            event["event"] == "request" && event["method"] == "POST" && event["path"] == REBUILD
        });
        daemon.teardown();
        assert_eq!(
            (status, &body["memories_processed"], relayed),
            (200, &json!(1), !native)
        );
    }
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
            "rebuild_started": body["rebuild_status"] == "started",
        }),
        _ => unreachable!("unexpected missing-project fixture route"),
    }
}

fn memory_serve(native: bool, tools: &[&str]) -> GatewayHarness {
    memory_serve_seeded(native, tools, |_| Ok(()))
}

/// Names `family`'s backend in the fixture's bootstrap file, or removes the entry.
fn write_fixture_route(home: &Path, family: &str, backend: Option<&str>) -> Result<(), String> {
    let path = home.join("bootstrap.yaml");
    let contents = fs::read_to_string(&path).map_err(|error| error.to_string())?;
    let yaml = gobby_runtime::yaml::load(&contents).map_err(|error| error.to_string())?;
    let mut bootstrap: Value = serde_json::from_str(&gobby_runtime::json::dumps(&yaml))
        .map_err(|error| error.to_string())?;
    match (backend, &mut bootstrap["front_door"]["routes"]) {
        (Some(backend), routes) => routes[family] = json!(backend),
        (None, Value::Object(routes)) => drop(routes.remove(family)),
        (None, _) => {}
    }
    fs::write(path, bootstrap.to_string()).map_err(|error| error.to_string())
}

fn memory_serve_seeded(
    native: bool,
    tools: &[&str],
    seed: impl FnOnce(&SeedContext<'_>) -> Result<(), String> + 'static,
) -> GatewayHarness {
    let daemon = start_memory_serve(native, tools, seed);
    if native {
        wait_for_memory_admission(&daemon);
    }
    daemon
}

/// On a fresh hub native Memory answers 503 until the daemon's next configuration poll reads
/// the active row that the Python worker wrote at its own start.
fn wait_for_memory_admission(daemon: &GatewayHarness) {
    let begun = Instant::now();
    loop {
        let (status, body) =
            daemon.request("GET", "/api/memories/stats", operator(daemon), json!({}));
        if status != 503 || body["code"] != "memory_unavailable" {
            assert_eq!(status, 200, "Memory admission: {body}");
            eprintln!("Memory admitted after {} ms", begun.elapsed().as_millis());
            return;
        }
        assert!(
            begun.elapsed() < Duration::from_secs(30),
            "Memory stayed unavailable for 30 s: {body}"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

/// Starts the daemon as on a hub that has run before. On a fresh hub the Dream reconcile
/// refuses at revision 0 and the dream routes answer 503 until the next worker start. That
/// product fault has its own row and fix (an open condition of #26026); no row here covers it.
fn seed_applied_config(context: &SeedContext<'_>) -> Result<(), String> {
    let token = gobby_core::grant::deployment_token(context.home);
    let state = json!({
        "desired_values": {},
        "active_values": {},
        "desired_overrides": {},
        "pending_restart_keys": [],
        "failed_live_keys": {},
        "desired_bindings": {},
        "active_bindings": {},
    });
    postgres::Client::connect(context.database_url, postgres::NoTls)
        .and_then(|mut database| {
            database.execute(
                "INSERT INTO config_active_state (deployment_token, revision, state)
                 VALUES ($1, 1, $2::text::jsonb)",
                &[&token, &state.to_string()],
            )
        })
        .map(drop)
        .map_err(|error| error.to_string())
}

fn start_memory_serve(
    native: bool,
    tools: &[&str],
    seed: impl FnOnce(&SeedContext<'_>) -> Result<(), String> + 'static,
) -> GatewayHarness {
    GatewayHarness::start_with_native_tools(memory_options(native, seed), tools)
}

fn memory_options(
    native: bool,
    seed: impl FnOnce(&SeedContext<'_>) -> Result<(), String> + 'static,
) -> HarnessOptions {
    HarnessOptions {
        configure: Some(Box::new(move |context| {
            let backend = if native { "native" } else { "proxy" };
            write_fixture_route(context.home, "memory", Some(backend))?;
            seed(context)
        })),
        backend_script: Some(POLICY_PROBE_BOOTSTRAP),
        native_mount: true,
        ..HarnessOptions::default()
    }
}

#[test]
fn memory_recovery_has_one_owner_for_each_serve_selection() {
    let mut differences = Vec::new();
    let mut observations = Vec::new();
    for (label, native) in [("Proxy", false), ("Native", true)] {
        let orphan = uuid::Uuid::new_v4().to_string();
        let seed_orphan = orphan.clone();
        let (observed, witness) = mpsc::channel();
        let daemon = start_memory_serve(native, &[], move |context| {
            seed_applied_config(context)?;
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
        let (expected_owner, expected_python_calls) = if native {
            ("Rust daemon", 0)
        } else {
            ("Python worker", 1)
        };
        if owners != [expected_owner]
            || statuses != ["interrupted"]
            || python_calls != expected_python_calls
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
    seed_running_dream(&mut connection, orphan)?;
    connection.batch_execute("BEGIN")?;
    let locker = connection
        .query_one(
            "SELECT pg_backend_pid() FROM memory_dream_runs WHERE id = $1::text::uuid FOR UPDATE",
            &[&orphan],
        )?
        .get(0);
    Ok((connection, locker))
}

fn seed_running_dream(
    connection: &mut postgres::Client,
    run_id: &str,
) -> Result<(), postgres::Error> {
    connection.execute(
        "INSERT INTO memory_dream_runs (id, project_id, status)
         VALUES ($1::text::uuid, $2::text::uuid, 'running')",
        &[&run_id, &SEED_PROJECT_ID],
    )?;
    Ok(())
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
    let mut headers = operator(daemon);
    headers["x-gobby-caller-project-id"] = json!(SEED_PROJECT_ID);
    headers["x-gobby-project-id"] = json!(SEED_PROJECT_ID);
    daemon.request(
        "POST",
        CALL_PATH,
        headers,
        json!({
            "server_name": server,
            "tool_name": name,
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
    let daemon = memory_serve(true, &[]);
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
    let daemon = memory_serve_seeded(true, &[], seed_applied_config);
    let run_id = seed_dream_run(&daemon);
    let (status, dream) = tool(
        &daemon,
        RECORDS,
        "memory_dream_status",
        json!({"run_id": run_id}),
    );
    assert_eq!(status, 200, "{dream}");
    assert!(dream.to_string().contains(&run_id), "{dream}");
    for answer in [&dream, &dream["result"]] {
        assert_ne!(answer["success"], false, "{dream}");
    }
    assert!(!ran_in_python(&daemon, RECORDS, "memory_dream_status"));
    daemon.teardown();
}

#[test]
fn worker_serve_connects_native_memory_dream_routes() {
    let daemon = memory_serve_seeded(true, &[], seed_applied_config);
    let run_id = seed_dream_run(&daemon);
    let (status, body) = daemon.get(&format!("/memory/dream/{run_id}"));
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["run"]["id"], run_id, "{body}");
    daemon.teardown();
}

#[test]
fn first_worker_start_admits_native_memory_and_dream() {
    let run_id = uuid::Uuid::new_v4().to_string();
    let orphan = run_id.clone();
    let daemon = start_memory_serve(true, &[], move |context| {
        let mut connection = postgres::Client::connect(context.database_url, postgres::NoTls)
            .map_err(|error| error.to_string())?;
        let token = gobby_core::grant::deployment_token(context.home);
        let active: bool = connection
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM config_active_state WHERE deployment_token = $1)",
                &[&token],
            )
            .map_err(|error| error.to_string())?
            .get(0);
        if active {
            return Err("expected the Worker deployment to have no published active config".into());
        }
        seed_running_dream(&mut connection, &orphan).map_err(|error| error.to_string())
    });

    let (stats_status, stats) = daemon.get("/api/memories/stats");
    let (dream_status, dream) = daemon.get(&format!("/memory/dream/{run_id}"));
    let status: String = daemon.query(
        "SELECT status FROM memory_dream_runs WHERE id = $1::text::uuid",
        &[&run_id],
    )[0]
    .get(0);
    assert_eq!(
        (
            stats_status,
            dream_status,
            dream["run"]["id"].as_str(),
            status.as_str()
        ),
        (200, 200, Some(run_id.as_str()), "interrupted"),
        "first Worker: stats HTTP {stats_status} code={}, Dream HTTP {dream_status} code={}, orphan={status}",
        stats["code"],
        dream["code"],
    );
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

    let owner = daemon.agent_session(SEED_PROJECT_ID);
    let headers = owner.headers();
    let memory_id = uuid::Uuid::new_v4().to_string();
    for (name, arguments) in [
        (
            "get_memory",
            json!({"memory_id": memory_id, "session_id": owner.session_id}),
        ),
        ("get_related_memories", json!({"memory_id": memory_id})),
        ("search_knowledge_graph", json!({"query": "fixture entity"})),
    ] {
        let (status, result) = post(
            &daemon,
            CALL_PATH,
            &headers,
            &json!({"server_name": RECORDS, "tool_name": name, "arguments": arguments}),
        );
        assert_eq!(status, 200, "{name}: {result}");
        assert!(
            ran_in_python(&daemon, RECORDS, name),
            "{name} did not reach the worker: {result}"
        );
    }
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
        let (_, refused) = tool(&daemon, RECORDS, "backup_memories", arguments);
        assert!(refused["success"] == false || refused["result"]["success"] == false);
        for path in [&caller_path, &target, &foreign_target] {
            assert!(!path.exists(), "refused backup created a file");
        }
    }

    let (status, body) = tool(&daemon, RECORDS, "backup_memories", json!({}));
    assert_eq!(status, 200);
    assert_eq!(body["result"]["backed_up"].as_u64(), Some(1));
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
    daemon.execute(
        "DELETE FROM project_checkouts WHERE machine_id = $1::text::uuid AND project_id = $2::text::uuid",
        &[&SEED_MACHINE_ID, &SEED_PROJECT_ID],
    );
    let local = uuid::Uuid::new_v4().to_string();
    let decoy = uuid::Uuid::new_v4().to_string();
    for (path, id) in [(&source, &local), (&caller_path, &decoy)] {
        write_restore_source(path, &[backup_record(id, SEED_PROJECT_ID, false)]);
    }

    let (_, refused) = tool(
        &daemon,
        RECORDS,
        "restore_memories",
        json!({"path": caller_path}),
    );
    assert!(refused["success"] == false || refused["result"]["success"] == false);
    let (status, body) = tool(&daemon, RECORDS, "restore_memories", json!({}));
    assert_eq!(status, 200);
    assert_eq!(body["result"]["restored"].as_u64(), Some(1));
    let restored = daemon.query(
        "SELECT id::text FROM memories WHERE id IN ($1::text::uuid, $2::text::uuid)",
        &[&local, &decoy],
    );
    assert_eq!(restored.len(), 1);
    assert_eq!(restored[0].get::<_, String>(0), local);
    assert!(!ran_in_python(&daemon, RECORDS, "restore_memories"));
    daemon.teardown();
}

fn backup_record(id: &str, project: &str, global: bool) -> Value {
    json!({
        "id": id,
        "project_id": project,
        "content": "isolated restore source",
        "type": "fact",
        "is_global": global,
        "created_at": "2026-01-01T00:00:00Z",
        "updated_at": "2026-01-01T00:00:00Z",
    })
}

const RESTORE_UPLOAD: &str = "/api/memories/backup/restore";

fn upload_backup(daemon: &GatewayHarness, records: &[Value]) -> (u16, Value) {
    let (origin, _, _, _, _) = daemon.replay_target();
    let mut payload = String::new();
    for record in records {
        payload.push_str(&record.to_string());
        payload.push('\n');
    }
    let response = gobby_test_support::http_sender::agent()
        .post(&format!("{origin}{RESTORE_UPLOAD}"))
        .set(
            "Authorization",
            &format!("Bearer {}", daemon.operator_key()),
        )
        .set("Content-Type", "application/x-ndjson")
        .send_bytes(payload.as_bytes())
        .unwrap_or_else(|error| {
            error
                .into_response()
                .expect("hub returned an HTTP response")
        });
    let status = response.status();
    let body = response.into_string().expect("read hub response");
    (
        status,
        serde_json::from_str(&body).expect("JSON hub response"),
    )
}

fn uploaded_projects(daemon: &GatewayHarness, first: &str, second: &str) -> Vec<String> {
    daemon
        .query(
            "SELECT project_id::text FROM memories
             WHERE id IN ($1::text::uuid, $2::text::uuid) ORDER BY project_id",
            &[&first, &second],
        )
        .into_iter()
        .map(|row| row.get(0))
        .collect()
}

#[test]
fn memory_backup_upload_keeps_original_projects() {
    let other = uuid::Uuid::new_v4().to_string();
    let other_for_seed = other.clone();
    let daemon = memory_serve_seeded(true, &BACKUP_TOOLS, move |context| {
        crate::common::gw2_harness::seed_project(context, &other_for_seed, "Other restore project")
    });
    let first = uuid::Uuid::new_v4().to_string();
    let second = uuid::Uuid::new_v4().to_string();
    let (status, body) = upload_backup(
        &daemon,
        &[
            backup_record(&first, SEED_PROJECT_ID, false),
            backup_record(&second, &other, false),
        ],
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["restored"], 2);
    let mut expected = vec![SEED_PROJECT_ID.to_owned(), other];
    expected.sort_unstable();
    assert_eq!(uploaded_projects(&daemon, &first, &second), expected);
    daemon.teardown();
}

#[test]
fn memory_backup_upload_rejects_an_unknown_project_atomically() {
    let daemon = memory_serve(true, &BACKUP_TOOLS);
    let first = uuid::Uuid::new_v4().to_string();
    let second = uuid::Uuid::new_v4().to_string();
    let unknown = uuid::Uuid::new_v4().to_string();
    let (status, body) = upload_backup(
        &daemon,
        &[
            backup_record(&first, SEED_PROJECT_ID, false),
            backup_record(&second, &unknown, false),
        ],
    );
    assert_eq!(status, 422, "{body}");
    assert!(body.to_string().contains("project"));
    assert!(uploaded_projects(&daemon, &first, &second).is_empty());
    daemon.teardown();
}

#[test]
fn memory_backup_upload_rejects_input_above_the_configured_limit() {
    let daemon = memory_backup_configurable_serve();
    apply_backup_setting(&daemon, "restore_max_bytes", json!(64));
    let first = uuid::Uuid::new_v4().to_string();
    let second = uuid::Uuid::new_v4().to_string();
    let (status, body) = upload_backup(&daemon, &[backup_record(&first, SEED_PROJECT_ID, false)]);
    assert_eq!(status, 413, "{body}");
    assert!(body.to_string().contains("memory_backup.restore_max_bytes"));
    assert!(uploaded_projects(&daemon, &first, &second).is_empty());
    daemon.teardown();
}

#[test]
fn memory_backup_upload_refuses_agents_and_browsers_before_reading_the_body() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpStream;

    use gobby_daemon::front_door::admission::cookie::token_hash;

    let daemon = memory_serve(true, &BACKUP_TOOLS);
    let agent = daemon.agent_session(SEED_PROJECT_ID);
    let browser = "fixture-memory-restore-browser";
    let user_id = uuid::Uuid::new_v4().to_string();
    daemon.execute(
        "INSERT INTO users (id, email, name, password_hash)
         VALUES ($1::text::uuid, 'restore@example.test', 'Restore', 'fixture')",
        &[&user_id],
    );
    daemon.execute(
        "INSERT INTO auth_sessions (id, user_id, token_hash, expires_at)
         VALUES (gen_random_uuid(), $1::text::uuid, $2, now() + interval '1 hour')",
        &[&user_id, &token_hash(browser)],
    );
    let (origin, _, _, _, _) = daemon.replay_target();
    let authority = origin.strip_prefix("http://").expect("local HTTP fixture");
    for (headers, expected_status, expected_reason) in [
        (agent.headers(), "401", "route_not_permitted"),
        (
            vec![("cookie", format!("gobby_session={browser}"))],
            "403",
            "Memory restore upload requires operator API credentials",
        ),
    ] {
        let mut stream = TcpStream::connect(authority).expect("connect to the fixture hub");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("bound time waiting for the response");
        write!(
            stream,
            "POST {RESTORE_UPLOAD} HTTP/1.1\r\nHost: {authority}\r\n\
             Content-Type: application/x-ndjson\r\nContent-Length: 100\r\nConnection: close\r\n"
        )
        .expect("write request headers");
        for (name, value) in headers {
            write!(stream, "{name}: {value}\r\n").expect("write caller header");
        }
        stream
            .write_all(b"\r\n")
            .expect("end headers without a body");
        let mut status = String::new();
        let mut response = BufReader::new(stream);
        response
            .read_line(&mut status)
            .expect("refusal arrives before the body is sent");
        assert!(
            status.starts_with(&format!("HTTP/1.1 {expected_status} ")),
            "{status:?}"
        );
        let mut details = String::new();
        response
            .read_to_string(&mut details)
            .expect("read the refusal without sending a request body");
        assert!(details.contains(expected_reason), "{details:?}");
    }
    daemon.teardown();
}

fn write_restore_source(path: &Path, records: &[Value]) {
    let mut jsonl = String::new();
    for record in records {
        jsonl.push_str(&record.to_string());
        jsonl.push('\n');
    }
    fs::write(path, jsonl).expect("seed the restore input");
}

const BACKUP_TOOLS: [&str; 2] = [
    "gobby-memory:backup_memories",
    "gobby-memory:restore_memories",
];

fn memory_backup_configurable_serve() -> GatewayHarness {
    memory_serve_seeded(true, &BACKUP_TOOLS, |context| {
        write_fixture_route(context.home, "runtime", Some("native"))
    })
}

fn apply_backup_setting(daemon: &GatewayHarness, setting: &str, expected: Value) -> i64 {
    let path = gobby_runtime::PUBLIC_CONFIG_VALUES_PATH;
    let (status, current) = daemon.request("GET", path, operator(daemon), Value::Null);
    assert_eq!(status, 200, "initial runtime config read");
    let revision = current["revision"]
        .as_i64()
        .expect("initial config revision");

    // The native patch waits for the Worker to publish the revision, then loads
    // it into the same FamilyContext that serves Memory tools.
    let (status, applied) = daemon.request(
        "PATCH",
        path,
        operator(daemon),
        json!({
            "expected_revision": revision,
            "values": {(format!("memory_backup.{setting}")): expected},
        }),
    );
    assert_eq!(status, 200, "runtime config patch");
    let updated = applied["revision"]
        .as_i64()
        .expect("patched config revision");
    assert!(updated > revision);
    assert!(
        applied["apply_status"] == "applied",
        "backup setting did not reach the native config epoch"
    );

    let (status, active) = daemon.request("GET", path, operator(daemon), Value::Null);
    assert_eq!(status, 200, "active runtime config read");
    assert_eq!(active["revision"].as_i64(), Some(updated));
    assert!(
        active["active"]["memory_backup"][setting] == expected,
        "active Memory backup setting differs from the applied patch"
    );
    updated
}

#[test]
fn native_memory_backup_tools_report_disabled_manager() {
    assert_eq!(disabled_backup_outcomes(false), DISABLED_BACKUP_OUTCOMES);
}

#[test]
fn native_memory_backup_first_call_after_restart_honors_disabled_setting() {
    assert_eq!(disabled_backup_outcomes(true), DISABLED_BACKUP_OUTCOMES);
}

type BackupOutcome = (u16, Option<bool>, Option<bool>, bool, bool);

const DISABLED_BACKUP_OUTCOMES: [BackupOutcome; 2] = [(200, Some(false), None, true, false); 2];

fn disabled_backup_outcomes(restart: bool) -> [BackupOutcome; 2] {
    let mut daemon = memory_backup_configurable_serve();
    let revision = apply_backup_setting(&daemon, "enabled", json!(false));
    let (_, _, home, checkout, _) = daemon.replay_target();
    let id = uuid::Uuid::new_v4().to_string();
    let existing = uuid::Uuid::new_v4().to_string();
    seed_backup_memory(&daemon, &existing, SEED_PROJECT_ID, false);
    let before = memory_snapshot(&daemon, std::slice::from_ref(&existing));
    write_restore_source(
        &checkout.join(".gobby/memories.jsonl"),
        &[backup_record(&id, SEED_PROJECT_ID, false)],
    );
    if restart {
        let token = gobby_core::grant::deployment_token(&home);
        let active = daemon.query(
            "SELECT revision, state->'active_values'->>'memory_backup.enabled'
             FROM config_active_state WHERE deployment_token = $1",
            &[&token],
        );
        assert_eq!(
            active.len(),
            1,
            "the deployment must have persisted the setting"
        );
        assert_eq!(active[0].get::<_, i64>(0), revision);
        assert_eq!(
            active[0].get::<_, Option<String>>(1).as_deref(),
            Some("false")
        );
        let pid = daemon.replay_target().4;
        daemon.restart();
        assert_ne!(daemon.replay_target().4, pid, "the daemon did not restart");
    }
    let outcomes = ["backup_memories", "restore_memories"].map(|name| {
        let (status, body) = tool(&daemon, RECORDS, name, json!({}));
        (
            status,
            body["success"].as_bool(),
            body["result"]["success"].as_bool(),
            body["error"].as_str() == Some("Memory backup manager not available"),
            ran_in_python(&daemon, RECORDS, name),
        )
    });
    assert!(
        memory_snapshot(&daemon, &[id]).is_empty(),
        "disabled restore imported the fixture row"
    );
    assert!(
        memory_snapshot(&daemon, &[existing]) == before,
        "disabled backup or restore changed the existing row"
    );
    assert!(
        !home
            .join("backups")
            .join(SEED_PROJECT_ID)
            .join("memories.jsonl")
            .exists()
    );
    daemon.teardown();
    outcomes
}

#[test]
fn native_memory_backup_custom_absolute_path_round_trips_own_global_row() {
    let daemon = memory_backup_configurable_serve();
    let home = daemon.gobby_home();
    let custom = home.join("custom-memory.jsonl");
    apply_backup_setting(&daemon, "backup_path", json!(custom));
    let managed = home
        .join("backups")
        .join(SEED_PROJECT_ID)
        .join("memories.jsonl");
    let id = uuid::Uuid::new_v4().to_string();
    seed_backup_memory(&daemon, &id, SEED_PROJECT_ID, true);
    let expected = memory_snapshot(&daemon, std::slice::from_ref(&id));
    assert_eq!(expected.len(), 1);

    let (backup_status, backup) = tool(&daemon, RECORDS, "backup_memories", json!({}));
    let exported = fs::read_to_string(&custom)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok());
    daemon.execute("DELETE FROM memories WHERE id = $1::text::uuid", &[&id]);
    let (restore_status, restore) = tool(&daemon, RECORDS, "restore_memories", json!({}));

    assert_eq!((backup_status, restore_status), (200, 200));
    assert_eq!(backup["result"]["backed_up"].as_u64(), Some(1));
    assert_eq!(restore["result"]["restored"].as_u64(), Some(1));
    assert!(exported.is_some_and(|row| row["id"] == id
        && row["project_id"] == SEED_PROJECT_ID
        && row["is_global"] == true));
    assert!(!managed.exists());
    assert!(
        memory_snapshot(&daemon, &[id]) == expected,
        "operator global round trip changed ownership, content, or visibility"
    );
    assert!(!ran_in_python(&daemon, RECORDS, "backup_memories"));
    assert!(!ran_in_python(&daemon, RECORDS, "restore_memories"));
    daemon.teardown();
}

#[test]
fn native_memory_backup_custom_relative_path_uses_daemon_checkout() {
    const OTHER_MACHINE: &str = "01000000-0000-4000-8000-000000000002";
    let relative = "custom-memory.jsonl";
    let daemon = memory_backup_configurable_serve();
    apply_backup_setting(&daemon, "backup_path", json!(relative));
    let (_, _, home, checkout, _) = daemon.replay_target();
    let registered = home.join("registered-checkout");
    let other_checkout = home.join("other-machine-checkout");
    fs::create_dir(&registered).expect("make the registered fixture checkout");
    fs::create_dir(&other_checkout).expect("make the other machine fixture checkout");
    daemon.execute(
        "INSERT INTO machines (id, hostname, owner_user_id)
         SELECT $1::text::uuid, 'other checkout machine', owner_user_id
         FROM machines WHERE id = $2::text::uuid",
        &[&OTHER_MACHINE, &SEED_MACHINE_ID],
    );
    daemon.execute(
        "INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES
         ($1::text::uuid, $2::text::uuid, $3), ($4::text::uuid, $2::text::uuid, $5)
         ON CONFLICT (machine_id, project_id) DO UPDATE SET root_path = EXCLUDED.root_path",
        &[
            &SEED_MACHINE_ID,
            &SEED_PROJECT_ID,
            &registered.to_str().expect("fixture checkout UTF-8"),
            &OTHER_MACHINE,
            &other_checkout
                .to_str()
                .expect("remote fixture checkout UTF-8"),
        ],
    );
    let id = uuid::Uuid::new_v4().to_string();
    let decoy = uuid::Uuid::new_v4().to_string();
    let remote_decoy = uuid::Uuid::new_v4().to_string();
    write_restore_source(
        &checkout.join(relative),
        &[backup_record(&decoy, SEED_PROJECT_ID, false)],
    );
    write_restore_source(
        &other_checkout.join(relative),
        &[backup_record(&remote_decoy, SEED_PROJECT_ID, false)],
    );
    seed_backup_memory(&daemon, &id, SEED_PROJECT_ID, false);
    let expected = memory_snapshot(&daemon, std::slice::from_ref(&id));
    assert_eq!(expected.len(), 1);

    let (backup_status, backup) = tool(&daemon, RECORDS, "backup_memories", json!({}));
    daemon.execute("DELETE FROM memories WHERE id = $1::text::uuid", &[&id]);
    let (restore_status, restore) = tool(&daemon, RECORDS, "restore_memories", json!({}));

    assert_eq!((backup_status, restore_status), (200, 200));
    assert_eq!(backup["result"]["backed_up"].as_u64(), Some(1));
    assert_eq!(restore["result"]["restored"].as_u64(), Some(1));
    let exported: Value = serde_json::from_str(
        &fs::read_to_string(registered.join(relative)).expect("backup at daemon checkout"),
    )
    .expect("one exported JSONL record");
    assert_eq!(exported["id"].as_str(), Some(id.as_str()));
    assert!(
        memory_snapshot(&daemon, &[id, decoy, remote_decoy]) == expected,
        "round trip missed the daemon checkout or imported a decoy"
    );
    assert!(!ran_in_python(&daemon, RECORDS, "backup_memories"));
    assert!(!ran_in_python(&daemon, RECORDS, "restore_memories"));
    daemon.teardown();
}

fn seed_backup_memory(daemon: &GatewayHarness, id: &str, project: &str, global: bool) {
    daemon.execute(
        "INSERT INTO memories (id, project_id, content, is_global, updated_at)
         VALUES ($1::text::uuid, $2::text::uuid, 'existing restore fixture', $3, '2025-01-01T00:00:00Z')",
        &[&id, &project, &global],
    );
}

fn memory_snapshot(daemon: &GatewayHarness, ids: &[String]) -> Vec<(String, String, String, bool)> {
    daemon
        .query(
            "SELECT id::text, project_id::text, content, is_global FROM memories
             WHERE id::text = ANY($1) ORDER BY id",
            &[&ids],
        )
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3)))
        .collect()
}

#[test]
fn native_memory_restore_refuses_foreign_owners_and_ids_atomically() {
    let daemon = memory_serve(true, &["gobby-memory:restore_memories"]);
    let (_, _, _, checkout, _) = daemon.replay_target();
    let source = checkout.join(".gobby/memories.jsonl");
    let foreign_project = uuid::Uuid::new_v4().to_string();
    daemon.execute(
        "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'foreign restore project')",
        &[&foreign_project],
    );
    let mut outcomes = Vec::new();
    for (label, incoming_project, existing, stale) in [
        (
            "foreign incoming owner",
            foreign_project.as_str(),
            false,
            false,
        ),
        ("foreign existing ID", SEED_PROJECT_ID, true, false),
        ("stale foreign existing ID", SEED_PROJECT_ID, true, true),
    ] {
        let valid = uuid::Uuid::new_v4().to_string();
        let rejected = uuid::Uuid::new_v4().to_string();
        if existing {
            seed_backup_memory(&daemon, &rejected, &foreign_project, false);
        }
        let mut record = backup_record(&rejected, incoming_project, false);
        if stale {
            record["created_at"] = json!("2024-01-01T00:00:00Z");
            record["updated_at"] = record["created_at"].clone();
        }
        write_restore_source(
            &source,
            &[backup_record(&valid, SEED_PROJECT_ID, false), record],
        );
        let ids = [valid, rejected];
        let before = memory_snapshot(&daemon, &ids);
        let (status, body) = tool(&daemon, RECORDS, "restore_memories", json!({}));
        let reason = body["error"]
            .as_str()
            .unwrap_or_default()
            .to_ascii_lowercase();
        outcomes.push((
            label,
            status,
            body["success"].as_bool(),
            body["result"]["success"].as_bool(),
            reason.contains("project"),
            memory_snapshot(&daemon, &ids) == before,
        ));
    }
    assert!(!ran_in_python(&daemon, RECORDS, "restore_memories"));
    for (label, status, wrapper_success, success, project_reason, unchanged) in outcomes {
        assert_eq!(
            (status, wrapper_success, success, project_reason, unchanged),
            (200, Some(false), None, true, true),
            "{label}"
        );
    }
    daemon.teardown();
}

#[test]
fn native_memory_restore_refuses_agent_foreign_and_global_writes_atomically() {
    const DEFINITION: &str = "fixture-memory-restore-writer";
    let daemon = memory_serve(true, &["gobby-memory:restore_memories"]);
    let agent = daemon.agent_session(SEED_PROJECT_ID);
    daemon.execute(
        "INSERT INTO agent_definitions (id, project_id, name, definition_json, enabled)
         VALUES (gen_random_uuid(), $1::text::uuid, $2, $3::text::jsonb, true)",
        &[
            &SEED_PROJECT_ID,
            &DEFINITION,
            &json!({"capabilities": [], "surfaces": [], "workflows": {"rule_selectors": {}}})
                .to_string(),
        ],
    );
    daemon.execute(
        "INSERT INTO session_variables (session_id, variables) VALUES ($1::text::uuid, $2::text::jsonb)
         ON CONFLICT (session_id) DO UPDATE SET variables = session_variables.variables || EXCLUDED.variables",
        &[&agent.session_id, &json!({"_agent_type": DEFINITION}).to_string()],
    );
    let named = daemon.execute(
        "UPDATE agent_runs SET agent_name = $1 WHERE child_session_id = $2::text::uuid",
        &[&DEFINITION, &agent.session_id],
    );
    assert_eq!(named, 1, "one run owns the session");
    let (_, _, _, checkout, _) = daemon.replay_target();
    let source = checkout.join(".gobby/memories.jsonl");
    let restore = || {
        post(
            &daemon,
            CALL_PATH,
            &agent.headers(),
            &json!({"server_name": RECORDS, "tool_name": "restore_memories", "arguments": {}}),
        )
    };

    let local = uuid::Uuid::new_v4().to_string();
    write_restore_source(&source, &[backup_record(&local, SEED_PROJECT_ID, false)]);
    let (status, body) = restore();
    assert_eq!(
        (
            status,
            body["success"].as_bool(),
            body["result"]["restored"].as_u64()
        ),
        (200, Some(true), Some(1)),
        "agent must reach the native handler with an authorized ordinary memory",
    );
    assert_eq!(memory_snapshot(&daemon, &[local]).len(), 1);

    let foreign_project = uuid::Uuid::new_v4().to_string();
    daemon.execute(
        "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'foreign agent restore project')",
        &[&foreign_project],
    );
    let mut foreign_outcomes = Vec::new();
    for existing in [false, true] {
        let valid = uuid::Uuid::new_v4().to_string();
        let rejected = uuid::Uuid::new_v4().to_string();
        let incoming_owner = if existing {
            seed_backup_memory(&daemon, &rejected, &foreign_project, false);
            SEED_PROJECT_ID
        } else {
            foreign_project.as_str()
        };
        write_restore_source(
            &source,
            &[
                backup_record(&valid, SEED_PROJECT_ID, false),
                backup_record(&rejected, incoming_owner, false),
            ],
        );
        let ids = [valid, rejected];
        let before = memory_snapshot(&daemon, &ids);
        let (status, body) = restore();
        foreign_outcomes.push((
            existing,
            status,
            body["success"].as_bool(),
            body["result"]["success"].as_bool(),
            body["error"]
                .as_str()
                .is_some_and(|reason| reason.to_ascii_lowercase().contains("project")),
            memory_snapshot(&daemon, &ids) == before,
        ));
    }

    let mut outcomes = Vec::new();
    for (label, existing, input_global, stale) in [
        ("new global row", None, true, false),
        ("widen a local row", Some(false), true, false),
        ("replace an existing global row", Some(true), false, false),
        ("stale update to a global row", Some(true), false, true),
    ] {
        let valid = uuid::Uuid::new_v4().to_string();
        let rejected = uuid::Uuid::new_v4().to_string();
        if let Some(global) = existing {
            seed_backup_memory(&daemon, &rejected, SEED_PROJECT_ID, global);
        }
        let mut record = backup_record(&rejected, SEED_PROJECT_ID, input_global);
        if stale {
            record["created_at"] = json!("2024-01-01T00:00:00Z");
            record["updated_at"] = record["created_at"].clone();
        }
        write_restore_source(
            &source,
            &[backup_record(&valid, SEED_PROJECT_ID, false), record],
        );
        let ids = [valid, rejected];
        let before = memory_snapshot(&daemon, &ids);
        let (status, body) = restore();
        let reason = body["error"]
            .as_str()
            .unwrap_or_default()
            .to_ascii_lowercase();
        outcomes.push((
            label,
            status,
            body["success"].as_bool(),
            body["result"]["success"].as_bool(),
            reason.contains("operator") && reason.contains("global"),
            memory_snapshot(&daemon, &ids) == before,
        ));
    }
    assert!(!ran_in_python(&daemon, RECORDS, "restore_memories"));
    for (existing, status, wrapper_success, success, project_reason, unchanged) in foreign_outcomes
    {
        assert_eq!(
            (status, wrapper_success, success, project_reason, unchanged),
            (200, Some(false), None, true, true),
            "foreign ID with an existing row: {existing}"
        );
    }
    for (label, status, wrapper_success, success, operator_reason, unchanged) in outcomes {
        assert_eq!(
            (status, wrapper_success, success, operator_reason, unchanged),
            (200, Some(false), None, true, true),
            "{label}"
        );
    }
    daemon.teardown();
}

#[test]
fn native_memory_restore_requires_an_authenticated_caller() {
    let daemon = memory_serve(true, &["gobby-memory:restore_memories"]);
    let (_, _, _, checkout, _) = daemon.replay_target();
    let id = uuid::Uuid::new_v4().to_string();
    write_restore_source(
        &checkout.join(".gobby/memories.jsonl"),
        &[backup_record(&id, SEED_PROJECT_ID, false)],
    );
    let (status, _) = daemon.request(
        "POST",
        CALL_PATH,
        json!({}),
        json!({
            "server_name": RECORDS,
            "tool_name": "restore_memories",
            "project_id": SEED_PROJECT_ID,
            "arguments": {},
        }),
    );
    assert_eq!(status, 401);
    assert!(memory_snapshot(&daemon, std::slice::from_ref(&id)).is_empty());
    assert!(!ran_in_python(&daemon, RECORDS, "restore_memories"));

    let (status, body) = tool(&daemon, RECORDS, "restore_memories", json!({}));
    assert_eq!(
        (status, body["result"]["restored"].as_u64()),
        (200, Some(1))
    );
    assert_eq!(memory_snapshot(&daemon, &[id]).len(), 1);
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
        refusals.iter().all(|(path, status, refused)| {
            *status == 401 && *refused && !relayed("POST", path)
        }) && read_status == 200
            && idle
            && !get_relayed,
        "expected native maintenance refusals and a native idle job read\n{}\nGET {REBUILD_STATUS}: {read_status}, idle={idle}, relayed={get_relayed}",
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
