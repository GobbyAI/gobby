//! Synchronous execution on a dedicated runtime, optionally under a watchdog.

use std::time::{Duration, Instant};

use super::super::cleanup::{Output, Retained, finish_readers};
use super::super::owned::{OwnedChild, OwnerLoss, StdioSpec, Watchdog};
use super::{
    CancelSignal, Captured, ChildError, Cleanup, LeaderExit, RunOutcome, RunSpec, exited_outcome,
    run,
};

/// Run `spec` on a dedicated OS thread with its own current-thread runtime and wait for the
/// outcome. It never calls `block_on` on the calling thread, so it returns even when called
/// from a runtime worker (blocking that worker meanwhile).
pub fn run_blocking(spec: RunSpec<'_>, deadline: Instant) -> RunOutcome {
    run_blocking_cancellable(spec, deadline, CancelSignal::new(), None)
}

/// A synchronous worker can share its stop with the child and, for a managed
/// executable, require a watchdog that survives the worker's process.
pub fn run_blocking_cancellable(
    spec: RunSpec<'_>,
    deadline: Instant,
    cancel: CancelSignal,
    watchdog: Option<Watchdog>,
) -> RunOutcome {
    std::thread::scope(|scope| {
        let runner = scope.spawn(move || {
            match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => match watchdog {
                    Some(watchdog) => {
                        runtime.block_on(run_watched(spec, deadline, cancel, watchdog))
                    }
                    None => runtime.block_on(run(spec, deadline, cancel)),
                },
                Err(_) => RunOutcome::SpawnFailed(ChildError::LaunchFailed),
            }
        });
        runner
            .join()
            .unwrap_or(RunOutcome::SpawnFailed(ChildError::LaunchFailed))
    })
}

/// The watchdog mirrors the provider status. Drain the two bounded streams
/// alongside it and wait for its reap duty even after a successful stop.
async fn run_watched(
    spec: RunSpec<'_>,
    deadline: Instant,
    cancel: CancelSignal,
    watchdog: Watchdog,
) -> RunOutcome {
    if spec.stdin.is_some() || !matches!(spec.leader_exit, LeaderExit::AwaitEof) {
        return RunOutcome::SpawnFailed(ChildError::InvalidSpec);
    }
    let ladder = spec.child.ladder;
    let launch = spec
        .child
        .stdin(StdioSpec::Null)
        .stdout(StdioSpec::Piped)
        .stderr(StdioSpec::Piped);
    let mut child = tokio::select! {
        biased;
        () = cancel.cancelled() => return RunOutcome::Cancelled {
            capture: Captured::default(), cleanup: Cleanup::Confirmed,
        },
        () = tokio::time::sleep_until(deadline.into()) => return RunOutcome::TimedOut {
            capture: Captured::default(), cleanup: Cleanup::Confirmed,
        },
        result = OwnedChild::spawn(launch, OwnerLoss::ReapTree { watchdog }) => match result {
            Ok(child) => child,
            Err(error) => return RunOutcome::SpawnFailed(error),
        },
    };
    let stdout = child.take_stdout();
    let stderr = child.take_stderr();
    #[cfg(unix)]
    let pipes = (
        stdout.and_then(|pipe| pipe.into_owned_fd().ok()),
        stderr.and_then(|pipe| pipe.into_owned_fd().ok()),
    );
    #[cfg(windows)]
    let pipes = (
        stdout.and_then(|pipe| pipe.into_owned_handle().ok()),
        stderr.and_then(|pipe| pipe.into_owned_handle().ok()),
    );
    let (Some(stdout), Some(stderr)) = pipes else {
        let _ = child.stop(ladder).await;
        let _ = child.wait().await;
        return RunOutcome::SpawnFailed(ChildError::IoFailed);
    };
    let stdout = Retained::start(Output::Pipe(stdout.into()), spec.stdout, None);
    let stderr = Retained::start(Output::Pipe(stderr.into()), spec.stderr, None);
    let finished = async {
        let (status, (), ()) = tokio::join!(child.wait(), stdout.ended(), stderr.ended());
        status
    };
    let cancelled = tokio::select! {
        biased;
        () = cancel.cancelled() => true,
        () = tokio::time::sleep_until(deadline.into()) => false,
        status = finished => {
            let capture = finish_readers(&stdout, &stderr, Duration::ZERO).await;
            return exited_outcome(status.ok(), capture, Cleanup::Confirmed);
        }
    };
    let stopped = child.stop(ladder).await;
    let reaped = child.wait().await;
    let cleanup = if stopped.is_ok() && reaped.is_ok() {
        Cleanup::Confirmed
    } else {
        Cleanup::Unconfirmed
    };
    let capture = finish_readers(&stdout, &stderr, ladder.force_grace).await;
    if cancelled {
        RunOutcome::Cancelled { capture, cleanup }
    } else {
        RunOutcome::TimedOut { capture, cleanup }
    }
}
