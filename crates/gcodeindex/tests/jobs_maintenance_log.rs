//! The maintenance log's parity with Python's `log_gcode_maintenance_exception` (#26937,
//! maintenance_log.py:65-119): the record's exact JSON form, its rotation at 5 MiB with five
//! backups, the oversized-record refusal, the fallback when the file cannot be opened, and
//! the orphan sweep's three failure records. No record carries a credential.

use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_code::node::hub::job_maintenance::ReconcileOutcome;
use gobby_codeindex::jobs::JobCtx;
use gobby_codeindex::jobs::breaker::{BreakerLimits, SyncCircuitBreaker};
use gobby_codeindex::jobs::maintenance::{
    MaintenanceJob, MaintenanceLaunch, MaintenanceSettings, MaintenanceStore,
};
use gobby_codeindex::jobs::maintenance_launch::LaunchLease;
use gobby_codeindex::jobs::maintenance_log::{
    LoggedFailure, MAX_LOG_FILE_BYTES, MaintenanceEvent, MaintenanceLog, MaintenanceLogError,
    render_failure,
};
use gobby_codeindex::jobs::maintenance_sweep::{
    ClearOutcome, ListTarget, MaintenanceSweep, ProjectionStores, PurgeCounts, SweepCommands,
    SweepStore,
};
use gobby_codeindex::jobs::sync::{
    FailureKind, IndexedProject, ProjectionFailure, SharedBreaker, StoreError,
};
use gobby_core::child::ProviderEnvironment;
use serde_json::Value;

const PROJECT: &str = "b8d2f1e3-5c4a-4f6b-8d9e-2a3f4e5d6c7b";
const DSN: &str = "postgresql://gobby_mnt_x:log-secret-5521@hub/gobby";
const SECRET: &str = "log-secret-5521";

fn purge_failure(message: &str) -> LoggedFailure<'_> {
    LoggedFailure {
        kind: "StoreError",
        message,
    }
}

fn lines(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .expect("log file")
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn record_matches_python_json_dumps_sort_keys() {
    let line = render_failure(
        MaintenanceEvent::OrphanPurge,
        PROJECT,
        purge_failure("purge \"row\"\tfailed: café 😀"),
    );

    // json.dumps({...}, sort_keys=True) of maintenance_log.py:69-76, the traceback replaced
    // by its final line.
    let expected = concat!(
        r#"{"event": "orphan_purge", "#,
        r#""exception": "StoreError: purge \"row\"\tfailed: caf\u00e9 \ud83d\ude00\n", "#,
        r#""exception_message": "purge \"row\"\tfailed: caf\u00e9 \ud83d\ude00", "#,
        r#""exception_type": "StoreError", "#,
        r#""project_id": "b8d2f1e3-5c4a-4f6b-8d9e-2a3f4e5d6c7b", "#,
        r#""status": "failed"}"#,
    );
    assert_eq!(line, expected);
    assert_eq!(
        MaintenanceEvent::OrphanProjectionCleanup.name(),
        "orphan_projection_cleanup"
    );
}

#[test]
fn record_message_is_redacted() {
    let line = render_failure(
        MaintenanceEvent::OrphanProjectionCleanup,
        PROJECT,
        LoggedFailure {
            kind: "ProjectionFailure",
            message: &format!("connect {DSN} refused"),
        },
    );

    assert!(line.contains("orphan_projection_cleanup"), "{line}");
    assert!(!line.contains(SECRET), "{line}");
    assert!(!line.contains("gobby_mnt_x"), "{line}");
}

#[test]
fn record_carries_no_token_or_store_credential() {
    for (name, message, secret) in [
        ("grant token", "refused: token=tok-5521 sent", "tok-5521"),
        (
            "bearer",
            "refused: Authorization: Bearer brr-5521",
            "brr-5521",
        ),
        ("falkor password", "connect password=flk-5521", "flk-5521"),
        (
            "falkor url",
            "connect redis://default:flk-5521@graph:6379",
            "flk-5521",
        ),
        ("qdrant api key", "refused api_key=qdr-5521", "qdr-5521"),
    ] {
        let line = render_failure(
            MaintenanceEvent::OrphanProjectionCleanup,
            PROJECT,
            LoggedFailure {
                kind: "ProjectionFailure",
                message,
            },
        );
        assert!(!line.contains(secret), "{name}: {line}");
        assert!(line.contains("***"), "{name}: {line}");
    }
}

#[test]
fn records_append_one_line_each_under_a_created_parent() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir
        .path()
        .join("logs")
        .join("nested")
        .join("maintenance.log");
    let log = MaintenanceLog::new(path.clone());

    log.record_failure(
        MaintenanceEvent::OrphanPurge,
        PROJECT,
        purge_failure("first"),
    )
    .expect("first record");
    log.record_failure(
        MaintenanceEvent::OrphanPurge,
        PROJECT,
        purge_failure("second"),
    )
    .expect("second record");

    let rendered = |message| {
        render_failure(
            MaintenanceEvent::OrphanPurge,
            PROJECT,
            purge_failure(message),
        )
    };
    assert_eq!(
        fs::read_to_string(&path).expect("log file"),
        format!("{}\n{}\n", rendered("first"), rendered("second"))
    );
}

