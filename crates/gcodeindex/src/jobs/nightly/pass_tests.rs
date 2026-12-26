use std::ffi::OsString;
use std::fs;
use std::sync::{Mutex, mpsc};

use gobby_core::child::ProviderEnvironment;
use gobby_core::project::code_index_id_for_root;
use serde_json::json;
use tokio::sync::Notify;

use super::super::maintenance_launch::LaunchLease;
use super::tests::{fake_gcode, wait_for_fixture};
use super::*;

#[derive(Default)]
struct Store {
    projects: Vec<IndexedProject>,
    unregistered: Option<String>,
    receipt_fails: bool,
    receipts: Mutex<Vec<NightlyReconcileReceipt>>,
    inventory_gate: Option<InventoryGate>,
}

struct InventoryGate {
    started: Arc<Notify>,
    resume: Mutex<mpsc::Receiver<()>>,
}

impl NightlyStore for Store {
    fn list_projects(&self) -> Result<Vec<IndexedProject>, StoreError> {
        if let Some(gate) = &self.inventory_gate {
            gate.started.notify_one();
            gate.resume
                .lock()
                .expect("inventory gate")
                .recv_timeout(Duration::from_secs(5))
                .expect("release project inventory");
        }
        Ok(self.projects.clone())
    }

    fn registry_state(&self, id: &str) -> Result<(bool, bool), StoreError> {
        Ok((self.unregistered.as_deref() != Some(id), false))
    }

    fn record_receipt(&self, receipt: &NightlyReconcileReceipt) -> Result<(), StoreError> {
        if self.receipt_fails {
            return Err(StoreError::Other(
                "fixture could not store receipt".to_owned(),
            ));
        }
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
        if project_id == "no-grant" {
            return Err("fixture refused grant".to_owned());
        }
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
        report_limit_bytes: DEFAULT_REPORT_LIMIT_BYTES,
        receipt_dir: parent.join("reconcile-receipts"),
    }
}

#[tokio::test]
async fn nightly_pass_skips_ineligible_projects_and_only_reconciles_successful_repairs() {
    let fixture = tempfile::tempdir().expect("temporary fixture");
    let overlay = fixture.path().join("overlay");
    fs::create_dir(&overlay).expect("overlay checkout");
    let overlay_id = code_index_id_for_root(&overlay);
    let store = Arc::new(Store {
        projects: vec![
            project(fixture.path(), "bad"),
            project(fixture.path(), "no-grant"),
            project(fixture.path(), "good"),
            IndexedProject {
                id: "missing".to_owned(),
                root: None,
            },
            IndexedProject {
                id: overlay_id.clone(),
                root: Some(overlay),
            },
        ],
        unregistered: Some(overlay_id),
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
            failed: 2,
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
        [
            "open:bad",
            "release:bad",
            "open:no-grant",
            "open:good",
            "release:good"
        ]
    );
}

#[tokio::test]
async fn nightly_pass_stays_single_flight_and_reaps_before_revocation() {
    assert!(stopped_pass_reaps_child(false).await.is_empty());
}

#[tokio::test]
async fn nightly_pass_stops_during_reconcile_without_opening_the_next_project() {
    let receipts = stopped_pass_reaps_child(true).await;
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].outcome, "failed");
}

