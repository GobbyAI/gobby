//! Tasks writes through the ordinary daemon, registry, and authenticated REST tool dispatch.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use gobby_test_support::credentials::{mint_session_token, write_capability_signing_key};
use gobby_test_support::full_daemon::{FullDaemon, FullDaemonError};
use serde_json::{Value, json};

use super::{
    GDAEMON, MACHINE_ID, PROJECT_ID, REPO_ROOT, admission_open, agent, python_seed, test_hub, wait_for,
};

const SIGNING_KEY: [u8; 32] = [71; 32];
const SESSION: &str = "91810000-0000-4000-8000-000000000001";

fn call(daemon: &FullDaemon, token: &str, tool: &str, arguments: Value) -> Value {
    let response = agent()
        .post(&format!("{}/api/mcp/tools/call", daemon.front_door()))
        .set("Authorization", &format!("Bearer {token}"))
        .set("X-Gobby-Session-Id", SESSION)
        .set("X-Gobby-Project-Id", PROJECT_ID)
        .send_json(json!({
            "server_name": "gobby-tasks",
            "tool_name": tool,
            "arguments": arguments,
        }))
        .expect("the admitted Tasks call returns an envelope");
    let body = response.into_json::<Value>().expect("Tasks JSON envelope");
    assert_eq!(body["success"], true, "{tool}: {body}");
    body["result"].clone()
}

#[test]
fn production_mcp_create_claim_and_escalation_use_the_startup_bindings() {
    let url = test_hub().expect("isolated test hub");
    let daemon = FullDaemon::builder(Path::new(GDAEMON), Path::new(REPO_ROOT))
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

    let escalated = call(
        &daemon,
        &token,
        "escalate_task",
        json!({"task_id": created_id, "reason": "fixture"}),
    );
    assert_eq!(escalated, json!({}));
    let de_escalated = call(
        &daemon,
        &token,
        "de_escalate_task",
        json!({"task_id": created_id, "reason": "fixture resolved"}),
    );
    assert_eq!(de_escalated, json!({}));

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
    assert_eq!(restore["success"], false, "{restore}");
    assert_eq!(restore["error_code"], "forbidden", "{restore}");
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
        Err(FullDaemonError::Ready(reason)) => assert!(
            reason.contains("native task writes require a valid machine ID"),
            "startup must name the missing Tasks write binding"
        ),
        Err(error) => panic!("unexpected startup error: {error}"),
        Ok(daemon) => {
            daemon.teardown().expect("teardown isolated daemon");
            panic!("startup served Tasks writes without a machine binding");
        }
    }
}
