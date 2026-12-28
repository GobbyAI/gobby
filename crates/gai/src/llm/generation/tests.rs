use std::future::{Future, poll_fn};
use std::path::PathBuf;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

use gobby_core::route_family::BoxFut;
use gobby_runtime::config::ActiveState;
use gobby_runtime::secrets::SecretError;
use serde_json::json;
use tokio::sync::watch;

use super::{GenerationDeadlines, TextGenerationService};
use crate::AiState;
use crate::config::{AiConfigSnapshot, SecretSource};
use crate::host::{AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError};

#[derive(Default)]
struct FixtureIo {
    program: Option<PathBuf>,
    prompt_file: Option<PathBuf>,
}

#[tokio::test(start_paused = true)]
async fn hard_deadline_reserves_cleanup_after_the_model_budget_when_time_allows() {
    let now = tokio::time::Instant::now();
    let work_limit = Duration::from_secs(8);
    let far = GenerationDeadlines::new(now, now + Duration::from_secs(26), work_limit);
    let near = GenerationDeadlines::new(now, now + Duration::from_secs(5), work_limit);

    tokio::time::advance(Duration::from_secs(5)).await;
    assert!(tokio::time::Instant::now() < far.cli_work);
    assert_eq!(far.cli_work - now, Duration::from_secs(8));
    assert_eq!(far.http_work - now, Duration::from_secs(8));
    assert_eq!(far.finish - now, Duration::from_secs(12));
    assert_eq!(near.cli_work - now, Duration::from_secs(1));
    assert_eq!(near.http_work - now, Duration::from_secs(5));
    assert_eq!(near.finish - now, Duration::from_secs(5));
}

#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn grok_preparation_at_the_model_cutoff_removes_the_prompt_without_launching()
-> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir()?;
    let program = dir.path().join("grok");
    std::fs::write(&program, "#!/bin/sh\ntouch \"${0%/*}/launched\"\n")?;
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700))?;
    let (_, config) = watch::channel(Some(snapshot(1, 1)));
    let workspace = tempfile::tempdir_in(dir.path())?;
    let prompt_file = workspace.path().join("prompt.txt");
    let state = AiState::new(
        config,
        Arc::new(FixtureIo::default()),
        Arc::new(FixtureIo {
            program: Some(program),
            prompt_file: Some(prompt_file.clone()),
        }),
    );
    let (_cancel, signal) = watch::channel(false);
    let cutoff = tokio::time::Instant::now();
    let window = super::cli_runner::LaunchWindow::new(cutoff);

    let result = super::cli_runner::generate_once(
        &state,
        "grok",
        &super::TextGenerationRequest::default(),
        (Some("grok-4"), None),
        (8.0, cutoff.into_std(), Some(&window)),
        signal,
        (None, || Ok(workspace)),
    )
    .await;

    assert_eq!(tokio::time::Instant::now(), cutoff);
    assert_eq!(
        result.err().map(|failure| failure.into_error()),
        Some(super::cancellation_error())
    );
    assert!(!window.started());
    assert!(!dir.path().join("launched").exists());
    assert!(!prompt_file.exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn grok_hard_timeout_leaves_blocked_preparation_owned_until_removal() -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir()?;
    let program = dir.path().join("grok");
    let launch_marker = dir.path().join("launched");
    std::fs::write(&program, "#!/bin/sh\ntouch \"${0%/*}/launched\"\n")?;
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700))?;
    let workspace = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(dir.path())?;
    let workspace_path = workspace.path().to_path_buf();
    let prompt_file = workspace_path.join("prompt.txt");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()?;
    let (release, unblock) = std::sync::mpsc::channel();

    runtime.block_on(async {
        let (preparing, started) = tokio::sync::oneshot::channel();
        let (_, config) = watch::channel(Some(snapshot(1, 1)));
        let state = AiState::new(
            config,
            Arc::new(FixtureIo::default()),
            Arc::new(FixtureIo {
                program: Some(program),
                prompt_file: Some(prompt_file.clone()),
            }),
        );
        let (_cancel, signal) = watch::channel(false);
        let request = super::TextGenerationRequest::default();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        let window = super::cli_runner::LaunchWindow::new(deadline);
        let mut call = pin!(super::cli_runner::generate_once(
            &state,
            "grok",
            &request,
            (Some("grok-4"), None),
            (8.0, deadline.into_std(), Some(&window)),
            signal,
            (None, move || {
                let _ = preparing.send(());
                unblock.recv().map_err(|_| super::cancellation_error())?;
                Ok(workspace)
            }),
        ));
        tokio::select! {
            started = started => started.expect("Grok preparation reached the blocking worker"),
            _ = &mut call => panic!("Grok completed while publication was blocked"),
        }
        let mut hard = pin!(tokio::time::timeout_at(deadline, call));
        assert!(
            poll_fn(|cx| Poll::Ready(hard.as_mut().poll(cx)))
                .await
                .is_pending()
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(hard.await.is_err(), "caller returns at the hard deadline");
        assert!(
            workspace_path.is_dir(),
            "blocked worker still owns its workspace"
        );
        assert!(!prompt_file.exists(), "publication is still blocked");
        assert!(!window.started());
        assert!(!launch_marker.exists());
    });

    release.send(()).expect("release the blocked preparation");
    drop(runtime); // Join the released blocking task and its owned workspace cleanup.
    assert!(!workspace_path.exists());
    assert!(!launch_marker.exists());
    Ok(())
}

