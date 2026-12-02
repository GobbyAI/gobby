//! R4's manual-run seam across the Open edge (J4): with the recovery order held after `Open`
//! and before the cron startup reconcile, a manual cron run passes the front door's gate and the
//! worker refuses it as `cron_reconciliation_pending`, writing no run. Once the reconcile is
//! released, the same request is admitted.

use std::path::Path;

use gobby_test_support::full_daemon::FullDaemon;
use gobby_test_support::http_sender::agent;
use serde_json::{Value, json};

use super::{
    Case, WAIT, admission_state, checkout_python, held, home_of, release, run_wake_seed, start,
    test_hub, wait_open, wait_until,
};

const RECONCILE_STEP: &str = "cron_startup_reconcile";
const PENDING: &str = "cron_reconciliation_pending";
const RETRY_AFTER: &str = "5";
const JOB_NAME: &str = "service-lifecycle-cron-gate";

/// An operator manual run of `job_id`: its status, `Retry-After` header and JSON body, whatever
/// the status; `None` when it did not complete.
fn manual_run(daemon: &FullDaemon, job_id: &str) -> Option<(u16, Option<String>, Value)> {
    let url = format!("{}/api/cron/jobs/{job_id}/run", daemon.front_door());
    let result = agent()
        .post(&url)
        .set(
            "Authorization",
            &format!("Bearer {}", daemon.operator_key()),
        )
        .set("Content-Type", "application/json")
        .send_string("{}");
    let response = match result {
        Ok(response) => response,
        Err(error) => error.into_response()?,
    };
    let status = response.status();
    let retry_after = response.header("retry-after").map(str::to_owned);
    let body = response
        .into_string()
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(Value::Null);
    Some((status, retry_after, body))
}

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
fn a_manual_cron_run_is_refused_by_the_worker_until_its_reconcile_then_admitted() {
    let Some(_url) = test_hub() else { return };
    let daemon = start(Case {
        directives: json!({"hold": {"step": RECONCILE_STEP}}),
        ..Case::default()
    });
    let home = home_of(&daemon);
    assert!(wait_open(&daemon), "the generation opened");
    let reached = wait_until(WAIT, || held(&home, 1, RECONCILE_STEP).exists());
    assert!(reached, "the order is held at the cron startup reconcile");
    assert_eq!(admission_state(&daemon).as_deref(), Some("open"));
    let job_id = seed_value(&home, &["cron-job", JOB_NAME], "job_id");
    let job_id = job_id.as_str().expect("the seeded job's id");
    let before = cron_runs(&home);

    let refused = manual_run(&daemon, job_id).expect("the manual run answers");
    let after_refusal = cron_runs(&home);
    release(&home, 1, RECONCILE_STEP);
    let mut admitted = None;
    let answered = wait_until(WAIT, || {
        admitted = manual_run(&daemon, job_id);
        admitted
            .as_ref()
            .is_some_and(|(status, _, _)| *status == 200)
    });

    let (status, retry_after, body) = refused;
    assert_eq!(status, 503, "the worker refused the manual run: {body}");
    assert!(
        body["backend"]["admission"].is_null(),
        "the front door forwarded the request, so its gate did not answer: {body}"
    );
    assert_eq!(body["detail"]["code"], json!(PENDING), "{body}");
    assert_eq!(body["detail"]["retryable"], json!(true), "{body}");
    assert_eq!(retry_after.as_deref(), Some(RETRY_AFTER));
    assert_eq!(
        after_refusal, before,
        "the refused run wrote no cron run row"
    );
    assert!(
        answered,
        "the same request is admitted after the reconcile: {admitted:?}"
    );
    let (_, _, body) = admitted.expect("the admitted answer");
    assert_eq!(body["run"]["cron_job_id"], json!(job_id), "{body}");
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
}
