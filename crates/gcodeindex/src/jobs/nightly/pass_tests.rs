use std::ffi::OsString;
use std::fs;
use std::sync::Mutex;

use gobby_core::project::code_index_id_for_root;
use serde_json::json;

use super::super::maintenance_launch::LaunchLease;
use super::tests::fake_gcode;
use super::*;

#[derive(Default)]
struct Store {
    projects: Vec<IndexedProject>,
    receipts: Mutex<Vec<NightlyReconcileReceipt>>,
}

impl NightlyStore for Store {
    fn list_projects(&self) -> Result<Vec<IndexedProject>, StoreError> {
        Ok(self.projects.clone())
    }

    fn registry_state(&self, _: &str) -> Result<(bool, bool), StoreError> {
        Ok((true, false))
    }

    fn record_receipt(&self, receipt: &NightlyReconcileReceipt) -> Result<(), StoreError> {
        self.receipts
            .lock()
            .expect("receipts")
            .push(receipt.clone());
        Ok(())
    }
}

struct Launch {
    events: Arc<Mutex<Vec<String>>>,
    pid: Option<PathBuf>,
}

impl MaintenanceLaunch for Launch {
    fn open(&self, project_id: &str, _: Duration) -> Result<LaunchLease, String> {
        self.events
            .lock()
            .expect("events")
            .push(format!("open:{project_id}"));
        let mut env = ProviderEnvironment::from([(
            OsString::from("NIGHTLY_TEST_PROJECT"),
            OsString::from(project_id),
        )]);
        if let Some(path) = &self.pid {
            env.insert(
                OsString::from("NIGHTLY_TEST_PID"),
                path.as_os_str().to_owned(),
            );
        }
        let project_id = project_id.to_owned();
        let events = Arc::clone(&self.events);
        let pid_path = self.pid.clone();
        Ok(LaunchLease::with_release(
            env,
            Box::new(move || {
                if let Some(path) = pid_path {
                    let pid = fs::read_to_string(path).map_err(|error| error.to_string())?;
                    let child_alive = std::process::Command::new("/bin/kill")
                        .args(["-0", pid.trim()])
                        .output()
                        .map_err(|error| error.to_string())?
                        .status
                        .success();
                    if child_alive {
                        events
                            .lock()
                            .expect("events")
                            .push("revoked before child exited".to_owned());
                    }
                }
                events
                    .lock()
                    .expect("events")
                    .push(format!("release:{project_id}"));
                Ok(())
            }),
        ))
    }
}

fn project(parent: &Path, id: &str) -> IndexedProject {
    let root = parent.join(id);
    fs::create_dir_all(root.join(".gobby")).expect("project directory");
    fs::write(
        root.join(".gobby/project.json"),
        json!({"id": id}).to_string(),
    )
    .expect("project identity");
    IndexedProject {
        id: id.to_owned(),
        root: Some(root),
    }
}

fn settings(parent: &Path, apply: bool) -> NightlySettings {
    NightlySettings {
        timeout: Duration::from_secs(10),
        concurrency: 1,
        apply,
        receipt_dir: parent.join("reconcile-receipts"),
    }
}

#[tokio::test]
async fn nightly_pass_skips_ineligible_projects_and_only_reconciles_successful_repairs() {
    let fixture = tempfile::tempdir().expect("temporary fixture");
    let overlay = fixture.path().join("overlay");
    fs::create_dir(&overlay).expect("overlay checkout");
    let store = Arc::new(Store {
        projects: vec![
            project(fixture.path(), "good"),
            project(fixture.path(), "bad"),
            IndexedProject {
                id: "missing".to_owned(),
                root: None,
            },
            IndexedProject {
                id: code_index_id_for_root(&overlay),
                root: Some(overlay),
            },
        ],
        ..Store::default()
    });
    let binary = fake_gcode(
        fixture.path(),
        r#"#!/bin/sh
if [ "$1" = repair ]; then
    if [ "$NIGHTLY_TEST_PROJECT" = bad ]; then exit 7; fi
    printf '%s\n' '{}'
else
    printf '%s\n' '{"success":true,"inventory_digest":"first","points_scanned":2,"pg_symbols":1}'
fi
"#,
    );
    let events = Arc::new(Mutex::new(Vec::new()));
    let job = NightlyJob {
        binary,
        launch: Arc::new(Launch {
            events: Arc::clone(&events),
            pid: None,
        }),
        store: store.clone(),
        slot: JobSlot::default(),
    };
    let (_sender, stop) = watch::channel(false);

    let outcome = job
        .run("fixture-run", settings(fixture.path(), false), stop)
        .await;

    assert_eq!(
        outcome,
        JobOutcome::Completed(NightlyReport {
            completed: 1,
            failed: 1,
            skipped: 2
        })
    );
    let receipts = store.receipts.lock().expect("receipts");
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].project_id, "good");
    assert_eq!(receipts[0].run_id, "fixture-run");
    assert_eq!(receipts[0].mode, "dry_run");
    assert_eq!(receipts[0].digest.as_deref(), Some("first"));
    assert_eq!(
        *events.lock().expect("events"),
        ["open:good", "release:good", "open:bad", "release:bad"]
    );
}

