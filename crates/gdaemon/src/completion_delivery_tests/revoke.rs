//! The deliverer revokes the credentials of each run handed to it, apart from its delivery.
//! Python revokes once after the ending commits, and a failure there is only logged
//! (`_execute_terminal_transition` in `src/gobby/storage/agents/_lifecycle.py`).

use std::collections::VecDeque;
use std::future::pending;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::Result;
use gobby_agents::runs::completion::{CompletionHandoff, CompletionRefusal};
use gobby_core::recovery_step::{RecoveryProgress, RecoverySlot};
use serde_json::json;
use tokio::time::{sleep, timeout};
use uuid::Uuid;

use super::{OTHER_RUN, RUN, Rereads, attached, existing, existing_frame, pool, recovered};
use crate::completion_delivery::{HubPorts, RevokeFailure, completion_delivery, hub_ports};
use crate::lifecycle::worker_ops::tests::{Answer, rig};

/// How one scripted revoke ends.
enum Script {
    Done,
    Fails(RevokeFailure),
    Hangs,
}

/// Scripted revokes: endings in order, then success; records each run it is asked for.
#[derive(Clone, Default)]
struct Revokes {
    endings: Arc<Mutex<VecDeque<Script>>>,
    calls: Arc<Mutex<Vec<Uuid>>>,
}

impl Revokes {
    fn ending(endings: impl IntoIterator<Item = Script>) -> Self {
        let revokes = Self::default();
        revokes.endings.lock().unwrap().extend(endings);
        revokes
    }

    fn beside(&self, rereads: &Rereads) -> HubPorts {
        let revokes = self.clone();
        HubPorts {
            revoke: Arc::new(move |run_id| {
                let revokes = revokes.clone();
                Box::pin(async move {
                    revokes.calls.lock().unwrap().push(run_id);
                    let ending = revokes.endings.lock().unwrap().pop_front();
                    match ending.unwrap_or(Script::Done) {
                        Script::Done => Ok(()),
                        Script::Fails(failure) => Err(failure),
                        Script::Hangs => pending().await,
                    }
                })
            }),
            ..rereads.read()
        }
    }

    fn calls(&self) -> Vec<Uuid> {
        self.calls.lock().unwrap().clone()
    }
}

/// A log sink the test reads back.
#[derive(Clone, Default)]
pub(super) struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Captured {
    /// Captures this thread's log while the guard is held. The current-thread test runtime
    /// polls the deliverer's tasks on this thread.
    pub(super) fn start() -> (Self, tracing::subscriber::DefaultGuard) {
        let captured = Self::default();
        let logger = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer({
                let captured = captured.clone();
                move || captured.clone()
            })
            .finish();
        (captured, tracing::subscriber::set_default(logger))
    }

    /// Each logged line about a revoke.
    fn revoke_lines(&self) -> Vec<String> {
        let bytes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8_lossy(&bytes)
            .lines()
            .filter(|line| line.contains("credential revoke"))
            .map(str::to_owned)
            .collect()
    }

    pub(super) fn completion_errors(&self) -> Vec<String> {
        let bytes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8_lossy(&bytes)
            .lines()
            .filter(|line| line.contains("ERROR") && line.contains("gobby.agents"))
            .map(str::to_owned)
            .collect()
    }
}

/// Asserts that `line` is the warning `text` about `run_id`.
fn assert_warned(line: &str, text: &str, run_id: Uuid) {
    assert!(line.contains("WARN"), "{line}");
    assert!(line.contains(text), "{line}");
    assert!(line.contains(&run_id.to_string()), "{line}");
}

const UNAVAILABLE: &str = "credential revoke is unavailable on this daemon";
const STATUS_UNREAD: &str = "credential revoke skipped a run whose status could not be read";
const NOT_ENDED: &str = "credential revoke skipped a run that is missing or has not ended";
const INCOMPLETE: &str = "credential revoke did not complete";
const FAILED: &str = "credential revoke failed";

