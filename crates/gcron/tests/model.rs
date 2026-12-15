use std::collections::BTreeMap;

use gobby_cron::display::{default_cron_display_name, effective_cron_display_name};
use gobby_cron::model::{CronJob, CronRun};
use serde_json::{Value, json};

#[test]
fn stored_values_and_display_round_trip() {
    let corpus: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/catalog/catalog_cron/services.json"
    ))
    .expect("read the recorded Cron service vectors");
    let cases = corpus["cases"].as_array().expect("recorded cases");
    let job_case = cases
        .iter()
        .find(|case| case["id"] == "service_create_cron")
        .expect("recorded Cron job");
    let mut full_job = job_case["expect"]["result"]["job"].clone();
    full_job["created_at"] = json!("2027-01-15T12:00:00+00:00");
    full_job["updated_at"] = full_job["created_at"].clone();
    let job: CronJob = serde_json::from_value(full_job.clone()).expect("decode stored job");
    assert_eq!(serde_json::to_value(&job).unwrap(), full_job);

    let brief_job = job.to_brief();
    assert_eq!(brief_job["name"], full_job["name"]);
    assert_eq!(brief_job["next_run_at"], full_job["next_run_at"]);
    assert_eq!(brief_job["display_name"], Value::Null);
    assert!(brief_job.get("action_config").is_none());
    assert!(brief_job.get("project_id").is_none());

    let mut legacy_job = full_job.as_object().expect("recorded job object").clone();
    legacy_job.remove("display_name");
    let legacy_job: CronJob =
        serde_json::from_value(Value::Object(legacy_job)).expect("decode job without display name");
    assert_eq!(serde_json::to_value(legacy_job).unwrap(), full_job);

    let full_run = json!({
        "id": "run:fixture",
        "cron_job_id": full_job["id"],
        "machine_id": "machine:fixture",
        "triggered_at": "2027-01-16T02:00:00+00:00",
        "started_at": "2027-01-16T02:00:00+00:00",
        "completed_at": null,
        "status": "dispatched",
        "output": null,
        "error": null,
        "agent_run_id": "child:fixture",
        "pipeline_execution_id": null,
        "scheduler_owner": "owner:fixture",
        "child": {"type": "agent_run", "id": "child:fixture", "status": "running",
                  "terminal": false, "missing": false},
        "created_at": "2027-01-16T02:00:00+00:00"
    });
    let run: CronRun = serde_json::from_value(full_run.clone()).expect("decode stored run");
    assert_eq!(serde_json::to_value(&run).unwrap(), full_run);
    let brief_run = run.to_brief();
    assert_eq!(brief_run["child"], full_run["child"]);
    assert_eq!(brief_run["completed_at"], Value::Null);
    assert!(brief_run.get("triggered_at").is_none());
    assert!(brief_run.get("output").is_none());

    let mut legacy_run = full_run.as_object().expect("run object").clone();
    legacy_run.remove("scheduler_owner");
    legacy_run.remove("pipeline_execution_id");
    let legacy_run: CronRun =
        serde_json::from_value(Value::Object(legacy_run)).expect("decode older run");
    let mut expected_run = full_run;
    expected_run["scheduler_owner"] = Value::Null;
    assert_eq!(serde_json::to_value(legacy_run).unwrap(), expected_run);

    let project_id = "89f16773-de09-4aaa-ab8c-2bdd8e5e1c48";
    let projects = BTreeMap::from([(project_id.to_owned(), "Example".to_owned())]);
    let system_name = format!("gobby:session-cleanup:project:{project_id}");
    assert_eq!(
        default_cron_display_name(&system_name, &projects).as_deref(),
        Some("Session cleanup — Example")
    );
    assert_eq!(
        effective_cron_display_name(&system_name, Some("Custom"), &projects),
        "Custom"
    );
    assert_eq!(
        effective_cron_display_name(&system_name, Some("  "), &projects),
        "Session cleanup — Example"
    );
    assert_eq!(
        default_cron_display_name(&system_name, &BTreeMap::new()).as_deref(),
        Some("Session cleanup — 89f16773")
    );
    assert_eq!(
        default_cron_display_name("gobby:github-sync", &projects).as_deref(),
        Some("Github sync")
    );
    assert_eq!(
        effective_cron_display_name("caller-chosen-name", None, &projects),
        "caller-chosen-name"
    );
    assert_eq!(
        default_cron_display_name("gobby:monitor:100-125-daily", &projects).as_deref(),
        Some("Monitor tasks #100–#125 (daily)")
    );
}
