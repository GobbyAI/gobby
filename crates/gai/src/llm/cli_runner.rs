//! One-shot CLI generation through the shared child launcher.

use std::ffi::OsString;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gobby_core::child::{
    self, CancelSignal, Capture, ChildSpec, LeaderExit, ProviderEnvironment, RunOutcome, RunSpec,
};
use gobby_runtime::pystr::{format_g, lower, strip};
use tokio::sync::watch;

use super::adapters::claude::retry::{AttemptFailure, retry};
use super::adapters::codex::{Endpoint, KEY_VARIABLE};
use super::adapters::{self, Invocation};
use super::generation::{
    GenerationError, TextGenerationRequest, TextResult, budget, cancellation_error,
    cancellation_requested,
};
use crate::AiState;

const TERMINATION_GRACE: Duration = Duration::from_secs(2);
const REAP_GRACE: Duration = Duration::from_secs(2);
pub(super) const CLEANUP_BUDGET: Duration = TERMINATION_GRACE.saturating_add(REAP_GRACE);
const JSON_INSTRUCTION: &str = "Respond with a single valid JSON object. Do not include markdown.";

/// Tracks whether preparation made it to the launch boundary before the model cutoff.
pub(super) struct LaunchWindow {
    cutoff: tokio::time::Instant,
    started: AtomicBool,
}

impl LaunchWindow {
    pub(super) fn new(cutoff: tokio::time::Instant) -> Self {
        Self {
            cutoff,
            started: AtomicBool::new(false),
        }
    }

    pub(super) fn started(&self) -> bool {
        self.started.load(Ordering::Relaxed)
    }

    fn start(&self) -> bool {
        if tokio::time::Instant::now() >= self.cutoff {
            return false;
        }
        self.started.store(true, Ordering::Relaxed);
        true
    }
}

pub(super) fn json_request(request: &TextGenerationRequest) -> TextGenerationRequest {
    let system_prompt = match request.system_prompt.as_deref() {
        Some(system) if !system.is_empty() => format!("{system}\n\n{JSON_INSTRUCTION}"),
        _ => JSON_INSTRUCTION.to_owned(),
    };
    TextGenerationRequest {
        system_prompt: Some(system_prompt),
        ..request.clone()
    }
}

pub(super) fn json_text(text: String) -> String {
    let trimmed = text.trim();
    if trimmed.starts_with("```")
        && let Some((_, rest)) = trimmed.split_once('\n')
    {
        let body = match rest.rsplit_once('\n') {
            Some((body, closing)) if closing.trim() == "```" => body,
            _ => rest,
        }
        .trim();
        // Only objects may use a fence. Bare non-objects keep their typed outcome.
        if body.starts_with('{') {
            return body.to_owned();
        }
    }
    if trimmed.len() == text.len() {
        text
    } else {
        trimmed.to_owned()
    }
}

pub(super) async fn generate(
    state: &AiState,
    provider: &str,
    request: &TextGenerationRequest,
    selection: (Option<&str>, Option<&str>),
    (timeout_seconds, window): (f64, Option<&LaunchWindow>),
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
    let limit = window.map_or(limit, |window| limit.min(window.cutoff.into_std()));
    if provider == "claude" {
        return retry(
            || async {
                if *signal.borrow() {
                    return Err(cancellation_error().into());
                }
                if Instant::now() >= limit {
                    return Err(GenerationError::Failed(format!(
                        "{provider} CLI timed out after {}s",
                        format_g(timeout_seconds)
                    ))
                    .into());
                }
                generate_once(
                    state,
                    provider,
                    request,
                    selection,
                    (timeout_seconds, limit, window),
                    signal.clone(),
                    (None, workspace),
                )
                .await
            },
            |index| {
                let signal = signal.clone();
                async move {
                    let delay = Duration::from_secs_f64(
                        if index == 0 { 2.0 } else { 4.0 } + state.host().jitter(0.0, 1.0),
                    );
                    tokio::select! {
                        _ = cancellation_requested(signal) => {},
                        _ = tokio::time::sleep(delay.min(limit.saturating_duration_since(Instant::now()))) => {},
                    }
                }
            },
        )
        .await
        .map_err(AttemptFailure::into_error);
    }
    generate_once(
        state,
        provider,
        request,
        selection,
        (timeout_seconds, limit, window),
        signal,
        (endpoint, workspace),
    )
    .await
    .map_err(AttemptFailure::into_error)
}

