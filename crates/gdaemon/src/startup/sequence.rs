//! What a hub or standalone start runs before its doors bind, in either start form.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use crate::family_start::{self, Disposition, PrepareInputs, ProcessFamilies, disposition};
use crate::lifecycle::worker_handshake::RunnerMode;
use crate::startup::StartForm;
use crate::startup::hub::{HubOutcome, HubRefusal, PgHubConnector, run_hub_step};
use crate::startup::progress::StartupProgress;
use crate::startup::readiness::{ReadinessConfigReader, ReadinessProbes};

/// The routed target of the start's records.
const TARGET: &str = "gobby.daemon";

/// The no-worker form's hub step.
pub trait HubStep {
    fn run(
        &self,
        progress: &StartupProgress,
    ) -> impl Future<Output = HubOutcome<(), HubRefusal>> + Send;
}

/// The production hub step on the bootstrap's database.
pub struct PgHubStep {
    pub connector: Arc<PgHubConnector>,
    pub home: PathBuf,
    pub bootstrap_path: PathBuf,
    /// The role the identity writes run as.
    pub runtime_role: &'static str,
}

impl PgHubStep {
    /// The daemon's runtime role.
    pub const RUNTIME_ROLE: &'static str = "gobby_daemon_runtime";
}

impl HubStep for PgHubStep {
    fn run(
        &self,
        progress: &StartupProgress,
    ) -> impl Future<Output = HubOutcome<(), HubRefusal>> + Send {
        run_hub_step(
            Arc::clone(&self.connector),
            &self.home,
            &self.bootstrap_path,
            self.runtime_role,
            progress,
        )
    }
}

/// The no-worker form's content phase.
pub trait ContentPhase {
    fn run(&self) -> impl Future<Output = anyhow::Result<()>> + Send;
}

/// One native content step.
pub type ContentStep =
    Box<dyn Fn() -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>> + Send + Sync>;

/// The native content steps, in the order they run. Production has none yet.
pub struct NativeContentSteps(pub Vec<ContentStep>);

impl ContentPhase for NativeContentSteps {
    async fn run(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

/// Everything [`before_bind`] runs over. `bootstrap_path` has no default: the caller passes the
/// path it resolved.
pub struct BeforeBind<'a, H, R, P, K> {
    pub mode: RunnerMode,
    pub hub: &'a H,
    pub config: &'a R,
    pub probes: &'a P,
    pub content: &'a K,
    pub prepare: PrepareInputs,
    pub progress: &'a StartupProgress,
    pub bootstrap_path: PathBuf,
}

/// How the start continues once [`before_bind`] returns; an exit is its `Err`.
pub enum StartOutcome {
    Admitted(ProcessFamilies),
    /// A sticky refusal with its public reason.
    Refused(String),
}

/// Runs the start up to bind for `form`.
pub async fn before_bind<H, R, P, K>(
    form: StartForm,
    inputs: BeforeBind<'_, H, R, P, K>,
) -> anyhow::Result<StartOutcome>
where
    H: HubStep,
    R: ReadinessConfigReader,
    P: ReadinessProbes,
    K: ContentPhase,
{
    let _ = form;
    match family_start::prepare(inputs.prepare).await {
        Ok(families) => Ok(StartOutcome::Admitted(families)),
        Err(failure) => match disposition(&failure) {
            Disposition::Exit => anyhow::bail!(
                "family {} failed to start: {}",
                failure.family,
                failure.message
            ),
            Disposition::Refuse { reason } => {
                tracing::warn!(
                    target: TARGET,
                    "gdaemon serve: family {} refused the start: {}",
                    failure.family,
                    failure.message
                );
                Ok(StartOutcome::Refused(reason))
            }
        },
    }
}

#[cfg(test)]
mod tests;
