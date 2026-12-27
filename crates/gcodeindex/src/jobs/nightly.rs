//! Nightly repair of registered projects through scoped, managed gcode children.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gobby_code::node::hub::job_reconcile::{
    NightlyReconcileReceipt, reconcile_project_with_gateway,
};
use gobby_core::child::{CancelSignal, ProviderEnvironment};
use gobby_core::project::code_index_id_for_root;
use tokio::runtime::Handle;
use tokio::sync::watch;
use tokio::task::{JoinSet, spawn_blocking};

use super::child::redact;
use super::maintenance::{Eligibility, MaintenanceLaunch, resolve_indexed_project};
use super::run::{JobOutcome, JobSlot};
use super::sync::{IndexedProject, ProjectionFailure, StoreError};
use command::{ScopedGcode, UNCONFIRMED_CHILD};

mod command;
pub mod production;

pub const DEFAULT_REPORT_LIMIT_BYTES: usize = 64 * 1024 * 1024;

/// Inventory and receipt storage for a nightly run.
pub trait NightlyStore: Send + Sync {
    fn list_projects(&self) -> Result<Vec<IndexedProject>, StoreError>;
    fn registry_state(&self, project_id: &str) -> Result<(bool, bool), StoreError>;
    fn record_receipt(&self, receipt: &NightlyReconcileReceipt) -> Result<(), StoreError>;

    /// A local check that does not open a database connection.
    fn check_admitted(&self) -> Result<(), String> {
        Ok(())
    }

    fn add_child_authority(&self, _env: &mut ProviderEnvironment) {}

    fn record_repair(
        &self,
        _run_id: &str,
        _project_id: &str,
        _root: &Path,
        _duration: Duration,
        _result: Result<(), &ProjectionFailure>,
    ) {
    }
}

/// Runs at most one nightly pass on this scheduler's project inventory.
pub struct NightlyJob {
    binary: PathBuf,
    launch: Arc<dyn MaintenanceLaunch>,
    store: Arc<dyn NightlyStore>,
    slot: JobSlot,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct NightlyReport {
    pub completed: usize,
    pub failed: usize,
    pub skipped: usize,
}

/// A run-wide snapshot of settings.
pub struct NightlySettings {
    pub timeout: Duration,
    pub concurrency: usize,
    pub apply: bool,
    /// Maximum bytes retained from a reconciliation JSON report.
    pub report_limit_bytes: usize,
    pub receipt_dir: PathBuf,
}

impl NightlyJob {
    pub fn new(
        installed_gcode: PathBuf,
        launch: Arc<dyn MaintenanceLaunch>,
        store: Arc<dyn NightlyStore>,
    ) -> Self {
        Self {
            binary: installed_gcode,
            launch,
            store,
            slot: JobSlot::default(),
        }
    }

    /// Stop or caller drop ends admission. The pass retains its slot until its workers settle.
    pub async fn run(
        &self,
        run_id: &str,
        settings: NightlySettings,
        stop: watch::Receiver<bool>,
    ) -> JobOutcome<NightlyReport> {
        let Some(guard) = self.slot.try_begin() else {
            return JobOutcome::AlreadyRunning;
        };
        if *stop.borrow() || stop.has_changed().is_err() {
            return JobOutcome::Stopped;
        }
        let (caller, caller_lifetime) = watch::channel(());
        let pass = Arc::new(Pass {
            run_id: run_id.to_owned(),
            binary: self.binary.clone(),
            launch: Arc::clone(&self.launch),
            store: Arc::clone(&self.store),
            settings,
            runtime: Handle::current(),
            cancel: CancelSignal::new(),
            stop,
            caller: caller_lifetime,
        });
        // The caller owns the sender. The supervisor stays alive to cancel and join
        // the workers if the caller drops the future.
        let supervisor = tokio::spawn(async move {
            let _guard = guard;
            pass.run().await
        });
        let outcome = supervisor.await.unwrap_or(JobOutcome::Panicked);
        drop(caller);
        outcome
    }
}

async fn wait_for_stop(stop: &mut watch::Receiver<bool>, caller: &mut watch::Receiver<()>) {
    tokio::select! {
        _ = stop.wait_for(|stopped| *stopped) => {}
        _ = caller.changed() => {}
    }
}

enum ProjectOutcome {
    Completed,
    Failed,
    Skipped,
}

struct Pass {
    run_id: String,
    binary: PathBuf,
    launch: Arc<dyn MaintenanceLaunch>,
    store: Arc<dyn NightlyStore>,
    settings: NightlySettings,
    runtime: Handle,
    cancel: CancelSignal,
    stop: watch::Receiver<bool>,
    caller: watch::Receiver<()>,
}

impl Pass {
    async fn run(self: Arc<Self>) -> JobOutcome<NightlyReport> {
        let mut stop = self.stop.clone();
        let mut caller = self.caller.clone();
        if self.check_stop().is_err() {
            return JobOutcome::Stopped;
        }
        let store = Arc::clone(&self.store);
        let mut inventory = spawn_blocking(move || store.list_projects());
        let listed = tokio::select! {
            biased;
            () = wait_for_stop(&mut stop, &mut caller) => {
                // Inventory is synchronous. Keep the slot until the read has returned.
                let _ = inventory.await;
                return JobOutcome::Stopped;
            }
            listed = &mut inventory => listed,
        };
        let mut projects = match listed {
            Ok(Ok(projects)) => projects.into_iter(),
            Ok(Err(error)) => return JobOutcome::Failed(redact(&error.to_string())),
            Err(_) => return JobOutcome::Panicked,
        };
        let mut running = JoinSet::new();
        let mut report = NightlyReport::default();
        loop {
            while running.len() < self.settings.concurrency.max(1) && self.check_stop().is_ok() {
                let Some(project) = projects.next() else {
                    break;
                };
                let pass = Arc::clone(&self);
                running.spawn_blocking(move || pass.repair(project));
            }
            tokio::select! {
                biased;
                () = wait_for_stop(&mut stop, &mut caller) => {
                    self.cancel.cancel();
                    while running.join_next().await.is_some() {}
                    return JobOutcome::Stopped;
                }
                outcome = running.join_next() => match outcome {
                    Some(Ok(ProjectOutcome::Completed)) => report.completed += 1,
                    Some(Ok(ProjectOutcome::Skipped)) => report.skipped += 1,
                    Some(Ok(ProjectOutcome::Failed) | Err(_)) => report.failed += 1,
                    None => return JobOutcome::Completed(report),
                },
            }
        }
    }

