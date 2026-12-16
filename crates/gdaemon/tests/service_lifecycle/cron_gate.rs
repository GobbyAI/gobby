//! The front door refuses manual cron runs while startup reconciliation holds admission sealed.
//! Releasing reconciliation allows the same generation to open and admit the request.

use std::path::Path;

use serde_json::{Value, json};

use super::{
    Case, WAIT, admission, checkout_python, held, home_of, post, release, run_wake_seed, start,
    test_hub, wait_open, wait_until,
};

const RECONCILE_STEP: &str = "cron_startup_reconcile";
const JOB_NAME: &str = "service-lifecycle-cron-gate";

/// One field of the seed script's answer to `command`.
fn seed_value(home: &Path, command: &[&str], field: &str) -> Value {
    let line = run_wake_seed(&checkout_python(), home, command)
        .unwrap_or_else(|error| panic!("the seed command {command:?} ran: {error}"));
    line[field].clone()
}

fn cron_runs(home: &Path) -> Value {
    seed_value(home, &["cron-runs"], "runs")
}

#[test]
fn manual_cron_run_is_gated_until_startup_reconciliation_completes() {
    let Some(_url) = test_hub() else { return };
    let daemon = start(Case {
        directives: json!({"hold": {"step": RECONCILE_STEP}}),
        ..Case::default()
    });
    let home = home_of(&daemon);
    let reached = wait_until(WAIT, || held(&home, 1, RECONCILE_STEP).exists());
    assert!(reached, "the order is held at the cron startup reconcile");
    let job_id = seed_value(&home, &["cron-job", JOB_NAME], "job_id");
    let job_id = job_id.as_str().expect("the seeded job's id");
    let path = format!("/api/cron/jobs/{job_id}/run");
    let before = cron_runs(&home);

    let refused = post(&daemon, &path, &json!({}));
    let after_refusal = cron_runs(&home);
    release(&home, 1, RECONCILE_STEP);
    let (status, body) = refused.expect("the manual run answers while reconciliation is held");
    assert_eq!(status, 503, "the front door refused the manual run: {body}");
    let sealed = &body["backend"]["admission"];
    assert_eq!(sealed["state"], "sealed", "{body}");
    let generation = sealed["generation"].as_u64().expect("sealed generation");
    assert_eq!(
        after_refusal, before,
        "the refused run wrote no cron run row"
    );
    assert!(wait_open(&daemon), "admission opened after release");
    let opened = admission(&daemon).expect("open admission report");
    assert_eq!(opened["state"], "open", "{opened}");
    assert_eq!(opened["generation"], json!(generation), "{opened}");
    let (status, body) =
        post(&daemon, &path, &json!({})).expect("the manual run answers after Open");
    assert_eq!(status, 200, "the same request is admitted: {body}");
    assert_eq!(body["run"]["cron_job_id"], json!(job_id), "{body}");
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
}
