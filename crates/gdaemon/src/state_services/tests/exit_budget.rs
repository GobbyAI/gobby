use std::{io, sync::Mutex};

use tracing::instrument::WithSubscriber;

use super::*;
use crate::lifecycle::{
    backend::BackendConfig,
    pid_file::{Role, claim_pid_file},
    stop::budget::{TEARDOWN, TEARDOWN_END},
    worker_handshake::RunnerMode,
};

#[derive(Clone, Default)]
struct Warnings(Arc<Mutex<Vec<u8>>>);

impl io::Write for Warnings {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
enum Exit {
    Uncommitted,
    CommitEarlier,
    CommitLater,
    AlreadyCommitted,
}

async fn retention_exit(exit: Exit) -> Result<()> {
    let home = tempfile::tempdir()?;
    let claim =
        claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)?.context("test claim")?;
    let config = BackendConfig::from_command_json(home.path(), None)?;
    let supervisor =
        BackendSupervisor::with_runner(None, claim, config, RunnerMode::Rust).without_child();
    let control = supervisor.stop_control();
    let (retention, abort) = hanging_retention();
    let active = services(None, Some(retention));
    let warnings = Warnings::default();
    let writer = warnings.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_ansi(false)
        .without_time()
        .with_writer(move || writer.clone())
        .finish();

    let ending_at = Instant::now();
    let (prior_wait, left) = match exit {
        Exit::Uncommitted | Exit::CommitLater => (TEARDOWN - T4_SERVICES, T4_SERVICES),
        Exit::CommitEarlier | Exit::AlreadyCommitted => (Duration::ZERO, T4_SERVICES / 2),
    };
    let expected_end = ending_at + prior_wait + left;
    tokio::time::sleep(prior_wait).await;
    if matches!(exit, Exit::AlreadyCommitted) {
        control.commit_signal(expected_end - TEARDOWN_END);
    }
    let settle = end_services(Some(active), &supervisor, false, None).with_subscriber(subscriber);
    let commit = async {
        tokio::time::sleep(left / 2).await;
        match exit {
            Exit::CommitEarlier => control.commit_signal(expected_end - TEARDOWN_END),
            Exit::CommitLater => control.commit_signal(expected_end + T4_SERVICES - TEARDOWN_END),
            Exit::Uncommitted | Exit::AlreadyCommitted => {}
        }
    };
    let (result, ()) = tokio::join!(
        tokio::time::timeout_at(expected_end + Duration::from_millis(5), settle),
        commit,
    );
    result.with_context(|| format!("{exit:?}: retention held the process beyond its cut"))??;
    assert!(Instant::now() >= expected_end, "{exit:?}: cut came early");
    tokio::task::yield_now().await;
    assert!(abort.0.is_finished(), "{exit:?}: retention must be aborted");
    let output = warnings.0.lock().unwrap();
    let output = std::str::from_utf8(&output)?;
    assert_eq!(
        output
            .matches("the token-event retention task exceeded the teardown allocation")
            .count(),
        1,
        "{exit:?}: one retention warning expected, observed {output:?}",
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn uncommitted_service_exit_cuts_hanging_retention() -> Result<()> {
    retention_exit(Exit::Uncommitted).await
}

#[tokio::test(start_paused = true)]
async fn late_committed_exit_shortens_the_service_wait() -> Result<()> {
    retention_exit(Exit::CommitEarlier).await
}

#[tokio::test(start_paused = true)]
async fn late_committed_exit_cannot_extend_the_service_wait() -> Result<()> {
    retention_exit(Exit::CommitLater).await
}

#[tokio::test(start_paused = true)]
async fn committed_service_exit_keeps_its_allocation() -> Result<()> {
    retention_exit(Exit::AlreadyCommitted).await
}