    fn repair(&self, project: IndexedProject) -> ProjectOutcome {
        match self.repair_inner(&project) {
            Ok(Some(())) => ProjectOutcome::Completed,
            Ok(None) => ProjectOutcome::Skipped,
            Err(error) => {
                log::warn!(
                    "Nightly repair {} for {}: {}",
                    self.run_id,
                    project.id,
                    redact(&error)
                );
                ProjectOutcome::Failed
            }
        }
    }

    fn repair_inner(&self, project: &IndexedProject) -> Result<Option<()>, String> {
        let Some(root) = &project.root else {
            return Ok(None);
        };
        self.check_stop()?;
        if code_index_id_for_root(root) == project.id {
            return Ok(None);
        }
        let (exists, deleted) = self
            .store
            .registry_state(&project.id)
            .map_err(|error| error.to_string())?;
        let Eligibility::Active(root) =
            resolve_indexed_project(&project.id, Some(root), exists, deleted)
        else {
            return Ok(None);
        };
        self.check_stop()?;
        let lease = self.launch.open(&project.id, self.settings.timeout)?;
        let result = self.repair_with_lease(&project.id, &root, lease.env());
        if let Err(error) = lease.release() {
            log::warn!(
                "Nightly repair {} grant for {}: {}",
                self.run_id,
                project.id,
                redact(&error)
            );
        }
        let (receipt, unconfirmed) = result?;
        self.store
            .record_receipt(&receipt)
            .map_err(|error| format!("could not record the receipt: {error}"))?;
        if unconfirmed {
            return Err(UNCONFIRMED_CHILD.to_owned());
        }
        Ok(Some(()))
    }

    fn repair_with_lease(
        &self,
        project_id: &str,
        root: &Path,
        environment: &ProviderEnvironment,
    ) -> Result<(NightlyReconcileReceipt, bool), String> {
        self.check_stop()?;
        let mut environment = environment.clone();
        self.store.add_child_authority(&mut environment);
        let admit = || self.check_stop();
        let mut gcode = ScopedGcode::new(
            &self.runtime,
            &self.binary,
            root,
            &environment,
            self.settings.timeout,
            self.settings.report_limit_bytes,
            &self.cancel,
        )
        .with_admission(&admit);
        let started = Instant::now();
        let repair = gcode.repair();
        self.store.record_repair(
            &self.run_id,
            project_id,
            root,
            started.elapsed(),
            repair.as_ref().copied(),
        );
        repair.map_err(|error| error.to_string())?;
        let receipt = reconcile_project_with_gateway(
            &mut gcode,
            &self.run_id,
            project_id,
            self.settings.apply,
            &self.settings.receipt_dir,
            &mut || self.check_stop(),
        );
        Ok((receipt, gcode.cleanup_unconfirmed()))
    }

    fn check_stop(&self) -> Result<(), String> {
        if self.cancel.is_cancelled()
            || *self.stop.borrow()
            || self.stop.has_changed().is_err()
            || self.caller.has_changed().is_err()
        {
            Err("nightly repair stopped".to_owned())
        } else {
            self.store.check_admitted()
        }
    }
}

#[cfg(all(test, unix))]
mod pass_tests;

#[cfg(all(test, unix))]
mod tests {
    use std::ffi::OsString;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use gobby_core::child::ProviderEnvironment;

