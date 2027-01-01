//! Tasks writes through the ordinary daemon, registry, and authenticated REST tool dispatch.

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::SinkExt;
use gobby_test_support::credentials::{mint_session_token, write_capability_signing_key};
use gobby_test_support::full_daemon::{FullDaemon, FullDaemonError};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::{tungstenite::Message, tungstenite::client::IntoClientRequest};

use crate::common::gw2_harness::POLICY_PROBE_BOOTSTRAP;

use super::{
    GDAEMON, MACHINE_ID, PROJECT_ID, REPO_ROOT, admission_open, agent, python_seed,
    terminal_ws_frame, test_hub, wait_for,
};

const SIGNING_KEY: [u8; 32] = [71; 32];
const SESSION: &str = "91810000-0000-4000-8000-000000000001";
const RUN: &str = "91810000-0000-4000-8000-000000000002";

fn request(daemon: &FullDaemon, token: &str, tool: &str, arguments: Value) -> Value {
    agent()
        .post(&format!("{}/api/mcp/tools/call", daemon.front_door()))
        .set("Authorization", &format!("Bearer {token}"))
        .set("X-Gobby-Session-Id", SESSION)
        .set("X-Gobby-Project-Id", PROJECT_ID)
        .send_json(json!({
            "server_name": "gobby-tasks",
            "tool_name": tool,
            "arguments": arguments,
        }))
        .expect("the admitted Tasks call returns an envelope")
        .into_json::<Value>()
        .expect("Tasks JSON envelope")
}

fn backend_log(daemon: &FullDaemon) -> Vec<Value> {
    let path = daemon.home().join("home/gw2-backend.jsonl");
    let log = match std::fs::read_to_string(path) {
        Ok(log) => log,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => panic!("read the isolated worker trace: {error}"),
    };
    log.lines()
        .map(|line| serde_json::from_str(line).expect("JSON backend event"))
        .collect()
}

fn assert_no_relay(daemon: &FullDaemon, before: usize, tool: &str) {
    let log = backend_log(daemon);
    assert!(
        !log[before..].iter().any(|event| {
            event["event"] == "internal_call"
                || (event["event"] == "request"
                    && event["path"]
                        .as_str()
                        .is_some_and(|path| path.starts_with("/api/mcp/")))
        }),
        "{tool} reached the Python worker"
    );
}

fn call(daemon: &FullDaemon, token: &str, tool: &str, arguments: Value) -> Value {
    let before = backend_log(daemon).len();
    let body = request(daemon, token, tool, arguments);
    assert_no_relay(daemon, before, tool);
    assert_eq!(body["success"], true, "{tool}: {body}");
    body["result"].clone()
}

fn assert_progress_frames(daemon: &FullDaemon, token: &str, task_id: &str) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("the websocket runtime starts");
    let mut socket = runtime.block_on(async {
        let address = daemon.front_door().replace("http://", "");
        let mut request = format!("ws://{address}/ws")
            .into_client_request()
            .expect("a websocket request");
        request.headers_mut().insert(
            "authorization",
            format!("Bearer {}", daemon.operator_key())
                .parse()
                .expect("the operator key is a header value"),
        );
        let (mut socket, _) = tokio::time::timeout(Duration::from_secs(10), async {
            let stream = TcpStream::connect(&address).await?;
            tokio_tungstenite::client_async(request, stream).await
        })
        .await
        .expect("the websocket answers")
        .expect("the websocket upgrades");
        terminal_ws_frame(&mut socket, "connection_established", None).await;
        socket
            .send(Message::text(
                json!({"type": "subscribe", "events": ["task_event"]}).to_string(),
            ))
            .await
            .expect("subscribe to task frames");
        let ack = terminal_ws_frame(&mut socket, "subscribe_success", None).await;
        assert_eq!(ack["events"], json!(["task_event"]));
        socket
    });

    for (tool, state) in [("escalate_task", "escalated"), ("de_escalate_task", "open")] {
        let result = call(
            daemon,
            token,
            tool,
            json!({"task_id": task_id, "reason": "fixture"}),
        );
        assert_eq!(result, json!({}));
        let progress = runtime.block_on(terminal_ws_frame(&mut socket, "task_event", None));
        assert_eq!(progress["event"], "task_progress");
        assert_eq!(progress["task_id"], task_id);
        assert_eq!(progress["state"], state);
        assert_eq!(progress["parent_session_id"], SESSION);
        assert_eq!(progress["run_id"], RUN);
    }
}

