use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use chrono::Utc;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{
    Extensions, FamilyContext, FramePublisher, LeaseState, lifecycle::ActivationEntry,
};
use gobby_core::postgres_pool::Pool;
use gobby_cron::executor::{action_timeout, run_shell};
use gobby_cron::model::{ActionType, RunStatus};
use gobby_cron::output_files::OutputFiles;
use gobby_cron::runs::Runs;
use gobby_cron::scheduler::{ClaimedRun, RunOutcome, SchedulerConfig};
use serde_json::{Value, json};
use tokio::sync::watch;
use uuid::Uuid;

use super::binding::CronPool;
use super::{CronBinding, CronSettings};
use crate::lifecycle::backend::BackendSupervisor;
use crate::lifecycle::worker_handshake::RunnerMode;

#[cfg(all(test, unix))]
mod tests;

type HandlerFuture = Pin<Box<dyn Future<Output = RunOutcome> + Send>>;
type Handler =
    dyn Fn(ClaimedRun, Arc<CronSettings>, watch::Receiver<bool>) -> HandlerFuture + Send + Sync;

/// Install the registry in the family extensions before startup. Only an active
/// lifecycle owner row authorizes execution, even when a callback is registered.
#[derive(Default)]
pub struct NativeCronHandlers {
    handlers: HashMap<&'static str, Box<Handler>>,
}

impl NativeCronHandlers {
    pub fn register<F>(
        &mut self,
        name: &'static str,
        handler: impl Fn(ClaimedRun, Arc<CronSettings>, watch::Receiver<bool>) -> F
        + Send
        + Sync
        + 'static,
    ) -> Result<()>
    where
        F: Future<Output = RunOutcome> + Send + 'static,
    {
        ensure!(
            !name.is_empty() && !self.handlers.contains_key(name),
            "invalid or duplicate cron handler"
        );
        self.handlers.insert(
            name,
            Box::new(move |claim, settings, stop| Box::pin(handler(claim, settings, stop))),
        );
        Ok(())
    }

    pub(super) fn get(&self, name: &str) -> Option<&Handler> {
        self.handlers.get(name).map(Box::as_ref)
    }
}

pub(super) async fn run_handler(
    handler: &Handler,
    claim: ClaimedRun,
    settings: Arc<CronSettings>,
    mut lease_stop: watch::Receiver<bool>,
) -> RunOutcome {
    let budget = match action_timeout(
        claim.job.action_config.get("timeout_seconds"),
        settings.running_timeout,
    ) {
        Ok(budget) => budget,
        Err(error) => return RunOutcome::Failed(error.to_string()),
    };
    let (cancel, stop) = watch::channel(false);
    let work = handler(claim, settings, stop);
    tokio::pin!(work);
    let reason = tokio::select! {
        biased;
        _ = lease_stop.wait_for(|stopping| *stopping) => "cron lease stopped",
        () = tokio::time::sleep(budget) => "native cron handler timed out",
        outcome = &mut work => return outcome,
    };
    // Keep the scheduler's predecessor fence until the handler has reaped its children.
    cancel.send_replace(true);
    work.await;
    RunOutcome::Failed(reason.into())
}

fn selected<S: 'static>(activation: &[ActivationEntry<S>]) -> bool {
    activation
        .iter()
        .any(|entry| entry.family.name() == "cron" && entry.backend == RouteBackend::Native)
}

pub(crate) fn install_output_files<S: 'static>(
    extensions: &mut Extensions,
    home: &Path,
    activation: &[ActivationEntry<S>],
) {
    if selected(activation) {
        match OutputFiles::hold(home) {
            Ok(files) => extensions.insert(files),
            Err(error) => {
                tracing::warn!(target: "gobby.lifecycle", %error, "cron output root unavailable")
            }
        }
    }
}

pub(crate) fn bind_production<S: 'static>(
    supervisor: BackendSupervisor,
    ctx: &FamilyContext,
    activation: &[ActivationEntry<S>],
    machine: Option<&str>,
    authority: Option<watch::Receiver<LeaseState>>,
) -> BackendSupervisor {
    if !selected(activation) || supervisor.runner_mode() != RunnerMode::Rust {
        return supervisor;
    }
    let Some(machine) = machine.and_then(|id| Uuid::parse_str(id).ok()) else {
        ctx.degraded().mark("cron");
        ctx.degraded().mark("native_cron_invalid_machine");
        tracing::warn!(target: "gobby.lifecycle", "native cron unavailable: invalid machine UUID");
        return supervisor;
    };
    let Some(pool) = ctx.serve_pool() else {
        ctx.degraded().mark("cron");
        ctx.degraded().mark("native_cron_missing_pool");
        tracing::warn!(target: "gobby.lifecycle", "native cron unavailable: missing serve pool");
        return supervisor;
    };
    let (Some(files), Some(authority)) = (ctx.extension::<OutputFiles>(), authority) else {
        ctx.degraded().mark("cron");
        ctx.degraded().mark("native_cron_missing_services");
        tracing::warn!(target: "gobby.lifecycle", "native cron unavailable: missing lease or private output root");
        return supervisor;
    };
    let binding = compose(
        ctx,
        pool,
        files,
        supervisor.exchange_watch(),
        supervisor.native_cron_handlers(),
        authority,
    );
    supervisor.with_native_cron(machine, RouteBackend::Native, binding)
}