#[test]
fn a_write_reaching_the_limit_rotates_through_five_backups() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("maintenance.log");
    let backup = |n: u32| dir.path().join(format!("maintenance.log.{n}"));
    for n in 1..=5 {
        fs::write(backup(n), format!("b{n}")).expect("backup");
    }
    let filled = "x".repeat(usize::try_from(MAX_LOG_FILE_BYTES).unwrap() - 10);
    fs::write(&path, &filled).expect("filled log");
    let log = MaintenanceLog::new(path.clone());

    log.record_failure(
        MaintenanceEvent::OrphanPurge,
        PROJECT,
        purge_failure("rolls"),
    )
    .expect("record");

    assert_eq!(
        fs::read_to_string(&path).expect("log file"),
        format!(
            "{}\n",
            render_failure(
                MaintenanceEvent::OrphanPurge,
                PROJECT,
                purge_failure("rolls")
            )
        )
    );
    assert_eq!(fs::read_to_string(backup(1)).expect(".1"), filled);
    let shifted: Vec<_> = (2..=5)
        .map(|n| fs::read_to_string(backup(n)).expect("backup"))
        .collect();
    assert_eq!(
        shifted,
        ["b1", "b2", "b3", "b4"],
        "the oldest backup is dropped"
    );
    assert!(!backup(6).exists());
}

#[test]
fn a_write_below_the_limit_does_not_rotate() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("maintenance.log");
    fs::write(&path, "earlier\n").expect("log");
    let log = MaintenanceLog::new(path.clone());

    log.record_failure(
        MaintenanceEvent::OrphanPurge,
        PROJECT,
        purge_failure("stays"),
    )
    .expect("record");

    let written = lines(&path);
    assert_eq!(written.len(), 2);
    assert_eq!(written[0], "earlier");
    assert!(written[1].contains("stays"));
    assert!(!dir.path().join("maintenance.log.1").exists());
}

#[test]
fn an_oversized_record_is_refused_and_not_written() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("maintenance.log");
    let log = MaintenanceLog::new(path.clone());
    let message = "m".repeat(usize::try_from(MAX_LOG_FILE_BYTES).unwrap());
    let size = render_failure(
        MaintenanceEvent::OrphanPurge,
        PROJECT,
        purge_failure(&message),
    )
    .len() as u64
        + 1;

    let refused = log.record_failure(
        MaintenanceEvent::OrphanPurge,
        PROJECT,
        purge_failure(&message),
    );

    let expected = MaintenanceLogError::TooLarge {
        size,
        max: MAX_LOG_FILE_BYTES,
    };
    assert_eq!(refused, Err(expected.clone()));
    assert_eq!(
        expected.to_string(),
        format!(
            "Maintenance log record is too large ({size} emitted UTF-8 bytes exceeds 5242880 \
             byte limit)"
        )
    );
    assert!(fs::read_to_string(&path).unwrap_or_default().is_empty());
}

#[test]
fn an_unopenable_file_falls_back_without_failing() {
    let dir = tempfile::tempdir().expect("dir");
    let blocker = dir.path().join("not-a-dir");
    fs::write(&blocker, "file").expect("blocker");
    let log = MaintenanceLog::new(blocker.join("maintenance.log"));

    for message in ["first", "second"] {
        log.record_failure(
            MaintenanceEvent::OrphanPurge,
            PROJECT,
            purge_failure(message),
        )
        .expect("the fallback takes the record");
    }

    assert_eq!(fs::read_to_string(&blocker).expect("blocker"), "file");
}

// The sweep's records.

fn breaker() -> SharedBreaker {
    Arc::new(Mutex::new(SyncCircuitBreaker::new(
        "daemon-config",
        "daemon",
        "maintenance reindex",
        BreakerLimits {
            failure_threshold: 5,
            base_backoff: Duration::from_secs(30),
            max_backoff: Duration::from_secs(900),
        },
    )))
}

struct Launch {
    refuse: bool,
}

impl MaintenanceLaunch for Launch {
    fn open(&self, _project_id: &str, _timeout: Duration) -> Result<LaunchLease, String> {
        if self.refuse {
            return Err(format!("grant refused for {DSN}"));
        }
        Ok(ProviderEnvironment::from([(OsString::from("GRANT"), OsString::from(DSN))]).into())
    }
}

struct NoProjects;

impl MaintenanceStore for NoProjects {
    fn list_projects(&self) -> Result<Vec<IndexedProject>, StoreError> {
        Ok(Vec::new())
    }

