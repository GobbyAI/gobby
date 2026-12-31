//! The `SandboxReaping` recovery slot: what an earlier daemon left behind. Ports
//! `_reap_orphaned_srt_runners_on_startup` and the start of the background sweep in
//! `src/gobby/runner_lifecycle_agents.py`.

use std::sync::{Arc, OnceLock};
use std::time::SystemTime;

use gobby_agents::release::{SandboxRetention, record_sandbox_retention};
use gobby_core::family::FamilyContext;
use gobby_core::family::lifecycle::HookError;
use gobby_core::postgres_pool::FenceCapture;
use gobby_core::recovery_step::{
    NativeRecoveryStep, RecoveryRefused, RecoveryRegistry, RecoverySlot, StepInput, StepOutput,
    StepTiming,
};
use gobby_core::route_family::BoxFut;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use uuid::Uuid;

use super::RunCleanup;
use crate::hook_session_end::ReapedSessionEndSandbox;
use crate::nodes::agents::sandbox::reaper::{SandboxReap, StaleRoots};

/// The family whose activation the slot's owner row follows.
pub(crate) const FAMILY: &str = "agents";

impl RunCleanup {
    /// Lists the leftover roots and reaps them run by run.
    pub(crate) async fn sweep_leftovers(&self) {
        let (sandbox, boot) = (self.sandbox.clone(), self.boot);
        // Listing moves an earlier daemon's spare aside, so it needs the fence too.
        let listed = self
            .unless_active(None, move || sandbox.stale_roots(boot, SystemTime::now()))
            .await;
        match listed {
            Ok(Some(stale)) => self.reap_leftovers(stale).await,
            Ok(None) | Err(_) => tracing::warn!("the leftover sandbox roots could not be listed"),
        }
    }

    /// Reaps the listed roots of every run that is not active. Each run's status is read right
    /// before its removal, under the deployment fence.
    pub(crate) async fn reap_leftovers(&self, stale: StaleRoots) {
        let mut total = SandboxReap {
            skipped_roots: stale.skipped_roots,
            first_skipped_path: stale.first_skipped_path,
            ..SandboxReap::default()
        };
        for (name, roots) in stale.by_name {
            let run_id = Uuid::parse_str(&name).ok();
            let (sandbox, listed) = (self.sandbox.clone(), roots.clone());
            let reaped = self
                .unless_active(run_id, move || {
                    let reap = sandbox.reap_stale(&name, &listed);
                    let kept = sandbox.retention(reap.clone());
                    (reap, kept)
                })
                .await;
            match reaped {
                Ok(Some((reap, kept))) => {
                    add(&mut total, reap);
                    if let Some(run_id) = run_id {
                        self.record(run_id, kept).await;
                    }
                }
                Ok(None) => {}
                Err(_) => add(
                    &mut total,
                    SandboxReap {
                        skipped_roots: roots.len(),
                        first_skipped_path: roots.into_iter().next(),
                        ..SandboxReap::default()
                    },
                ),
            }
        }
        let sandbox = self.sandbox.clone();
        match self
            .unless_active(None, move || sandbox.reap_expired(SystemTime::now()))
            .await
        {
            Ok(expired) => add(&mut total, expired.unwrap_or_default()),
            Err(_) => tracing::warn!("the sandbox roots past their grace could not be reaped"),
        }
        report(&total);
    }

    /// Runs `work` on a blocking thread unless `run_id` is an active run. The transaction that
    /// reads the status stays open until `work` has ended: it holds the deployment fence, so no
    /// successor takes over meanwhile, and the run's row, so the run cannot resume. Its own task
    /// owns it, so a cancelled caller ends neither.
    async fn unless_active<T: Send + 'static>(
        &self,
        run_id: Option<Uuid>,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> anyhow::Result<Option<T>> {
        let pool = Arc::clone(&self.pool);
        tokio::spawn(FenceCapture::carry(async move {
            pool.fenced_transaction(None, async |tx| {
                if let Some(run_id) = run_id {
                    let run = tx
                        .query_opt(
                            "SELECT status IN ('queued', 'pending', 'running')
                             FROM agent_runs WHERE id = $1 FOR NO KEY UPDATE",
                            &[&run_id],
                        )
                        .await?;
                    if let Some(run) = run
                        && run.try_get::<_, bool>(0)?
                    {
                        return Ok(None);
                    }
                }
                anyhow::Ok(Some(tokio::task::spawn_blocking(work).await?))
            })
            .await
        }))
        .await?
    }

