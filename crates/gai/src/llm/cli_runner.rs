//! One-shot CLI generation through the shared child launcher.

use std::ffi::OsString;
use std::path::Path;
use std::time::Instant;

use gobby_core::child::{
    self, CancelSignal, Capture, ChildSpec, LeaderExit, ProviderEnvironment, RunOutcome, RunSpec,
};
use gobby_runtime::pystr::format_g;
use tokio::sync::watch;

use super::adapters::codex::{Endpoint, KEY_VARIABLE};
use super::adapters::{self, Invocation};
use super::generation::{
    GenerationError, TextGenerationRequest, TextResult, budget, cancellation_error,
    cancellation_requested,
};
use crate::AiState;

pub(super) async fn generate(
    state: &AiState,
    provider: &str,
    request: &TextGenerationRequest,
    model: Option<&str>,
    timeout_seconds: f64,
    signal: watch::Receiver<bool>,
    endpoint: Option<Endpoint>,
) -> Result<TextResult, GenerationError> {
    let timeout_seconds = if provider == "droid" {
        600.0
    } else {
        timeout_seconds
    };
    let limit = budget(timeout_seconds)
        .and_then(|duration| Instant::now().checked_add(duration))
        .ok_or_else(|| GenerationError::Failed("Invalid CLI generation timeout".into()))?;
    let prepared_images = if provider == "codex"
        && let Some(images) = request.images.as_deref()
    {
        super::images::prepare_image_inputs(images).await?
    } else {
        Vec::new()
    };
    let (cwd, image_paths) = tokio::task::spawn_blocking(move || {
        let cwd = workspace()?;
        let paths = adapters::codex_images::materialize(&prepared_images, cwd.path())?;
        Ok::<_, GenerationError>((cwd, paths))
    })
    .await
    .map_err(|_| GenerationError::Failed("Could not create generation workspace".into()))??;
    let result: Result<TextResult, GenerationError> = async {
        let Invocation {
            args,
            stdin,
            stage,
            output,
        } = adapters::prepare(
            provider,
            request,
            model,
            cwd.path(),
            timeout_seconds,
            endpoint
                .as_ref()
                .map(|endpoint| endpoint.overrides.as_slice()),
            &image_paths,
        )?;
        // The endpoint key reaches only this child's environment, never its arguments.
        let extra = endpoint
            .map(|endpoint| ProviderEnvironment::from([(KEY_VARIABLE.into(), endpoint.key.into())]))
            .unwrap_or_default();
        let prepared = prepare_child(state, provider, cwd.path(), args, extra)
            .await?
            .stop(child::StopLadder::graceful(
                std::time::Duration::from_secs(2),
                std::time::Duration::from_secs(2),
            ));
        let spec = RunSpec {
            child: prepared,
            stdin,
            stdout: Capture::Uncapped,
            stderr: Capture::Uncapped,
            leader_exit: LeaderExit::AwaitEof,
        };
        let cancel = CancelSignal::new();
        let run_cancel = cancel.clone();
        let call = async move {
            match stage {
                Some(stage) => child::run_staged(spec, stage, limit, run_cancel).await,
                None => child::run(spec, limit, run_cancel).await,
            }
        };
        tokio::pin!(call);
        let outcome = tokio::select! {
            outcome = &mut call => outcome,
            _ = cancellation_requested(signal) => {
                cancel.cancel();
                let _ = call.await;
                return Err(cancellation_error());
            }
        };
        match outcome {
            RunOutcome::Exited {
                code: 0, capture, ..
            } => {
                if capture.io.is_some() {
                    return Err(GenerationError::Failed(
                        "CLI generation output could not be read".into(),
                    ));
                }
                tokio::task::spawn_blocking(move || output.finish(&capture.stdout))
                    .await
                    .map_err(|_| {
                        GenerationError::Failed("Could not read generation result".into())
                    })?
            }
            RunOutcome::Exited { code, .. } => Err(GenerationError::Failed(format!(
                "{provider} CLI failed with exit code {code}"
            ))),
            RunOutcome::Signaled { signal, .. } => Err(GenerationError::Failed(format!(
                "{provider} CLI terminated by signal {signal}"
            ))),
            RunOutcome::TimedOut { .. } => Err(GenerationError::Failed(format!(
                "{provider} CLI timed out after {}s",
                format_g(timeout_seconds)
            ))),
            RunOutcome::Cancelled { .. } => Err(cancellation_error()),
            RunOutcome::StageUnmet { .. } => Err(GenerationError::Failed(format!(
                "{provider} CLI input stage was not met"
            ))),
            RunOutcome::SpawnFailed(_) => Err(GenerationError::Failed(format!(
                "Could not launch {provider} CLI"
            ))),
        }
    }
    .await;
    // Removing the workspace tree is file work too. TempDir's drop already ignores removal
    // errors, and a join error (a panic or runtime shutdown) leaves only the tree behind, so the
    // generation result stands either way.
    let _ = tokio::task::spawn_blocking(move || drop(cwd)).await;
    result
}

/// The owner-only generation workspace. It runs on the blocking pool.
fn workspace() -> Result<tempfile::TempDir, GenerationError> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("gobby-textgen-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    builder.tempdir().map_err(|error| {
        GenerationError::Failed(format!("Could not create generation workspace: {error}"))
    })
}

/// Resolves the CLI, then runs the child preparation's file work (the Claude textgen directory,
/// the Droid home and its seed) on the blocking pool.
async fn prepare_child(
    state: &AiState,
    provider: &str,
    cwd: &Path,
    args: Vec<OsString>,
    extra: ProviderEnvironment,
) -> Result<ChildSpec<'static>, GenerationError> {
    let program = state.host().which(provider).ok_or_else(|| {
        GenerationError::Failed(format!("No {provider} CLI executable available"))
    })?;
    let owned_provider = provider.to_owned();
    let cwd = cwd.to_path_buf();
    tokio::task::spawn_blocking(move || prepare_real(&owned_provider, &program, &cwd, args, extra))
        .await
        .map_err(|_| GenerationError::Failed(format!("Could not prepare the {provider} CLI")))?
}

/// Every CLI launch passes through the provider-specific protective preparation policy.
fn prepare_real(
    provider: &str,
    program: &Path,
    cwd: &Path,
    args: Vec<OsString>,
    extra: ProviderEnvironment,
) -> Result<ChildSpec<'static>, GenerationError> {
    adapters::env::prepare(provider, program, cwd, args, extra)
}
