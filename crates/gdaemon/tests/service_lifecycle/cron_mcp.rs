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
