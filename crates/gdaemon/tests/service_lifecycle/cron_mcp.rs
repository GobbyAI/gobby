use serde_json::{Value, json};

use super::{Case, FullDaemon, WAIT, get, post, start, test_hub, wait_open, wait_until};

const PROJECT: &str = "00000000-0000-0000-0000-000000000e2e";

fn cron_tool(daemon: &FullDaemon, tool: &str, arguments: Value) -> Value {
    let (status, mut reply) = post(
        daemon,
        "/api/mcp/tools/call",
        &json!({
            "server_name": "gobby-cron",
            "tool_name": tool,
            "project_id": PROJECT,
            "arguments": arguments,
            "offload": false,
        }),
    )
    .expect("the operator MCP tool route answers");
    assert_eq!(status, 200, "native Cron tool {tool}: {reply}");
    assert_eq!(reply["success"], true, "native Cron tool {tool}: {reply}");
    reply.get_mut("result").map(Value::take).unwrap_or(reply)
}

#[test]
fn native_cron_mcp_admits_manual_run_and_reads_its_capture() {
    let Some(_url) = test_hub() else { return };
    let daemon = start(Case {
        cron_native: true,
        ..Case::default()
    });
    assert!(wait_open(&daemon), "native cron admission opened");

    let (status, job) = post(
        &daemon,
        "/api/cron/jobs",
        &json!({
            "name": "service-lifecycle-native-cron-mcp",
            "project_id": PROJECT,
            "schedule_type": "interval",
            "interval_seconds": 3600,
            "action_type": "shell",
            "action_config": {
                "command": "/usr/bin/printf",
                "args": ["\\377native\\000\\n"],
            },
        }),
    )
    .expect("the native create route answers");
    assert_eq!(status, 200, "the native job was created: {job}");
    let job_id = job["job"]["id"].as_str().expect("created job id");

    let admitted = cron_tool(&daemon, "run_cron_job", json!({ "job_id": job_id }));
    let run = &admitted["run"];
    assert_eq!(
        run["cron_job_id"], job_id,
        "the tool admitted the created job"
    );
    let run_id = run["id"].as_str().expect("admitted run id");
    let detail = format!("/api/cron/runs/{run_id}");
    assert!(
        wait_until(WAIT, || {
            get(&daemon, &detail)
                .is_some_and(|(status, body)| status == 200 && body["run"]["status"] == "completed")
        }),
        "the admitted shell run completes: {:?}",
        get(&daemon, &detail)
    );

    let output = cron_tool(&daemon, "get_cron_run_output", json!({ "run_id": run_id }));
    assert_eq!(
        output,
        json!({
            "run_id": run_id,
            "offset": 0,
            "data_base64": "/25hdGl2ZQAK",
            "bytes_returned": 9,
            "total_bytes": 9,
            "next_offset": null,
        })
    );
    assert!(!daemon.teardown().expect("teardown").processes_alive_at_drop);
}

#[test]
fn native_cron_mcp_keeps_null_update_and_missing_run_contracts() {
    let Some(_url) = test_hub() else { return };
    let daemon = start(Case {
        cron_native: true,
        ..Case::default()
    });
    assert!(wait_open(&daemon), "native cron admission opened");
    let job = create_shell_job(&daemon);
    let job_id = job["id"].as_str().expect("created job id");

    let empty = operator_cron_reply(
        &daemon,
        PROJECT,
        "update_cron_job",
        json!({"job_id": job_id, "description": null}),
    );
    let updated = cron_tool(
        &daemon,
        "update_cron_job",
        json!({"job_id": job_id, "name": "renamed-cron-mcp", "description": null}),
    );
    let missing = operator_cron_reply(
        &daemon,
        PROJECT,
        "run_cron_job",
        json!({"job_id": uuid::Uuid::new_v4()}),
    );

    assert_eq!(updated["job"]["name"], "renamed-cron-mcp");
    assert_eq!(
        (
            empty["success"].as_bool(),
            empty["error"].as_str(),
            updated["job"]["description"].as_str(),
            missing["error_code"].as_str(),
        ),
        (
            Some(false),
            Some("No fields to update"),
            Some("keep this description"),
            Some("cron_job_not_found"),
        ),
        "empty update, mixed update, and missing-run envelopes: {empty}; {updated}; {missing}"
    );
    assert!(!daemon.teardown().expect("teardown").processes_alive_at_drop);
}

