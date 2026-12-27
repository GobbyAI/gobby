use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use gobby_core::family::StartupRecorder;
use gobby_core::startup_step::{self, StepOutcome};
use serde_json::{Value, json};
use tracing::Level;
use tracing_subscriber::Registry;
use tracing_subscriber::layer::SubscriberExt;

use super::{
    HOOK_STEP_FAILED, PUBLIC_STEP_NAMES, StartupProgress, UNNAMED_STEP, WORKER_PHASE_FAILED, shared,
};
use crate::startup::{START_FORM, StartForm};

const HUB_STEP: &str = "PostgreSQL hub initialized";

#[test]
fn health_snapshot_returns_pending_while_startup_records_are_locked() {
    let progress = StartupProgress::new();
    progress.finish();
    progress.mark_recovery_ready();
    progress.set_install_dir("/fixture/install");
    let records = progress.records();

    let snapshot = std::thread::scope(|scope| {
        let (send, receive) = std::sync::mpsc::channel();
        let progress = &progress;
        scope.spawn(move || send.send(progress.health_snapshot()).unwrap());
        let result = receive.recv_timeout(Duration::from_secs(2));
        drop(records);
        result.expect("health must return while the startup writer holds the records")
    });

    assert!(!snapshot.done);
    assert!(!snapshot.recovery_ready);
    assert!(snapshot.install_dir.is_none());
    assert!(progress.health_snapshot().recovery_ready);
}

/// Text no public body may carry: a path, a user id, a credential, a key and a URL with userinfo
/// and query.
const SENTINELS: [&str; 5] = [
    "/Users/sentinel-home/.gobby/x",
    "sentinel-user-6f1c",
    "sentinel-pass-91ab",
    "qdrant-key-sentinel-7f3a",
    "postgresql://u:sentinel-pass-91ab@h/db?sslpassword=sentinel-query-3d",
];

/// Records the level and message of every event.
#[derive(Clone, Default)]
struct Records(Arc<Mutex<Vec<(Level, String)>>>);

impl Records {
    fn warnings(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|(level, _)| *level == Level::WARN)
            .map(|(_, message)| message.clone())
            .collect()
    }
}

/// The `message` field of one event.
#[derive(Default)]
struct MessageOf(String);

impl tracing::field::Visit for MessageOf {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Records {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _context: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let mut message = MessageOf::default();
        event.record(&mut message);
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((*event.metadata().level(), message.0));
    }
}

fn fixed_clock(seconds: f64) -> StartupProgress {
    StartupProgress::with_clock(move || Duration::from_secs_f64(seconds))
}

/// The body parsed as JSON; a body that is not JSON is a test failure on its own line.
fn body_json(progress: &StartupProgress) -> Value {
    let body = progress.body();
    match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(error) => panic!(
            "the body is not JSON ({error}): {}",
            String::from_utf8_lossy(&body)
        ),
    }
}

fn body_text(progress: &StartupProgress) -> String {
    String::from_utf8_lossy(&progress.body()).into_owned()
}

fn error_entry(subsystem: &str, error: &str) -> Value {
    json!({"subsystem": subsystem, "error": error})
}

fn names(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|item| item.as_str().unwrap_or_default().to_owned())
                .collect()
        })
        .unwrap_or_default()
}

fn corpus() -> Value {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/contracts/startup_progress.json");
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("parse {}: {error}", path.display()))
}

/// A recorded case's inputs, replayed through the trait as a start hook would record them: each
/// recorded error is a `failed` outcome under its subsystem's name.
fn rebuild(inputs: &Value) -> StartupProgress {
    let progress = fixed_clock(
        inputs["elapsed_raw"]
            .as_f64()
            .expect("elapsed_raw is a number"),
    );
    for step in names(&inputs["completed"]) {
        progress.record_step("corpus", &step, "completed");
    }
    for step in names(&inputs["scheduled"]) {
        progress.record_step("corpus", &step, "scheduled");
    }
    for error in inputs["errors"].as_array().expect("errors is a list") {
        let subsystem = error["subsystem"].as_str().expect("subsystem is text");
        assert!(error["error"].is_string(), "error is text: {error}");
        progress.record_step("corpus", subsystem, StepOutcome::Failed.as_str());
    }
    if inputs["done"] == json!(true) {
        progress.finish();
    }
    if inputs["recovery_ready"] == json!(true) {
        progress.mark_recovery_ready();
    }
    progress
}