pub(super) async fn generate_once(
    state: &AiState,
    provider: &str,
    request: &TextGenerationRequest,
    selection: (Option<&str>, Option<&str>),
    (timeout_seconds, limit, window): (f64, Instant, Option<&LaunchWindow>),
    signal: watch::Receiver<bool>,
    (endpoint, make_workspace): (
        Option<Endpoint>,
        impl FnOnce() -> Result<tempfile::TempDir, GenerationError> + Send + 'static,
    ),
) -> Result<TextResult, AttemptFailure> {
    let prepared_images = if provider == "codex"
        && let Some(images) = request.images.as_deref()
    {
        unless_cancelled(super::images::prepare_image_inputs(images), signal.clone()).await??
    } else {
        Vec::new()
    };
    let file_prompt = (provider == "grok").then(|| adapters::compose_prompt(request, true));
    // On a cancel the detached task keeps the workspace it made and removes it as it ends.
    let making = tokio::task::spawn_blocking(move || {
        let cwd = make_workspace()?;
        if let Some(prompt) = file_prompt {
            adapters::grok::write_prompt(cwd.path(), &prompt)?;
        }
        let paths = adapters::codex_images::materialize(&prepared_images, cwd.path())?;
        Ok::<_, GenerationError>((cwd, paths))
    });
    let (cwd, image_paths) = unless_cancelled(making, signal.clone())
        .await?
        .map_err(|_| GenerationError::Failed("Could not create generation workspace".into()))??;
    let result: Result<TextResult, AttemptFailure> = async {
        let Invocation {
            args,
            stdin,
            stage,
            output,
        } = adapters::prepare(
            provider,
            request,
            selection,
            cwd.path(),
            timeout_seconds,
            endpoint
                .as_ref()
                .map(|endpoint| endpoint.overrides.as_slice()),
            &image_paths,
        )?;
        // The endpoint key reaches only this child's environment, never its arguments.
        let extra = endpoint
            .as_ref()
            .map(|endpoint| {
                ProviderEnvironment::from([(KEY_VARIABLE.into(), endpoint.key.clone().into())])
            })
            .unwrap_or_default();
        let prepared = unless_cancelled(
            prepare_child(state, provider, cwd.path(), args, extra),
            signal.clone(),
        )
        .await??
        .stop(child::StopLadder::graceful(TERMINATION_GRACE, REAP_GRACE));
        let spec = RunSpec {
            child: prepared,
            stdin,
            stdout: Capture::Uncapped,
            stderr: Capture::Uncapped,
            leader_exit: LeaderExit::AwaitEof,
        };
        // Preparation may complete in the same poll that reaches the cutoff.
        if *signal.borrow() || window.is_some_and(|window| !window.start()) {
            return Err(cancellation_error().into());
        }
        let cancel = CancelSignal::new();
        let run_cancel = cancel.clone();
        let call = async move {
            match stage {
                Some(stage) => Ok(child::run_staged(spec, stage, limit, run_cancel).await),
                None if matches!(provider, "agy" | "droid") => {
                    child::run_with_checked_stdin(spec, limit, run_cancel).await
                }
                None => Ok(child::run(spec, limit, run_cancel).await),
            }
        };
        tokio::pin!(call);
        let outcome = tokio::select! {
            outcome = &mut call => outcome,
            _ = cancellation_requested(signal.clone()) => {
                cancel.cancel();
                let _ = call.await;
                return Err(cancellation_error().into());
            }
        };
        let outcome = outcome.map_err(|kind| {
            GenerationError::Failed(format!("Could not deliver the CLI prompt ({kind:?})"))
        })?;
        match outcome {
            RunOutcome::Exited {
                code: 0, capture, ..
            } => {
                if capture.io.is_some() {
                    return Err(GenerationError::Failed(
                        "CLI generation output could not be read".into(),
                    )
                    .into());
                }
                let finish = tokio::task::spawn_blocking(move || output.finish(&capture.stdout));
                unless_cancelled(finish, signal.clone())
                    .await?
                    .map_err(|_| {
                        GenerationError::Failed("Could not read generation result".into())
                    })?
                    .map_err(Into::into)
            }
            RunOutcome::Exited { code, capture, .. } => {
                // Python's adapter names (_text_generation_adapters.py:351, :399, :501, :701);
                // Claude does not share that runner and keeps its own text.
                let label = match provider {
                    "codex" => Some("Codex CLI"),
                    "grok" => Some("Grok CLI"),
                    "agy" => Some("Antigravity CLI"),
                    "droid" => Some("Droid exec"),
                    _ => None,
                };
                // The child's own output stays internal: it can carry any credential the child
                // holds, so the caller sees the label, the exit code and, for Droid, the hint.
                let text = match label {
                    Some(label) => {
                        if provider == "droid"
                            && droid_auth_hint_due(
                                &child_output(&capture.stderr, &capture.stdout),
                                std::env::var_os("FACTORY_API_KEY").as_deref(),
                            )
                        {
                            format!("{label} failed with exit code {code}. {DROID_AUTH_HINT}")
                        } else {
                            format!("{label} failed with exit code {code}")
                        }
                    }
                    None => format!("{provider} CLI failed with exit code {code}"),
                };
                let mut failure = AttemptFailure::from(GenerationError::Failed(text));
                if provider == "claude" {
                    failure = failure
                        .classify_text(&capture.stderr)
                        .classify_text(&capture.stdout);
                }
                Err(failure)
            }
            RunOutcome::Signaled { signal, .. } => Err(GenerationError::Failed(format!(
                "{provider} CLI terminated by signal {signal}"
            ))
            .into()),
            RunOutcome::TimedOut { .. } => Err(GenerationError::Failed(format!(
                "{provider} CLI timed out after {}s",
                format_g(timeout_seconds)
            ))
            .into()),
            RunOutcome::Cancelled { .. } => Err(cancellation_error().into()),
            RunOutcome::StageUnmet { .. } => Err(GenerationError::Failed(format!(
                "{provider} CLI input stage was not met"
            ))
            .into()),
            RunOutcome::SpawnFailed(_) => {
                Err(GenerationError::Failed(format!("Could not launch {provider} CLI")).into())
            }
        }
    }
    .await;
    // Keep filesystem removal off the async worker. The blocking task owns the directory even
    // when the caller drops the future. A daemon crash can leave this private directory behind.
    let removal = tokio::task::spawn_blocking(move || drop(cwd));
    if provider == "grok" {
        // Once a prompt file has been published, complete its cleanup before returning.
        let _ = removal.await;
    } else {
        let _ = unless_cancelled(removal, signal).await;
    }
    result
}

