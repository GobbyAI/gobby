//! The native cron HTTP route serves the exact bytes retained by its shell executor.

use std::fs;
use std::io::Read;

use gobby_test_support::http_sender::agent;
use serde_json::json;

use super::{Case, WAIT, get, home_of, post, start, test_hub, wait_open, wait_until};

#[test]
fn native_cron_serves_committed_shell_output() {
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
            "name": "service-lifecycle-native-cron-output",
            "project_id": "00000000-0000-0000-0000-000000000e2e",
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
    let (status, run) = post(&daemon, &format!("/api/cron/jobs/{job_id}/run"), &json!({}))
        .expect("the native manual route answers");
    assert_eq!(status, 200, "the native scheduler admitted the run: {run}");
    let run_id = run["run"]["id"].as_str().expect("admitted run id");
    let detail = format!("/api/cron/runs/{run_id}");
    assert!(
        wait_until(WAIT, || {
            get(&daemon, &detail)
                .is_some_and(|(status, body)| status == 200 && body["run"]["status"] == "completed")
        }),
        "the shell run completes: {:?}",
        get(&daemon, &detail)
    );

    let expected = b"\xffnative\0\n";
    let capture = home_of(&daemon).join(format!("cron/{run_id}/output.raw"));
    assert_eq!(fs::read(capture).expect("committed shell output"), expected);

    let response = agent()
        .get(&format!("{}{detail}/output", daemon.front_door()))
        .set(
            "Authorization",
            &format!("Bearer {}", daemon.operator_key()),
        )
        .call()
        .unwrap_or_else(|error| {
            error
                .into_response()
                .expect("the native output route answers")
        });
    assert_eq!(
        response.status(),
        200,
        "the native route serves committed output"
    );
    let mut output = Vec::new();
    response
        .into_reader()
        .read_to_end(&mut output)
        .expect("read output body");
    assert_eq!(output, expected);
    assert!(!daemon.teardown().expect("teardown").processes_alive_at_drop);
}