#[test]
fn body_matches_each_recorded_python_case_by_shape_and_safe_fields() {
    let corpus = corpus();
    assert_eq!(
        corpus["sanitized_fields"],
        json!(["errors[].error"]),
        "the corpus names errors[].error as its one sanitized field"
    );
    let cases: Vec<&Value> = corpus["cases"]
        .as_array()
        .expect("cases is a list")
        .iter()
        .filter(|case| case["source"] == json!("python"))
        .collect();
    assert_eq!(cases.len(), 4, "the corpus holds four Python cases");
    for case in cases {
        let name = case["name"].as_str().unwrap_or_default();
        let inputs = &case["inputs"];
        for step in names(&inputs["completed"])
            .iter()
            .chain(&names(&inputs["scheduled"]))
        {
            assert!(
                PUBLIC_STEP_NAMES.contains(&step.as_str()),
                "{name}: {step} is not public"
            );
        }
        let recorded = case["response"]["body_bytes"]
            .as_str()
            .expect("body_bytes is text");
        let mut expected: Value =
            serde_json::from_str(recorded).expect("the recorded body is JSON");
        assert_eq!(
            serde_json::to_string(&expected).expect("serialize"),
            recorded,
            "{name}: the recorded body round-trips through serde_json unchanged"
        );
        for entry in expected["errors"].as_array_mut().expect("errors is a list") {
            let subsystem = entry["subsystem"].as_str().unwrap_or_default();
            assert!(
                PUBLIC_STEP_NAMES.contains(&subsystem),
                "{name}: {subsystem} is not public"
            );
            entry["error"] = json!(HOOK_STEP_FAILED);
        }
        let expected = serde_json::to_string(&expected).expect("serialize");
        assert_eq!(
            body_text(&rebuild(inputs)),
            expected,
            "{name}: the native body is Python's with each error text replaced by the fixed text"
        );
    }
}

#[test]
fn record_step_routes_completed_scheduled_and_errors() {
    let progress = fixed_clock(0.0);
    progress.record_step("family-a", HUB_STEP, "completed");
    progress.record_step("family-a", "storage_and_config", "scheduled");
    progress.record_step("family-b", "config_runtime", "boom outcome text");
    progress.record_step("family-b", "storage_and_config", "completed");
    progress.record_step("family-a", "storage_and_config", "completed");

    let body = body_json(&progress);
    assert_eq!(
        body["steps_completed"],
        json!([HUB_STEP, "storage_and_config", "storage_and_config"]),
        "completed steps keep arrival order and duplicates"
    );
    assert_eq!(
        body["steps_scheduled"],
        json!(["storage_and_config"]),
        "a scheduled outcome lands in steps_scheduled"
    );
    assert_eq!(
        body["errors"],
        json!([error_entry("config_runtime", "failed; see the daemon log")]),
        "any other outcome is one error entry with the fixed hook text"
    );
}