async fn stopped_pass_reaps_child(during_reconcile: bool) -> Vec<NightlyReconcileReceipt> {
    let fixture = tempfile::tempdir().expect("temporary fixture");
    let pid = fixture.path().join("pid");
    let store = Arc::new(Store {
        projects: vec![
            project(fixture.path(), "first"),
            project(fixture.path(), "next"),
        ],
        ..Store::default()
    });
    let repair_success = if during_reconcile {
        "if [ \"$1\" = repair ]; then printf '%s\\n' '{}'; exit 0; fi\n"
    } else {
        ""
    };
    let binary = fake_gcode(
        fixture.path(),
        &format!(
            "#!/bin/sh\n{repair_success}printf '%s\\n' \"$$\" > \"$NIGHTLY_TEST_PID\"\nexec /bin/sleep 30\n"
        ),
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
        started = tokio::time::timeout(Duration::from_secs(5), wait_for_fixture(|| {
            fs::read_to_string(&pid).ok().filter(|text| text.ends_with('\n')).map(drop)
        })) => started.expect("running repair child"),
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
    std::mem::take(&mut *store.receipts.lock().expect("receipts"))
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

#[tokio::test]
async fn nightly_pass_records_failed_reconcile_without_failing_the_repair() {
    let fixture = tempfile::tempdir().expect("temporary fixture");
    let item = project(fixture.path(), "repair-only");
    let attempts = item.root.as_ref().expect("root").join("attempts");
    let store = Arc::new(Store {
        projects: vec![item],
        ..Store::default()
    });
    let binary = fake_gcode(
        fixture.path(),
        r#"#!/bin/sh
if [ "$1" = repair ]; then printf '%s\n' '{}'; exit 0; fi
printf '%s\n' attempted >> "$4/attempts"
exit 7
"#,
    );
    let job = NightlyJob {
        binary,
        launch: Arc::new(Launch {
            events: Arc::default(),
            pid: None,
        }),
        store: store.clone(),
        slot: JobSlot::default(),
    };
    let (_sender, stop) = watch::channel(false);

    let outcome = job
        .run("failed-reconcile", settings(fixture.path(), false), stop)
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
    assert_eq!(receipts[0].outcome, "failed");
    assert_eq!(receipts[0].retries, 2);
    assert_eq!(
        fs::read_to_string(attempts)
            .expect("reconcile attempts")
            .lines()
            .count(),
        3
    );
}

#[tokio::test]
async fn nightly_pass_admits_two_parallel_projects_at_a_time() {
    let fixture = tempfile::tempdir().expect("temporary fixture");
    let store = Arc::new(Store {
        projects: ["one", "two", "three"]
            .map(|id| project(fixture.path(), id))
            .into(),
        ..Store::default()
    });
    let binary = fake_gcode(
        fixture.path(),
        r#"#!/bin/sh
if [ "$1" = repair ]; then
    base="${3%/*}"
    printf '%s\n' "start:$NIGHTLY_TEST_PROJECT" >> "$base/order"
    while [ ! -f "$base/release" ]; do /bin/sleep 0.01; done
    printf '%s\n' "end:$NIGHTLY_TEST_PROJECT" >> "$base/order"
    printf '%s\n' '{}'
else
    printf '%s\n' '{"success":true,"inventory_digest":"dry","points_scanned":2,"pg_symbols":1}'
fi
"#,
    );
    let job = NightlyJob {
        binary,
        launch: Arc::new(Launch {
            events: Arc::default(),
            pid: None,
        }),
        store,
        slot: JobSlot::default(),
    };
    let (sender, stop) = watch::channel(false);
    let mut config = settings(fixture.path(), false);
    config.concurrency = 2;
    let order = fixture.path().join("order");
    let pass = job.run("parallel", config, stop);
    tokio::pin!(pass);

    let order_path = &order;
    let order_at_least = |count: usize| {
        wait_for_fixture(move || {
            fs::read_to_string(order_path)
                .ok()
                .filter(|rows| rows.lines().count() >= count)
        })
    };
    let started = tokio::select! {
        result = &mut pass => panic!("pass finished before parallel dispatch: {result:?}"),
        started = tokio::time::timeout(Duration::from_secs(5), async {
            let two = order_at_least(2).await;
            // Both admitted children remain blocked until this observation ends.
            tokio::time::timeout(Duration::from_millis(500), order_at_least(3)).await.unwrap_or(two)
        }) => started,
    };
    fs::write(fixture.path().join("release"), "").expect("release fixture children");
    if started.is_err() {
        sender.send(true).expect("stop watched by pass");
    }
    let outcome = pass.await;

    assert_eq!(started.expect("two projects overlap").lines().count(), 2);
    assert_eq!(
        outcome,
        JobOutcome::Completed(NightlyReport {
            completed: 3,
            failed: 0,
            skipped: 0
        })
    );
    let rows = fs::read_to_string(order).expect("recorded dispatch order");
    assert!(
        rows.lines()
            .nth(2)
            .is_some_and(|row| row.starts_with("end:")),
        "a third project started before either active repair finished: {rows}"
    );
    assert_eq!(rows.lines().count(), 6);
}

#[tokio::test]
async fn nightly_pass_accepts_large_repair_and_reconcile_output() {
    let fixture = tempfile::tempdir().expect("temporary fixture");
    let store = Arc::new(Store {
        projects: vec![
            project(fixture.path(), "large-repair"),
            project(fixture.path(), "large-reconcile"),
        ],
        ..Store::default()
    });
    let binary = fake_gcode(
        fixture.path(),
        r#"#!/bin/sh
if [ "$1:$NIGHTLY_TEST_PROJECT" = 'repair:large-repair' ]; then
    /usr/bin/awk 'BEGIN { for (i=0; i<25000; i++) print "repair fixture output to be discarded entirely" }'
elif [ "$1:$NIGHTLY_TEST_PROJECT" = 'vector:large-reconcile' ]; then
    printf '%s' '{"success":true,"inventory_digest":"large","points_scanned":30000,"pg_symbols":1,"orphan_ids":['
    /usr/bin/awk 'BEGIN { for (i=0; i<30000; i++) printf "\"fixture-point-with-a-long-distinct-id-%06d\",", i }'
    printf '%s\n' '"last"]}'
else
    printf '%s\n' '{"success":true,"inventory_digest":"small","points_scanned":1,"pg_symbols":1}'
fi
"#,
    );
    let job = NightlyJob::new(
        binary,
        Arc::new(Launch {
            events: Arc::default(),
            pid: None,
        }),
        store.clone(),
    );
    let (_sender, stop) = watch::channel(false);

    let outcome = job
        .run("large-output", settings(fixture.path(), false), stop)
        .await;

    let receipts = store.receipts.lock().expect("receipts");
    let digests: Vec<_> = receipts
        .iter()
        .map(|receipt| receipt.digest.as_deref())
        .collect();
    assert_eq!(
        (outcome, digests.as_slice()),
        (
            JobOutcome::Completed(NightlyReport {
                completed: 2,
                failed: 0,
                skipped: 0
            }),
            &[Some("small"), Some("large")][..]
        )
    );
}

#[tokio::test]
async fn nightly_pass_records_an_over_limit_reconcile_report_as_failed() {
    let fixture = tempfile::tempdir().expect("temporary fixture");
    let store = Arc::new(Store {
        projects: vec![project(fixture.path(), "large-report")],
        ..Store::default()
    });
    let binary = fake_gcode(
        fixture.path(),
        r#"#!/bin/sh
if [ "$1" = repair ]; then printf '%s\n' '{}'; exit 0; fi
printf '%s' '{"success":true,"inventory_digest":"valid","points_scanned":1,"pg_symbols":1}'
printf '%256s' ''
"#,
    );
    let job = NightlyJob::new(
        binary,
        Arc::new(Launch {
            events: Arc::default(),
            pid: None,
        }),
        store.clone(),
    );
    let mut settings = settings(fixture.path(), false);
    settings.report_limit_bytes = 256;
    let (_sender, stop) = watch::channel(false);

    let outcome = job.run("oversize-report", settings, stop).await;

    assert_eq!(
        outcome,
        JobOutcome::Completed(NightlyReport {
            completed: 1,
            failed: 0,
            skipped: 0
        })
    );
    let receipts = store.receipts.lock().expect("receipts");
    let [receipt] = receipts.as_slice() else {
        panic!("expected one receipt, got {receipts:?}");
    };
    assert_eq!(receipt.outcome, "failed");
    assert!(
        receipt.error.as_deref().is_some_and(|error| {
            error.contains("gcode reconciliation report exceeded 256 bytes")
        }),
        "{receipt:?}"
    );
}

#[tokio::test]
async fn nightly_pass_reports_receipt_storage_failure_after_revoking_the_lease() {
    let fixture = tempfile::tempdir().expect("temporary fixture");
    let store = Arc::new(Store {
        projects: vec![project(fixture.path(), "no-receipt")],
        receipt_fails: true,
        ..Store::default()
    });
    let binary = fake_gcode(
        fixture.path(),
        r#"#!/bin/sh
printf '%s\n' '{"success":true,"inventory_digest":"dry","points_scanned":2,"pg_symbols":1}'
"#,
    );
    let events = Arc::new(Mutex::new(Vec::new()));
    let job = NightlyJob::new(
        binary,
        Arc::new(Launch {
            events: Arc::clone(&events),
            pid: None,
        }),
        store,
    );
    let (_sender, stop) = watch::channel(false);

    let outcome = job
        .run("storage-failure", settings(fixture.path(), false), stop)
        .await;

    assert_eq!(
        *events.lock().expect("events"),
        ["open:no-receipt", "release:no-receipt"]
    );
    assert_eq!(
        outcome,
        JobOutcome::Completed(NightlyReport {
            completed: 0,
            failed: 1,
            skipped: 0
        })
    );
}

#[tokio::test]
async fn dropping_an_active_pass_cancels_children_and_retains_its_slot_until_revocation() {
    let fixture = tempfile::tempdir().expect("temporary fixture");
    let pid = fixture.path().join("pid");
    let store = Arc::new(Store {
        projects: vec![project(fixture.path(), "discarded")],
        ..Store::default()
    });
    let release = fixture.path().join("discarded/emergency-release");
    let binary = fake_gcode(
        fixture.path(),
        "#!/bin/sh\nprintf '%s\\n' \"$$\" > \"$NIGHTLY_TEST_PID\"\nwhile [ ! -f \"$3/emergency-release\" ]; do /bin/sleep 0.01; done\nexit 7\n",
    );
    let events = Arc::new(Mutex::new(Vec::new()));
    let job = NightlyJob::new(
        binary,
        Arc::new(Launch {
            events: Arc::clone(&events),
            pid: Some(pid.clone()),
        }),
        store,
    );
    let (_sender, stop) = watch::channel(false);
    let mut pass = Box::pin(job.run("discarded-pass", settings(fixture.path(), false), stop));
    tokio::select! {
        result = &mut pass => panic!("pass finished before repair started: {result:?}"),
        started = tokio::time::timeout(Duration::from_secs(5), wait_for_fixture(|| {
            fs::read_to_string(&pid).ok()?.trim().parse::<u32>().ok()
        })) => { started.expect("repair started"); }
    }

    drop(pass);
    let retained = job.slot.is_busy();
    if !retained {
        // Let the unfixed worker exit while the runtime still drives its child.
        fs::write(release, "").expect("release an orphaned RED fixture");
    }
    let cleanup = tokio::time::timeout(
        Duration::from_secs(5),
        wait_for_fixture(|| {
            (!job.slot.is_busy() && events.lock().expect("events").len() >= 2).then_some(())
        }),
    )
    .await;
    assert!(
        retained,
        "dropping the caller released the slot before child cleanup"
    );
    cleanup.expect("dropped pass finishes cleanup promptly");
    assert_eq!(
        *events.lock().expect("events"),
        ["open:discarded", "release:discarded"]
    );
}

#[tokio::test]
async fn dropping_a_pass_during_inventory_keeps_the_slot_and_admits_no_project() {
    let fixture = tempfile::tempdir().expect("temporary fixture");
    let inventory_started = Arc::new(Notify::new());
    let (resume, blocked) = mpsc::channel();
    let store = Arc::new(Store {
        projects: vec![project(fixture.path(), "discarded")],
        inventory_gate: Some(InventoryGate {
            started: Arc::clone(&inventory_started),
            resume: Mutex::new(blocked),
        }),
        ..Store::default()
    });
    let events = Arc::new(Mutex::new(Vec::new()));
    let job = NightlyJob::new(
        fake_gcode(fixture.path(), "#!/bin/sh\nexit 7\n"),
        Arc::new(Launch {
            events: Arc::clone(&events),
            pid: None,
        }),
        store,
    );
    let (_sender, stop) = watch::channel(false);
    let mut pass = Box::pin(job.run("inventory-pass", settings(fixture.path(), false), stop));
    tokio::select! {
        result = &mut pass => panic!("pass finished before inventory started: {result:?}"),
        started = tokio::time::timeout(Duration::from_secs(5), inventory_started.notified()) => {
            started.expect("project inventory started");
        }
    }

    drop(pass);
    let retained = job.slot.is_busy();
    resume.send(()).expect("release project inventory");
    assert!(
        retained,
        "dropping the caller released the slot during inventory"
    );
    tokio::time::timeout(
        Duration::from_secs(5),
        wait_for_fixture(|| (!job.slot.is_busy()).then_some(())),
    )
    .await
    .expect("slot released after inventory finished");
    assert!(events.lock().expect("events").is_empty());
}
