//! What a hub or standalone start runs before its doors bind, in either start form.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use gobby_core::family::StartupRecorder;
use gobby_core::write_fence::WriteFence;

use crate::family_start::{self, Disposition, PrepareInputs, ProcessFamilies, disposition};
use crate::lifecycle::worker_handshake::RunnerMode;
use crate::startup::StartForm;
use anyhow::Context;
use gobby_core::schema::SchemaRunner;

use crate::startup::hub::{
    HubOutcome, HubRefusal, PgHubConnector, VerifyRefusal, run_hub_step, verify_database_identity,
};
use crate::startup::progress::{StartupProgress, shared};
use crate::startup::readiness::{
    ReadinessConfigReader, ReadinessFailure, ReadinessProbes, run_readiness,
};

/// The routed target of the start's records.
const TARGET: &str = "gobby.daemon";

/// The sticky refusal of a Rust start that cannot publish its break-glass credential.
pub const BREAK_GLASS_UNAVAILABLE: &str = "break-glass credential unavailable";

/// The hub's steps before bind: the no-worker form's hub step, and the Rust-mode worker form's
/// read-only schema verify.
pub trait HubStep {
    fn run(
        &self,
        progress: &StartupProgress,
    ) -> impl Future<Output = HubOutcome<(), HubRefusal>> + Send;

    /// Proves the hub's schema identity is this binary's without changing it. A refusal leaves
    /// every predecessor untouched, because the startup gate runs only later, on the held lease.
    fn verify(&self) -> impl Future<Output = HubOutcome<(), HubRefusal>> + Send;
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

    async fn verify(&self) -> HubOutcome<(), HubRefusal> {
        let connector = Arc::clone(&self.connector);
        match tokio::task::spawn_blocking(move || verify_schema(&connector)).await {
            Ok(Ok(())) => HubOutcome::Ready(()),
            Ok(Err(error)) => match error.downcast::<VerifyRefusal>() {
                Ok(refusal) => HubOutcome::Refused(HubRefusal::Verify(refusal)),
                Err(error) => HubOutcome::Exit(error.context("schema verify failed")),
            },
            Err(error) => HubOutcome::Exit(anyhow::anyhow!("schema verify failed: {error}")),
        }
    }
}

/// The application name of the verify's own session, outside the startup gate's prefix.
const VERIFY_APPLICATION: &str = "gobby-gdaemon-verify";

/// Proves the hub's schema identity on one session of its own and changes nothing; an
/// uninitialised hub is a refusal like any other mismatch.
fn verify_schema(connector: &PgHubConnector) -> anyhow::Result<()> {
    let mut client = connector.connect()?;
    client.execute(
        "SELECT set_config('application_name', $1, false)",
        &[&VERIFY_APPLICATION],
    )?;
    let schema: Option<String> = client
        .query_one("SELECT current_schema()", &[])?
        .try_get(0)?;
    let schema = schema.context("PostgreSQL connection has no current schema")?;
    let mut runner = SchemaRunner::new(&mut client, &schema)?;
    verify_database_identity(&mut runner, false)?;
    Ok(())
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
        for step in &self.0 {
            step().await?;
        }
        Ok(())
    }
}

/// The body of an [`AfterAdmissionStep`]: it takes the fence its lifetime admitted with.
pub type AfterAdmissionFn =
    dyn Fn(WriteFence) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>> + Send + Sync;

/// The no-worker form's step after each admission. Its owner puts it in the families'
/// extensions. The lease's services run it once per admitted lifetime, after the families
/// activate, under the fence that lifetime admitted with. A worker-form start, a context with
/// no form and a lifetime with no fence run nothing. Every lifetime runs it again, so it must be
/// idempotent. Its error is logged and never ends the lifetime. The lease is not heartbeated
/// while it runs, so a slow step risks the lease.
#[derive(Clone)]
pub struct AfterAdmissionStep(pub Arc<AfterAdmissionFn>);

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
///
/// Under the Rust runner mode either form first publishes the break-glass credential under the
/// home; a start that cannot is a sticky refusal before anything else runs. Python mode writes
/// none, because its worker writes its own.
///
/// The worker form, only in Rust mode, runs the read-only schema verify, then reads the
/// configuration and runs readiness; a verify refusal is sticky and leaves every predecessor
/// connected. It then runs the family start hooks. The no-worker form runs the hub step, the configuration read and
/// readiness, the content phase and the family start hooks, then finishes the progress state. A
/// hub refusal ends it before anything else runs.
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
    let BeforeBind {
        mode,
        hub,
        config,
        probes,
        content,
        mut prepare,
        progress,
        bootstrap_path: _,
    } = inputs;
    if mode == RunnerMode::Rust {
        if let Err(error) = write_break_glass(prepare.home.clone()).await {
            tracing::warn!(
                target: TARGET,
                "gdaemon serve: could not create the break-glass credential: {error:#}"
            );
            return Ok(StartOutcome::Refused(BREAK_GLASS_UNAVAILABLE.to_owned()));
        }
        if let Err(error) = create_signing_key(prepare.home.clone()).await {
            tracing::warn!(
                target: TARGET,
                "gdaemon serve: could not create or check the capability signing key; agent tokens \
                 are refused unless it can be read: {error:#}"
            );
        }
    }
    match form {
        StartForm::Worker => {
            if mode == RunnerMode::Rust {
                match hub.verify().await {
                    HubOutcome::Ready(()) => {}
                    HubOutcome::Refused(refusal) => {
                        return Ok(StartOutcome::Refused(refusal.public_reason()));
                    }
                    HubOutcome::Exit(error) => return Err(error),
                }
                readiness(config, probes).await?;
            }
        }
        StartForm::NoWorker => {
            match hub.run(progress).await {
                HubOutcome::Ready(()) => {}
                HubOutcome::Refused(refusal) => {
                    return Ok(StartOutcome::Refused(refusal.public_reason()));
                }
                HubOutcome::Exit(error) => return Err(error),
            }
            readiness(config, probes).await?;
            content.run().await?;
        }
    }
    let recorder: Arc<dyn StartupRecorder> = shared().clone();
    prepare.startup = Some(recorder);
    prepare.extensions.insert(form);
    match family_start::prepare(prepare).await {
        Ok(families) => {
            if form == StartForm::NoWorker {
                progress.finish();
            }
            Ok(StartOutcome::Admitted(families))
        }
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

/// Publishes the break-glass credential under `home` off the runtime's threads; it fsyncs.
async fn write_break_glass(home: PathBuf) -> anyhow::Result<()> {
    tokio::task::spawn_blocking(move || gobby_core::break_glass::ensure_credential(&home))
        .await??;
    Ok(())
}

/// Creates the capability signing key when the home has none, and checks that it reads.
async fn create_signing_key(home: PathBuf) -> anyhow::Result<()> {
    tokio::task::spawn_blocking(move || {
        gobby_core::capability_signing_key::ensure_capability_signing_key(&home)
    })
    .await??;
    Ok(())
}

/// Reads the stored configuration and runs readiness on it; the error is a [`ReadinessFailure`]
/// holding the read's or readiness's own text.
async fn readiness(
    config: &impl ReadinessConfigReader,
    probes: &impl ReadinessProbes,
) -> anyhow::Result<()> {
    let stored = config
        .read()
        .await
        .map_err(|error| ReadinessFailure(error.to_string()))?;
    run_readiness(&stored, probes)
        .await
        .map_err(ReadinessFailure)?;
    Ok(())
}

#[cfg(test)]
mod tests;