#[test]
fn free_text_never_reaches_the_body() {
    let records = Records::default();
    let progress = fixed_clock(0.0);
    {
        let _logs = tracing::subscriber::set_default(Registry::default().with(records.clone()));
        for sentinel in SENTINELS {
            progress.record_step("family-a", sentinel, "completed");
            progress.record_step("family-a", "config_runtime", sentinel);
            progress.record_step(sentinel, sentinel, sentinel);
            startup_step::record(&progress, "family-a", sentinel, StepOutcome::Completed);
            startup_step::record(&progress, "family-a", sentinel, StepOutcome::Scheduled);
            startup_step::record(&progress, "family-a", sentinel, StepOutcome::Failed);
        }
        for sentinel in SENTINELS {
            progress.record_phase_failed(sentinel);
        }
    }

    let body = body_json(&progress);
    let mut hook_errors = Vec::new();
    for _ in SENTINELS {
        hook_errors.push(error_entry("config_runtime", HOOK_STEP_FAILED));
        hook_errors.push(error_entry(UNNAMED_STEP, HOOK_STEP_FAILED));
        hook_errors.push(error_entry(UNNAMED_STEP, HOOK_STEP_FAILED));
    }
    let phase_errors = SENTINELS.map(|_| error_entry(UNNAMED_STEP, WORKER_PHASE_FAILED));
    hook_errors.extend(phase_errors);
    assert_eq!(
        body["steps_completed"],
        json!(vec![UNNAMED_STEP; 2 * SENTINELS.len()]),
        "every sentinel name is shown as the fixed unnamed step"
    );
    assert_eq!(
        body["steps_scheduled"],
        json!(vec![UNNAMED_STEP; SENTINELS.len()]),
        "a scheduled sentinel name is shown as the fixed unnamed step"
    );
    assert_eq!(
        body["errors"],
        Value::Array(hook_errors),
        "error entries carry only public names and the two fixed texts, hook records first"
    );
    let text = body_text(&progress);
    for sentinel in SENTINELS {
        assert!(
            !text.contains(sentinel),
            "the body holds {sentinel}: {text}"
        );
    }
    let warnings = records.warnings();
    for sentinel in SENTINELS {
        assert!(
            warnings.iter().any(|message| message.contains(sentinel)),
            "no warning holds {sentinel}: {warnings:?}"
        );
    }
}

#[test]
fn a_credential_shaped_name_is_not_in_the_public_set() {
    let originals = [
        "sentinel-pass-91ab",
        "sentinel-user-6f1c",
        "qdrant-key-sentinel-7f3a",
        "fixture step",
        "/x",
        "3f2b8c1e-5d4a-4c6b-9e7f-1a2b3c4d5e6f",
    ];
    let records = Records::default();
    let progress = fixed_clock(0.0);
    {
        let _logs = tracing::subscriber::set_default(Registry::default().with(records.clone()));
        for name in originals {
            progress.record_step("family-a", name, "completed");
        }
    }

    assert_eq!(
        body_json(&progress)["steps_completed"],
        json!(vec![UNNAMED_STEP; originals.len()]),
        "a name outside the public set is shown only as the fixed unnamed step"
    );
    let text = body_text(&progress);
    for name in originals {
        assert!(
            !text.contains(&format!("\"{name}\"")),
            "the body holds {name}: {text}"
        );
    }
    let warnings = records.warnings();
    for name in originals {
        assert!(
            warnings.iter().any(|message| message.contains(name)),
            "no warning holds the original name {name}: {warnings:?}"
        );
    }
}

#[test]
fn public_step_names_are_the_hub_step_init_phases_recovery_records_then_reported_subsystems() {
    // The hub step, the five INIT_PHASES ids of lifecycle/worker_handshake.rs in order, the
    // two recovery record names the worker's tracker reports, then the subsystem ids a worker
    // start reply may report.
    assert_eq!(
        PUBLIC_STEP_NAMES,
        [
            HUB_STEP,
            "storage_and_config",
            "content_refusal",
            "startup_content",
            "config_runtime",
            "runtime_services",
            "Agent lifecycle monitor",
            "Pipeline recovery",
            "mcp_servers",
            "embeddings",
            "terminal_host",
            "code_index_bm25",
            "code_index_tasks",
            "ui_development_server",
            "communications",
        ],
        "a name enters the public set only by a reviewed edit of this list"
    );
    #[cfg(unix)]
    assert!(
        crate::lifecycle::services::REPORTED_SUBSYSTEMS
            .iter()
            .all(|id| PUBLIC_STEP_NAMES.contains(id)),
        "every reported subsystem id is a public name"
    );
}

