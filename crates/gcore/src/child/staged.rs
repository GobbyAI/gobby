//! Optional staged input for a one-shot child with a live stdout pipe.

use std::fs::File;
use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::oneshot;

use super::cleanup::{Duty, Retained, Streams, finish_readers};
use super::platform::OneShot;
use super::run::{exited_outcome, finished};
use super::{CancelSignal, Captured, ChildError, Cleanup, LeaderExit, RunOutcome, RunSpec};

mod tap;
pub(super) use tap::LineTap;

/// A predicate on complete stdout lines, including the terminating newline.
/// It runs on the reader thread and must return promptly.
pub type LinePredicate = Arc<dyn Fn(&[u8]) -> bool + Send + Sync>;

/// Deliver remaining input after a bounded wait for a matching stdout line.
pub struct StagedInput {
    pub rest: Vec<u8>,
    /// Measured from arming the stage, including the first write.
    pub bound: Duration,
    /// Maximum bytes in a complete line, including its newline.
    pub line_limit: usize,
    pub matches: LinePredicate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StageCause {
    StdoutEnded,
    BoundExpired,
}

/// Run a child with the first chunk in `spec.stdin`, then conditionally deliver `stage.rest`.
/// Requires `Some` first chunk and `LeaderExit::AwaitEof`.
pub async fn run_staged(
    spec: RunSpec<'_>,
    stage: StagedInput,
    deadline: Instant,
    cancel: CancelSignal,
) -> RunOutcome {
    run_shared(spec, Some(stage), deadline, cancel, None).await
}

type InputCompletion = oneshot::Sender<Result<(), std::io::ErrorKind>>;

enum Stopped {
    TimedOut,
    Cancelled,
    StageUnmet(StageCause),
}

pub(super) async fn run_shared(
    spec: RunSpec<'_>,
    stage: Option<StagedInput>,
    deadline: Instant,
    cancel: CancelSignal,
    input_completion: Option<InputCompletion>,
) -> RunOutcome {
    if cancel.is_cancelled() {
        return RunOutcome::Cancelled {
            capture: Captured::default(),
            cleanup: Cleanup::Confirmed,
        };
    }
    if Instant::now() >= deadline {
        return RunOutcome::TimedOut {
            capture: Captured::default(),
            cleanup: Cleanup::Confirmed,
        };
    }
    if stage.is_some() && (spec.stdin.is_none() || matches!(spec.leader_exit, LeaderExit::Return)) {
        return RunOutcome::SpawnFailed(ChildError::InvalidSpec);
    }
    let return_at_exit = matches!(spec.leader_exit, LeaderExit::Return) && cfg!(unix);
    let (tree, streams) = match OneShot::spawn(&spec, return_at_exit) {
        Ok(launched) => launched,
        Err(error) => return RunOutcome::SpawnFailed(error),
    };
    let ladder = spec.child.ladder;
    let mut duty = Duty::new(tree, ladder);
    let (mut wait, tap, rest) = stage.map(|stage| arm(stage, deadline)).unwrap_or_default();
    let Streams {
        stdin,
        stdout,
        stderr,
    } = streams;
    match (spec.stdin, stdin) {
        (Some(bytes), Some(input)) => Streams::feed(input, bytes, rest, input_completion),
        (bytes, _) => {
            if let Some(completion) = input_completion {
                let result = if bytes.is_none() {
                    Ok(())
                } else {
                    Err(std::io::ErrorKind::BrokenPipe)
                };
                let _ = completion.send(result);
            }
        }
    }
    let stdout = Retained::start(stdout, spec.stdout, tap);
    let stderr = Retained::start(stderr, spec.stderr, None);
    let finished = finished(duty.exit_watch(), &stdout, &stderr, return_at_exit);
    tokio::pin!(finished);
    let ending = loop {
        let stage_pending = wait.is_some();
        tokio::select! {
            biased;
            () = &mut finished, if !stage_pending => break Ok(()),
            () = cancel.cancelled() => break Err(Stopped::Cancelled),
            () = tokio::time::sleep_until(deadline.into()) => break Err(Stopped::TimedOut),
            event = stage_event(&mut wait) => {
                // A reader may signal concurrently with the earlier select arms being polled.
                if cancel.is_cancelled() { break Err(Stopped::Cancelled); }
                if Instant::now() >= deadline { break Err(Stopped::TimedOut); }
                match event {
                    Ok(()) => {
                        if let Some(wait) = wait.take() { let _ = wait.release.send(()); }
                    }
                    Err(cause) => break Err(Stopped::StageUnmet(cause)),
                }
            },
        }
    };
    drop(wait); // Close the feed gate before stopping the tree.
    let Err(stopped) = ending else {
        let (status, cleanup) = duty.settle(return_at_exit).await;
        let capture = finish_readers(&stdout, &stderr, Duration::ZERO).await;
        return exited_outcome(status, capture, cleanup);
    };
    let cleanup = duty.stop().await;
    let capture = finish_readers(&stdout, &stderr, ladder.force_grace).await;
    match stopped {
        Stopped::Cancelled => RunOutcome::Cancelled { capture, cleanup },
        Stopped::TimedOut => RunOutcome::TimedOut { capture, cleanup },
        Stopped::StageUnmet(cause) => RunOutcome::StageUnmet {
            cause,
            capture,
            cleanup,
        },
    }
}

struct StageWait {
    deadline: Instant,
    matched: oneshot::Receiver<()>,
    release: oneshot::Sender<()>,
}

async fn stage_event(wait: &mut Option<StageWait>) -> Result<(), StageCause> {
    let Some(wait) = wait else {
        return std::future::pending().await;
    };
    tokio::select! {
        biased;
        () = tokio::time::sleep_until(wait.deadline.into()) => Err(StageCause::BoundExpired),
        result = &mut wait.matched => result.map_err(|_| StageCause::StdoutEnded),
    }
}

struct StageRest {
    bytes: Vec<u8>,
    release: oneshot::Receiver<()>,
}

impl Streams {
    /// Write the first chunk and optionally wait for release before writing the rest.
    fn feed(
        mut input: File,
        bytes: Vec<u8>,
        rest: Option<StageRest>,
        completion: Option<InputCompletion>,
    ) {
        let _ = std::thread::Builder::new()
            .name("child-stdin".into())
            .spawn(move || {
                let result = input.write_all(&bytes);
                if result.is_ok()
                    && let Some(rest) = rest
                    && rest.release.blocking_recv().is_ok()
                {
                    let _ = input.write_all(&rest.bytes);
                }
                drop(input);
                if let Some(completion) = completion {
                    let _ = completion.send(result.map_err(|error| error.kind()));
                }
            });
    }
}

fn arm(
    stage: StagedInput,
    deadline: Instant,
) -> (Option<StageWait>, Option<LineTap>, Option<StageRest>) {
    let (notify, matched) = oneshot::channel();
    let (release, gate) = oneshot::channel();
    let deadline = Instant::now()
        .checked_add(stage.bound)
        .unwrap_or(deadline)
        .min(deadline);
    (
        Some(StageWait {
            deadline,
            matched,
            release,
        }),
        Some(LineTap::new(stage.matches, stage.line_limit, notify)),
        Some(StageRest {
            bytes: stage.rest,
            release: gate,
        }),
    )
}