impl AiHost for FixtureIo {
    fn send(&self, _: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        panic!("cold admission does not send HTTP requests")
    }

    fn run(&self, _: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        panic!("cold admission does not run commands")
    }

    fn which(&self, _: &str) -> Option<PathBuf> {
        if let Some(prompt_file) = &self.prompt_file {
            assert!(
                prompt_file.is_file(),
                "Grok prepared its prompt before launch"
            );
        }
        self.program.clone()
    }

    fn jitter(&self, low: f64, _: f64) -> f64 {
        low
    }
}

impl SecretSource for FixtureIo {
    fn open_sealed<'a>(
        &'a self,
        _: &'a str,
        _: &'a [u8],
    ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
        panic!("cold admission does not open bindings")
    }

    fn secret<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        panic!("cold admission does not read secrets")
    }
}

fn snapshot(revision: i64, limit: u64) -> Arc<AiConfigSnapshot> {
    let document = serde_json::from_value(json!({
        "desired_values": {},
        "active_values": {"ai.generation.spawn_cold_max_concurrency": limit},
        "desired_overrides": {},
        "pending_restart_keys": [],
        "failed_live_keys": {},
        "desired_bindings": {},
        "active_bindings": {},
    }))
    .expect("generation config document");
    Arc::new(
        AiConfigSnapshot::from_active(ActiveState { revision, document }, "cold-admission")
            .expect("generation config snapshot"),
    )
}

#[tokio::test]
async fn spawn_cold_limit_follows_config_published_after_service_creation() {
    let (publish, config) = watch::channel(None);
    let io = Arc::new(FixtureIo::default());
    let state = AiState::new(config, io.clone(), io);
    let service = TextGenerationService::new(state);

    publish.send_replace(Some(snapshot(1, 1)));
    let first = service.acquire_spawn_cold().await;
    let mut second = pin!(service.acquire_spawn_cold());
    assert!(
        poll_fn(|cx| Poll::Ready(second.as_mut().poll(cx)))
            .await
            .is_pending(),
        "the published limit of one must keep the second cold admission pending"
    );

    drop(first);
    let _second = tokio::time::timeout(Duration::from_secs(1), second)
        .await
        .expect("released slot wakes the waiting admission");
}

#[tokio::test]
async fn spawn_cold_limit_is_shared_across_services_on_the_same_state() {
    let (_publish, config) = watch::channel(Some(snapshot(1, 1)));
    let io = Arc::new(FixtureIo::default());
    let state = AiState::new(config, io.clone(), io);
    let general = TextGenerationService::new(Arc::clone(&state));
    let router = TextGenerationService::new(state);
    let holder = general.acquire_spawn_cold().await;
    let mut waiter = Box::pin(router.acquire_spawn_cold());
    assert!(
        poll_fn(|cx| Poll::Ready(waiter.as_mut().poll(cx)))
            .await
            .is_pending(),
        "a second service waits at the shared configured limit"
    );
    drop(waiter);
    let mut waiter = pin!(router.acquire_spawn_cold());
    assert!(
        poll_fn(|cx| Poll::Ready(waiter.as_mut().poll(cx)))
            .await
            .is_pending(),
        "dropping a queued waiter did not release the holder's permit"
    );
    drop(holder);
    let _next = tokio::time::timeout(Duration::from_secs(1), waiter)
        .await
        .expect("dropping the holder reopens the same gate");
}

#[derive(Default)]
struct AdmissionWake(AtomicBool);

impl Wake for AdmissionWake {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::Relaxed);
    }
}

#[tokio::test]
async fn spawn_cold_limit_updates_admission_while_slots_are_held() {
    let (publish, config) = watch::channel(Some(snapshot(1, 1)));
    let io = Arc::new(FixtureIo::default());
    let state = AiState::new(config, io.clone(), io);
    let service = TextGenerationService::new(state);
    let first = service.acquire_spawn_cold().await;

    let mut second = pin!(service.acquire_spawn_cold());
    let wake = Arc::new(AdmissionWake::default());
    let waker = Waker::from(wake.clone());
    assert!(
        second
            .as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );
    publish.send_replace(Some(snapshot(2, 2)));
    assert!(
        wake.0.load(Ordering::Relaxed),
        "raising the limit must wake a waiting admission"
    );
    let second = tokio::time::timeout(Duration::from_secs(1), second)
        .await
        .expect("the raised limit admits a second call");

    publish.send_replace(Some(snapshot(3, 1)));
    let mut third = pin!(service.acquire_spawn_cold());
    assert!(
        poll_fn(|cx| Poll::Ready(third.as_mut().poll(cx)))
            .await
            .is_pending()
    );
    drop(first);
    assert!(
        poll_fn(|cx| Poll::Ready(third.as_mut().poll(cx)))
            .await
            .is_pending(),
        "the remaining cold call still holds the only slot under the reduced limit"
    );
    drop(second);
    let _third = tokio::time::timeout(Duration::from_secs(1), third)
        .await
        .expect("the lower limit admits a new call once both old slots are released");
}