/// Row 1. Either kind of handoff revokes its run, once.
#[tokio::test(start_paused = true)]
async fn an_accepted_handoff_revokes_its_run_once() {
    let worker = rig([Answer::Reply(json!(true)), Answer::Reply(json!(null))]);
    let revokes = Revokes::default();
    let ports = revokes.beside(&Rereads::default());
    let (delivery, _stop) = completion_delivery(attached(&worker), ports, recovered());

    assert_eq!(delivery.deliver_completion(existing(RUN)).await, Ok(()));
    sleep(Duration::from_secs(1)).await;
    assert_eq!(revokes.calls(), vec![RUN]);

    let composed = CompletionHandoff::Composed {
        run_id: OTHER_RUN,
        result: None,
        message: format!("Agent {OTHER_RUN} completed"),
    };
    assert_eq!(delivery.deliver_completion(composed).await, Ok(()));
    sleep(Duration::from_secs(12)).await;
    assert_eq!(revokes.calls(), vec![RUN, OTHER_RUN]);
}

/// Row 2. A delivery that keeps failing does not hold the revoke back or repeat it.
#[tokio::test(start_paused = true)]
async fn a_run_is_revoked_once_while_its_delivery_keeps_failing() {
    let worker = rig([
        Answer::Error("op_failed", "delivery raised"),
        Answer::Error("op_failed", "delivery raised"),
        Answer::Error("op_failed", "delivery raised"),
    ]);
    let revokes = Revokes::default();
    let ports = revokes.beside(&Rereads::default());
    let (delivery, _stop) = completion_delivery(attached(&worker), ports, recovered());

    assert_eq!(delivery.deliver_completion(existing(RUN)).await, Ok(()));
    sleep(Duration::from_secs(12)).await;
    assert_eq!(worker.worker.frames().len(), 3, "delivery is still failing");
    assert_eq!(revokes.calls(), vec![RUN]);
}

/// Row 2. The recovery gate holds delivery, not the revoke.
#[tokio::test(start_paused = true)]
async fn a_run_is_revoked_before_completion_subscriber_recovery() {
    let worker = rig([Answer::Reply(json!(true))]);
    let progress = RecoveryProgress::new();
    progress.begin_spawn(1);
    progress.publish(1, RecoverySlot::AgentRunReconciliation);
    let revokes = Revokes::default();
    let ports = revokes.beside(&Rereads::default());
    let (delivery, _stop) = completion_delivery(attached(&worker), ports, progress);

    assert_eq!(delivery.deliver_completion(existing(RUN)).await, Ok(()));
    sleep(Duration::from_secs(1)).await;
    assert_eq!(worker.worker.frames().len(), 0, "the gate is closed");
    assert_eq!(revokes.calls(), vec![RUN]);
}

/// Row 3. A revoke that hangs delays no delivery. The next revoke waits for it.
#[tokio::test(start_paused = true)]
async fn a_hanging_revoke_delays_no_delivery() {
    let worker = rig([Answer::Reply(json!(true)), Answer::Reply(json!(true))]);
    let revokes = Revokes::ending([Script::Hangs]);
    let ports = revokes.beside(&Rereads::default());
    let (delivery, _stop) = completion_delivery(attached(&worker), ports, recovered());

    assert_eq!(delivery.deliver_completion(existing(RUN)).await, Ok(()));
    sleep(Duration::from_secs(1)).await;
    assert_eq!(revokes.calls(), vec![RUN], "the revoke has started");
    assert_eq!(
        delivery.deliver_completion(existing(OTHER_RUN)).await,
        Ok(())
    );
    sleep(Duration::from_secs(1)).await;
    assert_eq!(
        worker.worker.frames(),
        vec![existing_frame(RUN), existing_frame(OTHER_RUN)]
    );
    assert_eq!(revokes.calls(), vec![RUN], "runs are revoked one at a time");
}