#[test]
fn production_mcp_create_claim_and_escalation_use_the_startup_bindings() {
    let url = test_hub().expect("isolated test hub");
    let daemon = FullDaemon::builder(Path::new(GDAEMON), Path::new(REPO_ROOT))
        .backend_script(POLICY_PROBE_BOOTSTRAP)
        .ready_on_file("gw2-worker-attached")
        .seed(|context| {
            let operator = python_seed(context)?;
            write_capability_signing_key(context.home, &SIGNING_KEY)
                .map_err(|error| error.to_string())?;
            Ok(operator)
        })
        .start()
        .expect("the full daemon starts");
    assert!(wait_for(|| admission_open(&daemon)), "admission opens");
    let mut config: postgres::Config = url.parse().expect("the isolated hub DSN parses");
    config.dbname(daemon.database_name().expect("isolated run database"));
    let mut db = config
        .connect(postgres::NoTls)
        .expect("connect to the run database");
    db.execute(
        "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
         VALUES ($1::text::uuid, $1, $2::text::uuid, 'codex', $3::text::uuid, 'paused')",
        &[&SESSION, &MACHINE_ID, &PROJECT_ID],
    )
    .expect("seed the local paused caller session");
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("time after the epoch")
        .as_secs();
    let token = mint_session_token(
        &SIGNING_KEY,
        SESSION,
        PROJECT_ID,
        MACHINE_ID,
        i64::try_from(now).expect("time fits the token claim"),
        600,
    );

    let created = call(
        &daemon,
        &token,
        "create_task",
        json!({"title": "claim on create", "category": "code", "claim": true}),
    );
    assert!(created.get("warning").is_none(), "{created}");
    let created_id = created["id"].as_str().expect("created task ID");
    let active = db
        .query_one(
            "SELECT status FROM sessions WHERE id = $1::text::uuid",
            &[&SESSION],
        )
        .expect("read the caller's activity state");
    assert_eq!(active.get::<_, String>(0), "active");

    let unassigned = call(
        &daemon,
        &token,
        "create_task",
        json!({"title": "unassigned task", "category": "code"}),
    );
    let unassigned_id = unassigned["id"].as_str().expect("unassigned task ID");
    let claimed = call(
        &daemon,
        &token,
        "claim_task",
        json!({"task_id": unassigned_id}),
    );
    assert_eq!(claimed["task_id"], unassigned_id, "{claimed}");
    for task in [created_id, unassigned_id] {
        let stored = db
            .query_one(
                "SELECT claimed_by_session_id::text FROM tasks WHERE id = $1::text::uuid",
                &[&task],
            )
            .expect("read the task holder");
        assert_eq!(stored.get::<_, Option<String>>(0).as_deref(), Some(SESSION));
    }

    db.execute(
        "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, status, prompt, task_id)
         VALUES ($1::text::uuid, $2::text::uuid, $3::text::uuid, 'codex', 'running', 'fixture', $4::text::uuid)",
        &[&RUN, &MACHINE_ID, &SESSION, &created_id],
    )
    .expect("seed the parent notification target for the claimed task");
    assert_progress_frames(&daemon, &token, created_id);

    let before = backend_log(&daemon).len();
    let restore = agent()
        .post(&format!(
            "{}/api/mcp/gobby-tasks-ops/tools/restore_tasks",
            daemon.front_door()
        ))
        .set("Authorization", &format!("Bearer {token}"))
        .set("X-Gobby-Session-Id", SESSION)
        .set("X-Gobby-Project-Id", PROJECT_ID)
        .send_json(json!({"project": PROJECT_ID}))
        .expect("restore refuses the session caller in a tool envelope")
        .into_json::<Value>()
        .expect("restore refusal JSON");
    assert_no_relay(&daemon, before, "restore_tasks");
    assert_eq!(restore["success"], false, "{restore}");
    assert_eq!(restore["error_code"], "forbidden", "{restore}");

    let mut edges = || -> i64 {
        db.query_one(
            "SELECT count(*) FROM task_dependencies
             WHERE task_id = $1::text::uuid AND depends_on = $2::text::uuid
               AND dep_type = 'blocks'",
            &[&created_id, &unassigned_id],
        )
        .expect("count the dependency edges")
        .get(0)
    };
    let edge = json!({"task_id": created_id, "depends_on": unassigned_id});
    let added = call(&daemon, &token, "add_dependency", edge.clone());
    assert_eq!(
        added,
        json!({
            "added": true, "task_id": created_id, "depends_on": unassigned_id,
            "dep_type": "blocks",
        })
    );
    assert_eq!(edges(), 1);

    // The envelope of the recorded case tasks_mcp_add_dependency_real_cycle.
    let before = backend_log(&daemon).len();
    let cycle = request(
        &daemon,
        &token,
        "add_dependency",
        json!({"task_id": unassigned_id, "depends_on": created_id}),
    );
    assert_no_relay(&daemon, before, "add_dependency");
    assert_eq!(
        cycle,
        json!({
            "success": false,
            "error": format!(
                "Adding dependency {unassigned_id} blocks {created_id} would create a cycle"
            ),
            "error_code": "EXECUTION_ERROR",
            "server_name": "gobby-tasks",
            "tool_name": "add_dependency",
            "fallback_suggestions": [],
        })
    );

    let removed = call(&daemon, &token, "remove_dependency", edge);
    assert_eq!(
        removed,
        json!({"removed": true, "task_id": created_id, "depends_on": unassigned_id})
    );
    assert_eq!(edges(), 0);
    drop(db);
    daemon.teardown().expect("teardown isolated daemon");
}

#[test]
fn production_mcp_task_writes_refuse_startup_without_a_machine_binding() {
    let started = FullDaemon::builder(Path::new(GDAEMON), Path::new(REPO_ROOT))
        .seed(|context| {
            let operator = python_seed(context)?;
            std::fs::remove_file(context.home.join("machine_id"))
                .map_err(|error| error.to_string())?;
            Ok(operator)
        })
        .start();
    match started {
        Err(FullDaemonError::FailedStart {
            reason,
            worker_pid: None,
            teardown: None,
            ..
        }) => assert!(
            reason.contains("machine_id file is missing"),
            "startup must refuse the missing machine identity"
        ),
        Err(error) => panic!("unexpected startup error: {error}"),
        Ok(daemon) => {
            daemon.teardown().expect("teardown isolated daemon");
            panic!("startup served Tasks writes without a machine binding");
        }
    }
}