    use super::super::sync::FailureKind;
    use super::command::repair_project;
    use super::*;

    pub(super) async fn wait_for_fixture<T>(mut observe: impl FnMut() -> Option<T>) -> T {
        let mut poll = tokio::time::interval(Duration::from_millis(10));
        loop {
            poll.tick().await;
            if let Some(value) = observe() {
                return value;
            }
        }
    }

    pub(super) fn fake_gcode(root: &Path, body: &str) -> std::path::PathBuf {
        let binary = root.join("gcode");
        fs::write(&binary, body).expect("fake gcode");
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).expect("executable");
        binary
    }

    #[tokio::test]
    async fn nightly_repair_passes_the_project_and_scoped_environment_to_gcode() {
        let temp = tempfile::tempdir().expect("temporary fixture");
        let root = temp.path().join("project root");
        fs::create_dir(&root).expect("project root");
        let record = temp.path().join("record");
        let binary = fake_gcode(
            temp.path(),
            "#!/bin/sh\nprintf '%s\\n' \"$@\" \"$NIGHTLY_TEST_SCOPE\" > \"$NIGHTLY_TEST_RECORD\"\nprintf '%s\\n' '{}'\n",
        );
        let environment = ProviderEnvironment::from([
            (
                OsString::from("NIGHTLY_TEST_RECORD"),
                record.clone().into_os_string(),
            ),
            (
                OsString::from("NIGHTLY_TEST_SCOPE"),
                OsString::from("fixture-project"),
            ),
        ]);

        let result = repair_project(
            &binary,
            &root,
            &environment,
            Duration::from_secs(5),
            CancelSignal::new(),
        )
        .await;

        assert!(
            result.is_ok(),
            "the scoped repair should complete: {result:?}"
        );
        assert_eq!(
            fs::read_to_string(record).expect("recorded argv"),
            format!(
                "repair\n--project\n{}\n--format\njson\nfixture-project\n",
                root.display()
            ),
        );
    }

    #[tokio::test]
    async fn nightly_repair_reports_nonzero_exit() {
        let fixture = tempfile::tempdir().expect("temporary fixture");
        let binary = fake_gcode(
            fixture.path(),
            "#!/bin/sh\nprintf '%s\\n' 'repair fixture failed' >&2\nexit 7\n",
        );

        let error = repair_project(
            &binary,
            fixture.path(),
            &ProviderEnvironment::new(),
            Duration::from_secs(5),
            CancelSignal::new(),
        )
        .await
        .expect_err("nonzero exit fails repair");

        assert_eq!(error.kind, FailureKind::Command);
        assert!(error.detail.contains("repair fixture failed"));
    }

    #[tokio::test]
    async fn nightly_repair_enforces_the_project_timeout() {
        let fixture = tempfile::tempdir().expect("temporary fixture");
        let binary = fake_gcode(fixture.path(), "#!/bin/sh\nexec /bin/sleep 30\n");

        let error = repair_project(
            &binary,
            fixture.path(),
            &ProviderEnvironment::new(),
            Duration::from_millis(100),
            CancelSignal::new(),
        )
        .await
        .expect_err("timeout fails repair");

        assert_eq!(error.kind, FailureKind::Timeout);
    }

    #[tokio::test]
    async fn nightly_repair_stops_and_reaps_a_running_child() {
        let fixture = tempfile::tempdir().expect("temporary fixture");
        let record = fixture.path().join("pid");
        let binary = fake_gcode(
            fixture.path(),
            "#!/bin/sh\nprintf '%s\\n' \"$$\" > \"$NIGHTLY_TEST_RECORD\"\nexec /bin/sleep 30\n",
        );
        let environment = ProviderEnvironment::from([(
            OsString::from("NIGHTLY_TEST_RECORD"),
            record.clone().into_os_string(),
        )]);
        let cancel = CancelSignal::new();
        let repair = repair_project(
            &binary,
            fixture.path(),
            &environment,
            Duration::from_secs(10),
            cancel.clone(),
        );
        tokio::pin!(repair);

        let pid = tokio::select! {
            result = &mut repair => panic!("repair finished before child startup: {result:?}"),
            pid = tokio::time::timeout(Duration::from_secs(5), wait_for_fixture(|| {
                fs::read_to_string(&record).ok()?.trim().parse::<u32>().ok()
            })) => pid.expect("child records its PID"),
        };
        cancel.cancel();
        let error = tokio::time::timeout(Duration::from_secs(5), repair)
            .await
            .expect("cancel settles repair before its deadline")
            .expect_err("cancelled child fails repair");

        assert!(error.detail.contains("stopped"));
        assert!(
            !std::process::Command::new("/bin/kill")
                .args(["-0", &pid.to_string()])
                .output()
                .expect("check child PID")
                .status
                .success(),
            "repair returned before child {pid} was reaped"
        );
    }
}