/// Row 4. Each failure is one warning with the run id, and the later revoke and every
/// delivery still happen. A revoke that succeeds warns about nothing.
#[tokio::test(start_paused = true)]
async fn a_failed_revoke_is_logged_and_the_next_one_runs() {
    let (captured, _logs) = Captured::start();
    let failures = [
        (RevokeFailure::StatusUnread, STATUS_UNREAD),
        (RevokeFailure::NotEnded, NOT_ENDED),
        (
            RevokeFailure::Incomplete("active_sessions_remaining".to_owned()),
            INCOMPLETE,
        ),
        (RevokeFailure::Failed, FAILED),
    ];
    let runs: Vec<Uuid> = (0..=failures.len())
        .map(|run| Uuid::from_u128(0x5200 + run as u128))
        .collect();
    let worker = rig(runs.iter().map(|_| Answer::Reply(json!(true))));
    let revokes = Revokes::ending(
        failures
            .iter()
            .map(|(failure, _)| Script::Fails(failure.clone())),
    );
    let ports = revokes.beside(&Rereads::default());
    let (delivery, _stop) = completion_delivery(attached(&worker), ports, recovered());

    for run in &runs {
        assert_eq!(delivery.deliver_completion(existing(*run)).await, Ok(()));
    }
    sleep(Duration::from_secs(1)).await;

    assert_eq!(revokes.calls(), runs);
    assert_eq!(worker.worker.frames().len(), runs.len());
    let lines = captured.revoke_lines();
    assert_eq!(lines.len(), failures.len(), "{lines:?}");
    for ((line, (_, text)), run) in lines.iter().zip(&failures).zip(&runs) {
        assert_warned(line, text, *run);
    }
    assert!(lines[2].contains("active_sessions_remaining"), "{lines:?}");
}

/// Row 5. Stop does not wait for a revoke in progress, and a refused handoff revokes nothing.
#[tokio::test(start_paused = true)]
async fn a_stop_waits_for_no_revoke_and_a_refused_handoff_revokes_nothing() {
    let worker = rig([Answer::Reply(json!(true)), Answer::Reply(json!(true))]);
    let revokes = Revokes::ending([Script::Hangs]);
    let ports = revokes.beside(&Rereads::default());
    let (delivery, stop) = completion_delivery(attached(&worker), ports, recovered());

    assert_eq!(delivery.deliver_completion(existing(RUN)).await, Ok(()));
    sleep(Duration::from_secs(1)).await;
    assert_eq!(revokes.calls(), vec![RUN], "the revoke has started");

    let stopped = timeout(Duration::from_secs(1), stop.stop()).await;
    assert!(stopped.is_ok(), "the stop waited for the revoke");
    assert_eq!(
        delivery.deliver_completion(existing(OTHER_RUN)).await,
        Err(CompletionRefusal::AdmissionClosed)
    );
    sleep(Duration::from_secs(12)).await;
    assert_eq!(revokes.calls(), vec![RUN]);
}

/// Row 9. Without a database address or a machine id the revoke is refused for each run, and
/// delivery still runs. Nothing here connects to a hub.
#[tokio::test(start_paused = true)]
async fn a_revoke_that_cannot_be_built_is_logged_for_each_run() -> Result<()> {
    const URL: &str = "postgresql://nobody:sentinel-7f3a@127.0.0.1:1/none";
    let with_machine = tempfile::tempdir()?;
    std::fs::write(
        with_machine.path().join("machine_id"),
        Uuid::from_u128(0x7101).to_string(),
    )?;
    let without_machine = tempfile::tempdir()?;
    let malformed_machine = tempfile::tempdir()?;
    std::fs::write(malformed_machine.path().join("machine_id"), "not-a-uuid")?;
    let pool = pool(URL)?;

    for (home, url) in [
        (&with_machine, None),
        (&without_machine, Some(URL)),
        (&malformed_machine, Some(URL)),
    ] {
        let (captured, _logs) = Captured::start();
        let worker = rig([Answer::Reply(json!(true)), Answer::Reply(json!(true))]);
        let ports = HubPorts {
            revoke: hub_ports(&pool, home.path(), url).revoke,
            ..Rereads::default().read()
        };
        let (delivery, _stop) = completion_delivery(attached(&worker), ports, recovered());

        for run in [RUN, OTHER_RUN] {
            assert_eq!(delivery.deliver_completion(existing(run)).await, Ok(()));
        }
        sleep(Duration::from_secs(1)).await;

        assert_eq!(worker.worker.frames().len(), 2, "delivery still runs");
        let lines = captured.revoke_lines();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_warned(&lines[0], UNAVAILABLE, RUN);
        assert_warned(&lines[1], UNAVAILABLE, OTHER_RUN);
        assert!(!lines.concat().contains("sentinel-7f3a"), "{lines:?}");
    }
    Ok(())
}
