use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gobby_code::node::hub::{
    IndexLease, job_maintenance, job_reconcile,
    job_sync::{self, SyncHub},
};
use gobby_core::child::ProviderEnvironment;
use gobby_core::installed_set::{native_bin_dir, native_bin_name};
use gobby_core::postgres_pool::{FenceCapture, Pool};
use gobby_core::write_fence::{EPOCH_ENV, TOKEN_ENV, WriteFence};
use gobby_runtime::config::active_state;
use gobby_runtime::maintenance_grant::MaintenanceGrantIssuer;
use serde_json::{Map, Value};
use tokio::runtime::Handle;
use tokio::sync::watch;

use super::{
    DEFAULT_REPORT_LIMIT_BYTES, IndexedProject, JobOutcome, JobSlot, NightlyJob, NightlySettings,
    NightlyStore, StoreError,
};
use crate::family::active_flag;
use crate::jobs::maintenance_launch::ManagedMaintenanceLaunch;
use crate::jobs::maintenance_log::MaintenanceLog;
use crate::jobs::sync::ProjectionFailure;
use crate::jobs::sync_hub::{expand_root, store_error};

pub const HANDLER: &str = "code-index:nightly-repair";

#[derive(Debug, PartialEq, Eq)]
pub enum Summary {
    Completed(String),
    Skipped(&'static str),
}

pub struct NightlyCron {
    pool: Arc<Pool>,
    home: PathBuf,
    database_url: String,
    machine: String,
    slot: JobSlot,
}

impl NightlyCron {
    pub fn new(pool: Arc<Pool>, home: PathBuf, database_url: String, machine: String) -> Self {
        Self {
            pool,
            home,
            database_url,
            machine,
            slot: JobSlot::default(),
        }
    }

    pub async fn run(&self, run_id: &str, stop: watch::Receiver<bool>) -> Result<Summary, String> {
        let capture = FenceCapture::current_for(&self.pool)
            .ok_or("nightly repair requires a captured daemon lease")?;
        let fence = capture
            .write_fence_for(&self.pool)
            .map_err(|_| "nightly repair daemon lease is no longer current")?;
        let token = fence.token().to_owned();
        let Some(active) = active_state(&self.pool, &token)
            .await
            .map_err(|_| "nightly repair could not read published configuration")?
        else {
            return Ok(Summary::Skipped(
                "Code index nightly repair skipped: no published config",
            ));
        };
        let values = &active.document.active_values;
        if !active_flag(values, "code_index.enabled")? {
            return Ok(Summary::Skipped(
                "Code index nightly repair skipped: code index disabled",
            ));
        }
        let user_home = std::env::home_dir();
        let (settings, log_file) = settings(values, user_home.as_deref())?;
        let binary = native_bin_dir()
            .ok_or("nightly repair could not resolve the installed gcode")?
            .join(native_bin_name("gcode"));
        let machine = self
            .machine
            .parse()
            .map_err(|_| "nightly repair requires an installed machine id")?;
        let pool = Arc::clone(&self.pool);
        let local_stop = stop.clone();
        let lease = IndexLease::new(fence.clone(), move || {
            !*local_stop.borrow()
                && local_stop.has_changed().is_ok()
                && capture.with_current_binding(&pool, || ()).is_ok()
        });
        let issuer = MaintenanceGrantIssuer::new(
            Arc::clone(&self.pool),
            self.home.clone(),
            self.database_url.clone(),
            machine,
            token,
        );
        let job = NightlyJob {
            binary,
            launch: Arc::new(ManagedMaintenanceLaunch::new(
                Handle::current(),
                Arc::new(issuer),
            )),
            store: Arc::new(HubStore {
                hub: SyncHub::new(self.database_url.clone(), self.machine.clone())
                    .with_lease(lease.clone()),
                home: user_home,
                fence,
                lease,
                log: MaintenanceLog::new(log_file),
            }),
            slot: self.slot.clone(),
        };
        match job.run(run_id, settings, stop).await {
            JobOutcome::Completed(report) => Ok(Summary::Completed(format!(
                "Code index nightly repair completed: run_id={run_id} completed={} failed={} skipped={}",
                report.completed, report.failed, report.skipped
            ))),
            JobOutcome::AlreadyRunning => Ok(Summary::Skipped(
                "Code index nightly repair skipped: already running",
            )),
            JobOutcome::Failed(error) => Err(error),
            JobOutcome::Stopped => Err("nightly repair stopped".into()),
            JobOutcome::DeadlineExceeded(_) | JobOutcome::Panicked => {
                Err("nightly repair worker ended without a result".into())
            }
        }
    }
}

struct HubStore {
    hub: SyncHub,
    home: Option<PathBuf>,
    fence: WriteFence,
    lease: IndexLease,
    log: MaintenanceLog,
}

impl NightlyStore for HubStore {
    fn list_projects(&self) -> Result<Vec<IndexedProject>, StoreError> {
        self.hub
            .read(job_sync::list_projects)
            .map(|projects| {
                projects
                    .into_iter()
                    .map(|project| IndexedProject {
                        id: project.id,
                        root: project
                            .root_path
                            .map(|root| expand_root(&root, self.home.as_deref())),
                    })
                    .collect()
            })
            .map_err(store_error)
    }