    fn registry_state(&self, _project_id: &str) -> Result<(bool, bool), StoreError> {
        Ok((true, false))
    }

    fn reconcile_stale_selector(
        &self,
        _project_id: &str,
        _reason: &str,
    ) -> Result<ReconcileOutcome, StoreError> {
        Ok(ReconcileOutcome::Reconciled)
    }

    fn purge_missing_project(&self, _project_id: &str) -> Result<(), StoreError> {
        Ok(())
    }
}

struct Orphans {
    pending: Mutex<Vec<String>>,
    purge_fails: bool,
}

impl SweepStore for Orphans {
    fn orphans(&self) -> Result<Vec<String>, StoreError> {
        Ok(std::mem::take(&mut *self.pending.lock().unwrap()))
    }

    fn purge_orphan(&self, _project_id: &str) -> Result<Option<PurgeCounts>, StoreError> {
        if self.purge_fails {
            return Err(StoreError::Other(format!("purge lost {DSN}")));
        }
        Ok(Some(PurgeCounts::default()))
    }

    fn graph_listing_targets(&self, _active: &[String]) -> Result<Vec<String>, StoreError> {
        Ok(Vec::new())
    }

    fn adopt_graph_projects(&self, _ids: &[String]) -> Result<Vec<String>, StoreError> {
        Ok(Vec::new())
    }
}

struct Clears(ClearOutcome);

impl SweepCommands for Clears {
    fn graph_clear_orphan(
        &self,
        _project_id: &str,
        _env: &ProviderEnvironment,
        _cutoff: std::time::SystemTime,
        _cleanup_cutoff: std::time::SystemTime,
    ) -> ClearOutcome {
        self.0.clone()
    }

    fn vector_clear_orphan(&self, _project_id: &str, _env: &ProviderEnvironment) -> ClearOutcome {
        self.0.clone()
    }

    fn graph_projects(
        &self,
        _target: ListTarget<'_>,
        _env: &ProviderEnvironment,
    ) -> Result<Vec<String>, ProjectionFailure> {
        Ok(Vec::new())
    }
}

/// One pass over a single orphan whose sweep records into a fresh log; the records.
fn sweep_records(refuse: bool, clear: ClearOutcome, purge_fails: bool) -> Vec<Value> {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("maintenance.log");
    let sweep = MaintenanceSweep::new(
        Arc::new(Orphans {
            pending: Mutex::new(vec![PROJECT.to_owned()]),
            purge_fails,
        }),
        Some(Arc::new(Clears(clear))),
        Arc::new(|| ProjectionStores {
            graph: true,
            embedding: true,
        }),
        None,
    )
    .with_log(Arc::new(MaintenanceLog::new(path.clone())));
    MaintenanceJob::new(
        Arc::new(NoProjects),
        Some(Arc::new(Launch { refuse })),
        None,
        breaker(),
    )
    .with_sweep(sweep)
    .pass(
        &JobCtx::new(Duration::from_secs(60)),
        &MaintenanceSettings {
            interval: Duration::from_secs(3600),
            index_timeout: Duration::from_secs(600),
        },
    )
    .expect("pass");
    let text = fs::read_to_string(&path).unwrap_or_default();
    assert!(!text.contains(SECRET), "{text}");
    text.lines()
        .map(|line| serde_json::from_str(line).expect("JSON record"))
        .collect()
}

fn summary(record: &Value) -> (&str, &str, &str, &str) {
    let field = |key: &str| record[key].as_str().unwrap_or("<missing>");
    (
        field("event"),
        field("project_id"),
        field("status"),
        field("exception_type"),
    )
}

#[test]
fn sweep_records_each_failed_launch_clear_and_purge() {
    let failed_clear = ClearOutcome::Failed(ProjectionFailure {
        kind: FailureKind::Command,
        transient_text: false,
        detail: format!("graph clear lost {DSN}"),
    });
    let cases = [
        (
            "refused launch",
            sweep_records(true, ClearOutcome::Cleared, false),
            ("orphan_projection_cleanup", "LaunchRefused"),
        ),
        (
            "failed clear",
            sweep_records(false, failed_clear, false),
            ("orphan_projection_cleanup", "ProjectionFailure"),
        ),
        (
            "failed purge",
            sweep_records(false, ClearOutcome::Cleared, true),
            ("orphan_purge", "StoreError"),
        ),
    ];

    for (name, records, (event, kind)) in &cases {
        let summaries: Vec<_> = records.iter().map(summary).collect();
        assert_eq!(summaries, [(*event, PROJECT, "failed", *kind)], "{name}");
    }
}

#[test]
fn sweep_writes_no_record_for_a_clean_orphan() {
    assert!(sweep_records(false, ClearOutcome::Cleared, false).is_empty());
}