#[test]
fn recovery_pending_starts_true_and_follows_the_marks() {
    let progress = fixed_clock(0.0);
    assert_eq!(
        body_json(&progress)["restart_recovery_pending"],
        json!(true),
        "recovery is pending at first"
    );
    progress.mark_recovery_ready();
    assert_eq!(
        body_json(&progress)["restart_recovery_pending"],
        json!(false),
        "recovery is not pending once marked ready"
    );
    progress.mark_recovery_pending();
    assert_eq!(
        body_json(&progress)["restart_recovery_pending"],
        json!(true),
        "recovery is pending again once marked pending"
    );
}

#[test]
fn begin_spawn_clears_spawn_records_and_keeps_process_records() {
    let progress = fixed_clock(0.0);
    progress.record_hub_step();
    progress.record_step("family-a", "config_runtime", "completed");
    progress.record_phase_failed("startup_content");
    progress.set_install_dir("/x");
    progress.finish();

    progress.begin_spawn();

    let body = body_json(&progress);
    assert_eq!(
        body["steps_completed"],
        json!([HUB_STEP, "config_runtime"]),
        "the hub step and the hook step are process records and survive a spawn"
    );
    assert_eq!(
        body["errors"],
        json!([]),
        "a spawn clears worker-phase errors"
    );
    assert_eq!(body["done"], json!(false), "a spawn sets done false");
    assert_eq!(progress.install_dir(), None, "a spawn clears install_dir");
}

#[test]
fn recovery_step_names_render_on_the_row() {
    let progress = fixed_clock(0.0);
    progress.record_recovery_step("Agent lifecycle monitor", StepOutcome::Completed);
    progress.record_recovery_step("Pipeline recovery", StepOutcome::Completed);
    assert_eq!(
        body_json(&progress)["steps_completed"],
        json!(["Agent lifecycle monitor", "Pipeline recovery"]),
        "both recovery names render by name, not as {UNNAMED_STEP}"
    );
}

#[test]
fn recovery_records_reset_at_each_spawn() {
    let progress = fixed_clock(0.0);
    progress.record_hub_step();
    progress.record_step("family-a", "config_runtime", "completed");
    progress.record_recovery_step("Agent lifecycle monitor", StepOutcome::Completed);

    progress.begin_spawn();
    progress.record_recovery_step("Agent lifecycle monitor", StepOutcome::Completed);

    assert_eq!(
        body_json(&progress)["steps_completed"],
        json!([HUB_STEP, "config_runtime", "Agent lifecycle monitor"]),
        "the process records survive the spawn, and the respawned worker's recovery record \
         appears once"
    );
}

#[test]
fn a_failed_recovery_record_shows_the_fixed_text() {
    let progress = fixed_clock(0.0);
    progress.record_recovery_step("Pipeline recovery", StepOutcome::Failed);
    let body = body_json(&progress);
    assert_eq!(
        body["errors"],
        json!([error_entry(
            "Pipeline recovery",
            "failed; see the daemon log"
        )]),
        "a failed recovery record carries its name and only the fixed text"
    );
    assert_eq!(
        body["steps_completed"],
        json!([]),
        "a failed record completes nothing"
    );
}

#[test]
fn install_dir_is_set_and_never_serialized() {
    let progress = fixed_clock(0.0);
    progress.set_install_dir("/x");

    assert_eq!(
        progress.install_dir().as_deref(),
        Some("/x"),
        "install_dir reads back what was set"
    );
    let text = body_text(&progress);
    assert!(
        !text.contains("install_dir"),
        "the body names install_dir: {text}"
    );
    assert!(
        !text.contains("/x"),
        "the body holds the install directory: {text}"
    );
}

#[test]
fn shared_returns_one_handle() {
    assert!(
        Arc::ptr_eq(shared(), shared()),
        "every call returns the one process-wide handle"
    );
}

#[test]
fn start_form_default_is_worker() {
    assert_eq!(
        START_FORM,
        StartForm::Worker,
        "the compiled start form is the worker form"
    );
}