/// Awaits pre-launch or result work unless the total deadline's cancellation comes first. On
/// cancel the work's future is dropped: a blocking task is detached and keeps owning what it
/// moved in, such as the workspace `TempDir`, so it removes that itself when it finishes. A
/// cancel wins when both are ready, as a set cancel launches nothing.
async fn unless_cancelled<F: Future>(
    work: F,
    signal: watch::Receiver<bool>,
) -> Result<F::Output, GenerationError> {
    tokio::select! {
        biased;
        _ = cancellation_requested(signal) => Err(cancellation_error()),
        output = work => Ok(output),
    }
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

/// Python's `stderr.strip() or stdout.strip()`, each decoded with `errors="replace"`
/// (_text_generation_adapters.py:221-226, :696-701). Python publishes it in the exit message;
/// the port reads it only to choose the Droid hint, because a child can print any credential it
/// holds (docs/port/record.md, debt:AI-1B).
fn child_output(stderr: &[u8], stdout: &[u8]) -> String {
    let decoded = |bytes: &[u8]| strip(&String::from_utf8_lossy(bytes)).to_owned();
    let output = decoded(stderr);
    if output.is_empty() {
        decoded(stdout)
    } else {
        output
    }
}

/// `_DROID_AUTH_ERROR_HINT` (_text_generation_adapters.py:71-74).
const DROID_AUTH_HINT: &str = "Droid ran in an isolated temporary home; set FACTORY_API_KEY for \
                               headless auth without reusing your real Droid session state.";

/// Python's Droid exit (_text_generation_adapters.py:693-701): an auth-looking message gains
/// the isolated-home hint when the daemon's FACTORY_API_KEY is absent or empty.
#[cfg(test)]
fn droid_auth_hint(message: String, factory_key: Option<&std::ffi::OsStr>) -> String {
    if droid_auth_hint_due(&message, factory_key) {
        format!("{message} {DROID_AUTH_HINT}")
    } else {
        message
    }
}

/// Whether the Droid hint is due: the child's output looks like an auth failure and the
/// daemon's FACTORY_API_KEY is absent or empty.
fn droid_auth_hint_due(output: &str, factory_key: Option<&std::ffi::OsStr>) -> bool {
    /// `_is_droid_auth_error` markers (:623-640), in Python's order.
    const MARKERS: [&str; 11] = [
        "api key",
        "auth",
        "credential",
        "forbidden",
        "log in",
        "login",
        "sign in",
        "token",
        "unauthorized",
        "401",
        "403",
    ];
    if factory_key.is_some_and(|key| !key.is_empty()) {
        return false;
    }
    let normalized = lower(output).replace('-', " ");
    MARKERS.iter().any(|marker| normalized.contains(marker))
}

#[cfg(test)]
#[path = "cli_runner/tests.rs"]
mod tests;
