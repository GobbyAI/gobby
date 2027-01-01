//! The nightly dream job, which Python's scheduler runs, while Rust serves Memory.

use std::fs;
use std::thread;
use std::time::{Duration, Instant};

use gobby_test_support::full_daemon::SeedContext;
use serde_json::json;
use uuid::Uuid;

use super::backend_change::{create, install_writer, read, writer};
use super::{seed_applied_config, start_memory_serve, wait_for_memory_admission};
use crate::common::gw2_harness::GatewayHarness;

const JOB: &str = "gobby:memory-dream";
/// The planner's recorded answer, and the file that lets the worker return it.
const ANSWER: &str = "gw2-dream-answer.json";
const RELEASE: &str = "gw2-dream-release";
/// Python looks for due jobs once a minute.
const JOB_STEP: Duration = Duration::from_secs(120);

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let begun = Instant::now();
    while !done() {
        assert!(begun.elapsed() < JOB_STEP, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(200));
    }
}

fn dream_statuses(daemon: &GatewayHarness) -> Vec<String> {
    daemon
        .query("SELECT status FROM memory_dream_runs ORDER BY id", &[])
        .iter()
        .map(|row| row.get(0))
        .collect()
}

/// The shared seed turns the dream off; the product default is on.
fn seed_enabled_dream(context: &SeedContext<'_>) -> Result<(), String> {
    seed_applied_config(context)?;
    let changed = postgres::Client::connect(context.database_url, postgres::NoTls)
        .and_then(|mut database| {
            database.execute(
                "UPDATE config_store SET value = 'true' WHERE key = 'memory.dream.enabled'",
                &[],
            )
        })
        .map_err(|error| error.to_string())?;
    if changed == 1 {
        Ok(())
    } else {
        Err(format!("the seed holds {changed} dream switches"))
    }
}

#[test]
fn the_python_dream_job_completes_while_rust_serves_memory() {
    let daemon = start_memory_serve(true, &[], seed_enabled_dream);
    wait_for_memory_admission(&daemon);
    let definition = install_writer(&daemon);
    let agent = writer(&daemon, &definition);
    let suffix = Uuid::new_v4();
    let outdated = format!("Outdated before the dream {suffix}");
    let dreamed = create(&daemon, &agent, &agent.session_id, &outdated, false);

    let refreshed = format!("Refreshed by the dream {suffix}");
    let home = daemon.gobby_home();
    let answer = json!({
        "summary": "Recorded answer.",
        "actions": [{
            "action": "refresh",
            "memory_id": dreamed,
            "content": refreshed,
            "reason": "Recorded answer",
            "confidence": 1.0,
        }],
    });
    fs::write(home.join(ANSWER), answer.to_string()).expect("write the recorded answer");
    let due = daemon.execute(
        "UPDATE cron_jobs SET next_run_at = now() WHERE name = $1 AND enabled",
        &[&JOB],
    );
    assert_eq!(due, 1, "the worker registers one enabled dream job");
    wait_until("the planner call", || {
        daemon
            .backend_log()
            .iter()
            .any(|event| event["event"] == "dream_planner")
    });

    // Rust writes while Python's dream is between its read and its write.
    let content = format!("Written by Rust during the dream {suffix}");
    let during = create(&daemon, &agent, &agent.session_id, &content, false);
    let running = dream_statuses(&daemon);
    assert!(
        !running.is_empty() && running.iter().all(|status| status != "interrupted"),
        "{running:?}"
    );
    fs::write(home.join(RELEASE), "").expect("release the planner");

    let mut runs = Vec::new();
    wait_until("the end of the job", || {
        runs = daemon.query(
            "SELECT r.status, concat_ws(' ', r.output, r.error) FROM cron_runs r
             JOIN cron_jobs j ON j.id = r.cron_job_id
             WHERE j.name = $1 AND r.completed_at IS NOT NULL",
            &[&JOB],
        );
        !runs.is_empty()
    });
    assert_eq!(runs.len(), 1);
    let (status, report): (String, String) = (runs[0].get(0), runs[0].get(1));
    assert_eq!(status, "completed", "{report}");
    let statuses = dream_statuses(&daemon);
    assert!(
        statuses.iter().all(|status| status == "completed"),
        "{statuses:?}: {report}"
    );

    for (memory, content) in [(&dreamed, &refreshed), (&during, &content)] {
        for record in read(&daemon, &agent, memory, false) {
            assert_eq!(&record["content"], content, "{record}: {report}");
        }
    }
    daemon.teardown();
}