#[cfg(unix)]
#[test]
fn native_cron_mcp_refuses_foreign_reads_and_agent_mutation() {
    use std::time::{SystemTime, UNIX_EPOCH};

    use gobby_core::grant::AGENT_RUN_HEADER;
    use gobby_test_support::credentials::{
        AgentTokenClaims, mint_agent_token, write_capability_signing_key,
    };
    use gobby_test_support::http_sender::agent;

    const SIGNING_KEY: [u8; 32] = [37; 32];
    const MACHINE: &str = "21000000-0000-4000-8000-000000000002";
    const SESSION: &str = "437a0000-0000-4000-8000-000000000001";
    const FOREIGN: &str = "437a0000-0000-4000-8000-000000000002";
    const RUN: &str = "437a0000-0000-4000-8000-000000000003";
    const CHILD: &str = "437a0000-0000-4000-8000-000000000004";
    const DEFINITION: &str = "synthetic-cron-seat";

    let Some(url) = test_hub() else { return };
    let daemon = super::start_seeded(|context| {
        let operator = super::seed(Case {
            cron_native: true,
            ..Case::default()
        })(context)?;
        write_capability_signing_key(context.home, &SIGNING_KEY)
            .map_err(|error| error.to_string())?;
        Ok(operator)
    });
    assert!(wait_open(&daemon), "native cron admission opened");
    let mut config: postgres::Config = url.parse().expect("isolated hub DSN");
    config.dbname(daemon.database_name().expect("isolated run database"));
    let mut db = config
        .connect(postgres::NoTls)
        .expect("isolated run database");
    db.execute(
        "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'foreign-cron-mcp')",
        &[&FOREIGN],
    )
    .expect("seed the foreign project");
    db.execute(
        "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
         VALUES ($1::text::uuid, $1, $3::text::uuid, 'codex', $4::text::uuid, 'paused'),
                ($2::text::uuid, $2, $3::text::uuid, 'codex', $4::text::uuid, 'paused')",
        &[&SESSION, &CHILD, &MACHINE, &PROJECT],
    )
    .expect("seed the parent and child sessions");
    // The caller run is named after an enabled definition, so the daemon can set its session up.
    db.execute(
        "INSERT INTO agent_definitions (id, name, enabled, source, tags, definition_json)
         VALUES (gen_random_uuid(), $1, true, 'installed', '[]'::jsonb, $2)",
        &[
            &DEFINITION,
            &json!({
                "name": DEFINITION,
                "prompts": {"agent": "Synthetic cron seat."},
                "workflows": {"rule_selectors": {"include": ["tag:default"]}},
            }),
        ],
    )
    .expect("seed the caller run's definition");
    db.execute(
        "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, agent_name, provider,
                                 status, prompt)
         VALUES ($1::text::uuid, $2::text::uuid, $3::text::uuid, $4::text::uuid, $5, 'codex',
                 'running', 'fixture')",
        &[&RUN, &MACHINE, &SESSION, &CHILD, &DEFINITION],
    )
    .expect("seed the active caller run");
    db.execute(
        "UPDATE sessions SET agent_run_id = $1::text::uuid WHERE id = $2::text::uuid",
        &[&RUN, &CHILD],
    )
    .expect("link the child session to the caller run");
    drop(db);

    let job = create_shell_job(&daemon);
    let job_id = job["id"].as_str().expect("created job id");
    let foreign = operator_cron_reply(&daemon, FOREIGN, "get_cron_job", json!({"job_id": job_id}));
    assert_eq!(foreign["success"], false, "foreign read: {foreign}");
    assert_eq!(foreign["error_code"], "missing", "foreign read: {foreign}");

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("current time");
    let iat = i64::try_from(now.as_secs()).expect("time fits the token claim");
    let token = mint_agent_token(
        &SIGNING_KEY,
        &AgentTokenClaims {
            session_id: CHILD,
            project_id: PROJECT,
            machine_id: MACHINE,
            iat,
            exp: iat + 600,
            agent_run_id: Some(RUN),
            managed_execution_id: None,
            kind: Some("agent_run"),
        },
    );
    let agent_call = |tool| {
        agent()
            .post(&format!("{}/api/mcp/tools/call", daemon.front_door()))
            .set("Authorization", &format!("Bearer {token}"))
            .set("X-Gobby-Session-Id", CHILD)
            .set("X-Gobby-Project-Id", PROJECT)
            .set(AGENT_RUN_HEADER, RUN)
            .send_json(cron_request(PROJECT, tool, json!({"job_id": job_id})))
            .expect("the authenticated tool call returns an envelope")
            .into_json::<Value>()
            .expect("Cron tool JSON envelope")
    };
    let readable = agent_call("get_cron_job");
    assert_eq!(readable["success"], true, "agent read: {readable}");
    let refused = agent_call("toggle_cron_job");
    assert_eq!(refused["success"], false, "agent mutation: {refused}");
    assert_eq!(
        refused["error_code"], "forbidden",
        "agent mutation: {refused}"
    );
    let persisted = cron_tool(&daemon, "get_cron_job", json!({"job_id": job_id}));
    assert_eq!(
        persisted["job"]["enabled"], job["enabled"],
        "job was not toggled"
    );
    assert!(!daemon.teardown().expect("teardown").processes_alive_at_drop);
}

fn create_shell_job(daemon: &FullDaemon) -> Value {
    let (status, job) = post(
        daemon,
        "/api/cron/jobs",
        &json!({
            "name": "native-cron-mcp-control",
            "description": "keep this description",
            "project_id": PROJECT,
            "schedule_type": "interval",
            "interval_seconds": 3600,
            "action_type": "shell",
            "action_config": {"command": "/usr/bin/true"}
        }),
    )
    .expect("native create route answers");
    assert_eq!(status, 200, "native job creation: {job}");
    job["job"].clone()
}

fn operator_cron_reply(daemon: &FullDaemon, project: &str, tool: &str, arguments: Value) -> Value {
    let (status, reply) = post(
        daemon,
        "/api/mcp/tools/call",
        &cron_request(project, tool, arguments),
    )
    .expect("operator Cron tool answers");
    assert_eq!(status, 200, "operator Cron tool {tool}: {reply}");
    reply
}

fn cron_request(project: &str, tool: &str, arguments: Value) -> Value {
    json!({
        "server_name": "gobby-cron",
        "tool_name": tool,
        "project_id": project,
        "arguments": arguments,
        "offload": false,
    })
}