fn compose(
    ctx: &FamilyContext,
    pool: Arc<Pool>,
    files: Arc<OutputFiles>,
    exchange: watch::Receiver<Option<crate::lifecycle::worker_exchange::ExchangeClient>>,
    native_names: Vec<&'static str>,
    authority: watch::Receiver<LeaseState>,
) -> CronBinding {
    let config = ctx.clone();
    let shell_pool = Arc::clone(&pool);
    let shell_files = Arc::clone(&files);
    let publisher = ctx.publisher();
    let event_pool = Arc::clone(&pool);
    let workspace = native_names.contains(&"agent.workspaces");
    let binding = CronBinding::from_pool(
        CronPool::Serve(pool),
        move || capture(&config.config_epoch().active_values),
        move |claim, settings, stop| {
            let pool = Arc::clone(&shell_pool);
            let files = Arc::clone(&shell_files);
            async move {
                let result = shell(&pool, &files, claim, settings.running_timeout, stop).await;
                Some(result.unwrap_or_else(|error| RunOutcome::Failed(error.to_string())))
            }
        },
        move |id| {
            let pool = Arc::clone(&event_pool);
            let publisher = Arc::clone(&publisher);
            async move {
                if let Err(error) = publish(&pool, &*publisher, id).await {
                    tracing::warn!(target: "gobby.lifecycle", %id, %error, "cron event unavailable");
                }
            }
        },
    )
    .with_domain_worker(exchange)
    .with_authority(authority)
    .with_output_files((*files).clone())
    .with_native_handlers(native_names, ctx.extension());
    if workspace {
        binding.with_workspace_maintenance(ctx.home().join("agents_workspaces"))
    } else {
        binding
    }
}

fn capture(values: &serde_json::Map<String, Value>) -> Result<CronSettings> {
    let number = |key: &str, default: i64| -> Result<i64> {
        match values.get(key) {
            None => Ok(default),
            Some(value) => value.as_i64().with_context(|| format!("invalid {key}")),
        }
    };
    let timeout = number("cron.running_timeout_seconds", 1440)?;
    let grace = number("cron.stale_run_grace_seconds", 120)?;
    let interval = number("cron.check_interval_seconds", 60)?;
    let concurrency = number("cron.max_concurrent_jobs", 5)?;
    ensure!(
        timeout > 0 && grace >= 0 && interval > 0 && concurrency > 0,
        "invalid cron limits"
    );
    let defaults = SchedulerConfig::default();
    let scheduler = SchedulerConfig {
        enabled: values
            .get("cron.enabled")
            .map_or(Ok(defaults.enabled), |v| {
                v.as_bool().context("invalid cron.enabled")
            })?,
        max_concurrent_jobs: u32::try_from(concurrency)?,
        stale_run_timeout_seconds: timeout
            .checked_add(grace)
            .context("cron stale timeout overflow")?,
        backoff_delays: match values.get("cron.backoff_delays") {
            Some(value) => serde_json::from_value(value.clone())?,
            None => defaults.backoff_delays,
        },
    };
    Ok(CronSettings {
        scheduler,
        running_timeout: Duration::from_secs(u64::try_from(timeout)?),
        check_interval_seconds: u64::try_from(interval)?,
        cleanup_after_days: number("cron.cleanup_after_days", 30)?,
    })
}

async fn shell(
    pool: &Pool,
    files: &OutputFiles,
    claim: ClaimedRun,
    running_timeout: Duration,
    stop: watch::Receiver<bool>,
) -> Result<RunOutcome> {
    ensure!(
        claim.job.action_type == ActionType::Shell,
        "expected shell job"
    );
    let machine = Uuid::parse_str(&claim.run.machine_id)?;
    let project = Uuid::parse_str(&claim.job.project_id)?;
    let db = pool.get().await?;
    let row = db
        .query_opt(
            "SELECT root_path FROM project_checkouts WHERE machine_id = $1 AND project_id = $2",
            &[&machine, &project],
        )
        .await?
        .context("cron project checkout unavailable")?;
    let root: String = row.try_get(0)?;
    drop(db);
    ensure!(
        Path::new(&root).is_absolute(),
        "cron project checkout is not absolute"
    );
    let mut config = claim.job.action_config;
    config.insert("cwd".into(), Value::String(root));
    if config.get("timeout_seconds").is_some_and(Value::is_null) {
        config.insert("timeout_seconds".into(), json!(running_timeout.as_secs()));
    }
    let run = Uuid::parse_str(&claim.run.id)?;
    Ok(RunOutcome::Shell(
        run_shell(&Value::Object(config), files, run, stop).await?,
    ))
}

async fn publish(pool: &Pool, publisher: &dyn FramePublisher, id: Uuid) -> Result<()> {
    let db = pool.get().await?;
    let row = db.query_one(
        "SELECT j.project_id, j.name FROM cron_jobs j JOIN cron_runs r ON r.cron_job_id = j.id WHERE r.id = $1",
        &[&id],
    ).await?;
    let project: Uuid = row.try_get(0)?;
    let name: String = row.try_get(1)?;
    let run = Runs::get(&db, project, id)
        .await?
        .context("committed cron run missing")?;
    drop(db);
    let event = match run.status {
        RunStatus::Completed => "run_completed",
        RunStatus::Failed => "run_failed",
        RunStatus::Skipped => "run_skipped",
        RunStatus::Dispatched => "run_dispatched",
        _ => "run_unknown",
    };
    let message = json!({
        "type": "cron_event", "event": event, "timestamp": Utc::now().to_rfc3339(),
        "job_id": run.cron_job_id, "run_id": run.id, "job_name": name, "status": run.status, "run": run,
    });
    publisher
        .publish_frames(&message, vec![message.to_string()])
        .map_err(|_| anyhow::anyhow!("cron event refused"))
}