    /// Records what the reap kept on the run. The roots are already gone, so a failure is only
    /// logged.
    async fn record(&self, run_id: Uuid, kept: ReapedSessionEndSandbox) {
        if kept.retained == SandboxRetention::default() {
            return;
        }
        let recorded = self
            .pool
            .fenced_transaction(None, async |tx| {
                record_sandbox_retention(tx, run_id, &kept.retained, kept.violations).await
            })
            .await;
        if recorded.is_err() {
            tracing::warn!(%run_id, "the run's kept sandbox diagnostics were not recorded");
        }
    }
}

fn add(total: &mut SandboxReap, reap: SandboxReap) {
    total.removed_roots += reap.removed_roots;
    total.removed_bytes += reap.removed_bytes;
    total.retained_roots += reap.retained_roots;
    total.skipped_roots += reap.skipped_roots;
    if total.first_skipped_path.is_none() {
        total.first_skipped_path = reap.first_skipped_path;
    }
}

/// One line for the whole sweep, and one more for what it had to skip.
fn report(total: &SandboxReap) {
    if total.removed_roots + total.retained_roots + total.skipped_roots > 0 {
        tracing::info!(
            removed = total.removed_roots,
            bytes = total.removed_bytes,
            retained = total.retained_roots,
            skipped = total.skipped_roots,
            "swept the leftover sandbox roots"
        );
    }
    if let Some(path) = &total.first_skipped_path {
        tracing::warn!(first = %path.display(), "leftover sandbox roots were skipped");
    }
}

/// The slot's work, once per daemon process: the orphaned runners, then the sweep in the
/// background.
pub(crate) struct SandboxReaping {
    cleanup: Arc<RunCleanup>,
    machine_id: Uuid,
    sweep: OnceLock<Mutex<Option<JoinHandle<()>>>>,
}

impl SandboxReaping {
    pub(crate) fn new(cleanup: Arc<RunCleanup>, machine_id: Uuid) -> Self {
        Self {
            cleanup,
            machine_id,
            sweep: OnceLock::new(),
        }
    }

    /// Returns once the runners are reaped; the sweep goes on.
    pub(crate) async fn run(&self) {
        self.cleanup.reap_orphans(self.machine_id).await;
        self.sweep.get_or_init(|| {
            let cleanup = Arc::clone(&self.cleanup);
            Mutex::new(Some(tokio::spawn(FenceCapture::carry_apart(async move {
                cleanup.sweep_leftovers().await;
            }))))
        });
    }

    /// Waits until the background sweep has ended.
    #[cfg(test)]
    pub(crate) async fn swept(&self) {
        let Some(sweep) = self.sweep.get() else {
            return;
        };
        let mut sweep = sweep.lock().await;
        if let Some(running) = sweep.as_mut() {
            let _ = running.await;
        }
        *sweep = None;
    }
}

struct Step(Arc<SandboxReaping>);

impl NativeRecoveryStep for Step {
    /// Never fails: what could not be reaped is logged and the start goes on, as in Python.
    fn run<'a>(
        &'a self,
        _ctx: &'a FamilyContext,
        _input: StepInput<'a>,
    ) -> BoxFut<'a, Result<StepOutput, HookError>> {
        Box::pin(async move {
            self.0.run().await;
            Ok(StepOutput::Done)
        })
    }
}

/// Registers the slot's native step. It runs only while the owner row's cut is active.
pub(crate) fn register(
    registry: &RecoveryRegistry,
    reaping: Arc<SandboxReaping>,
) -> Result<(), RecoveryRefused> {
    registry.register(
        FAMILY,
        RecoverySlot::SandboxReaping,
        StepTiming::OncePerProcess,
        Arc::new(Step(reaping)),
    )
}