    fn registry_state(&self, project_id: &str) -> Result<(bool, bool), StoreError> {
        self.hub
            .read(|conn, _| job_maintenance::registry_state(conn, project_id))
            .map_err(store_error)
    }

    fn record_receipt(
        &self,
        receipt: &job_reconcile::NightlyReconcileReceipt,
    ) -> Result<(), StoreError> {
        self.hub
            .with(|conn, machine| job_reconcile::record_receipt(conn, machine, receipt))
            .map_err(store_error)
    }

    fn check_admitted(&self) -> Result<(), String> {
        self.lease
            .check()
            .map_err(|_| "nightly repair stopped".into())
    }

    fn add_child_authority(&self, env: &mut ProviderEnvironment) {
        env.insert(TOKEN_ENV.into(), self.fence.token().into());
        env.insert(EPOCH_ENV.into(), self.fence.epoch().to_string().into());
    }

    fn record_repair(
        &self,
        run_id: &str,
        project_id: &str,
        root: &Path,
        duration: Duration,
        result: Result<(), &ProjectionFailure>,
    ) {
        if self.lease.check().is_err() {
            return;
        }
        if let Err(error) = self
            .log
            .record_nightly_repair(run_id, project_id, root, duration, result)
        {
            tracing::warn!("Nightly repair maintenance record could not be written: {error}");
        }
    }
}

fn settings(
    values: &Map<String, Value>,
    home: Option<&Path>,
) -> Result<(NightlySettings, PathBuf), String> {
    let invalid = |key: &str| format!("published code index setting {key} is invalid");
    let positive = |key: &str, default: u64| {
        values.get(key).map_or(Ok(default), |value| {
            value
                .as_u64()
                .filter(|number| *number > 0)
                .ok_or_else(|| invalid(key))
        })
    };
    let apply_key = "code_index.nightly_reconcile_apply";
    let apply = values.get(apply_key).map_or(Ok(false), |value| {
        value.as_bool().ok_or_else(|| invalid(apply_key))
    })?;
    let log_key = "code_index.maintenance_log_file";
    let log_file = values
        .get(log_key)
        .map_or(Ok("~/.gobby/logs/code-index-maintenance.log"), |value| {
            value.as_str().ok_or_else(|| invalid(log_key))
        })?;
    let log_file = expand_root(log_file, home);
    let receipt_dir = log_file
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .join("reconcile-receipts");
    let concurrency_key = "code_index.nightly_repair_concurrency";
    let concurrency =
        usize::try_from(positive(concurrency_key, 1)?).map_err(|_| invalid(concurrency_key))?;
    Ok((
        NightlySettings {
            timeout: Duration::from_secs(positive(
                "code_index.nightly_repair_timeout_seconds",
                8 * 60 * 60,
            )?),
            concurrency,
            apply,
            report_limit_bytes: DEFAULT_REPORT_LIMIT_BYTES,
            receipt_dir,
        },
        log_file,
    ))
}