#[tokio::test]
async fn nightly_pass_stays_single_flight_and_reaps_before_revocation() {
    let fixture = tempfile::tempdir().expect("temporary fixture");
    let pid = fixture.path().join("pid");
    let store = Arc::new(Store {
        projects: vec![project(fixture.path(), "first")],
        ..Store::default()
    });
    let binary = fake_gcode(
        fixture.path(),
        "#!/bin/sh\nprintf '%s\\n' \"$$\" > \"$NIGHTLY_TEST_PID\"\nexec /bin/sleep 30\n",
    );
    let events = Arc::new(Mutex::new(Vec::new()));
    let job = NightlyJob {
        binary,
        launch: Arc::new(Launch {
            events: Arc::clone(&events),
            pid: Some(pid.clone()),
        }),
        store: store.clone(),
        slot: JobSlot::default(),
    };
    let (sender, stop) = watch::channel(false);

    let first = job.run("first-run", settings(fixture.path(), true), stop.clone());
    tokio::pin!(first);
    tokio::select! {
        result = &mut first => panic!("pass finished before the child started: {result:?}"),
        started = tokio::time::timeout(Duration::from_secs(5), async {
            while !fs::read_to_string(&pid).is_ok_and(|text| text.ends_with('\n')) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }) => started.expect("running repair child"),
    }
    assert_eq!(
        job.run("second-run", settings(fixture.path(), false), stop)
            .await,
        JobOutcome::AlreadyRunning
    );
    sender.send(true).expect("stop watched by repair");

    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), first)
            .await
            .expect("stopped pass settles"),
        JobOutcome::Stopped
    );
    assert_eq!(
        *events.lock().expect("events"),
        ["open:first", "release:first"]
    );
    assert!(store.receipts.lock().expect("receipts").is_empty());
}

#[tokio::test]
async fn nightly_pass_records_one_apply_receipt_after_a_fresh_retry() {
    let fixture = tempfile::tempdir().expect("temporary fixture");
    let store = Arc::new(Store {
        projects: vec![project(fixture.path(), "retry")],
        ..Store::default()
    });
    let binary = fake_gcode(
        fixture.path(),
        r#"#!/bin/sh
if [ "$1" = repair ]; then
    printf '%s\n' '{}'
    exit 0
fi
[ "$1 $2" = 'vector reconcile' ] || exit 7
marker="$4/apply-attempted"
digest=first
if [ -f "$marker" ]; then digest=fresh; fi
if [ "${7:-}" = '--apply' ]; then
    [ "$9" = "$digest" ] || exit 7
    if [ "$digest" = first ]; then
        : > "$marker"
        exit 7
    fi
    printf '%s\n' '{"success":true,"complete":true}'
else
    printf '{"success":true,"inventory_digest":"%s","points_scanned":2,"pg_symbols":1}\n' "$digest"
fi
"#,
    );
    let events = Arc::new(Mutex::new(Vec::new()));
    let job = NightlyJob {
        binary,
        launch: Arc::new(Launch {
            events: Arc::clone(&events),
            pid: None,
        }),
        store: store.clone(),
        slot: JobSlot::default(),
    };
    let (_sender, stop) = watch::channel(false);

    let outcome = job
        .run("retry-run", settings(fixture.path(), true), stop)
        .await;

    assert_eq!(
        outcome,
        JobOutcome::Completed(NightlyReport {
            completed: 1,
            failed: 0,
            skipped: 0
        })
    );
    let receipts = store.receipts.lock().expect("receipts");
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].mode, "apply");
    assert_eq!(receipts[0].digest.as_deref(), Some("fresh"));
    assert_eq!(receipts[0].retries, 1);
    assert_eq!(receipts[0].outcome, "completed");
    assert_eq!(
        *events.lock().expect("events"),
        ["open:retry", "release:retry"]
    );
}
