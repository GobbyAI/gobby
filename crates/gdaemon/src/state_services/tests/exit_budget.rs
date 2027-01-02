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
    NonEnding,
}

async fn assert_retention_exit(exit: Exit) -> Result<()> {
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
        Exit::CommitEarlier | Exit::AlreadyCommitted | Exit::NonEnding => {
            (Duration::ZERO, T4_SERVICES / 2)
        }
    };
    let expected_end = ending_at + prior_wait + left;
    let uncommitted_end =
        (!matches!(exit, Exit::AlreadyCommitted | Exit::NonEnding)).then_some(ending_at + TEARDOWN);
    if !prior_wait.is_zero() {
        let held = control
            .hold_end()
            .context("test session end was admitted")?;
        control
            .settle_ends(uncommitted_end.map(|end| end - T4_SERVICES))
            .await;
        assert!(Instant::now() >= ending_at + prior_wait);
        drop(held);
    }
    if matches!(exit, Exit::AlreadyCommitted) {
        control.commit_signal(expected_end - TEARDOWN_END);
    }
    let settle = end_services(
        Some(active),
        &supervisor,
        LeaseEnd::Ended,
        false,
        None,
        uncommitted_end,
    )
    .with_subscriber(subscriber);
    let commit = async {
        tokio::time::sleep(left / 2).await;
        match exit {
            Exit::CommitEarlier => control.commit_signal(expected_end - TEARDOWN_END),
            Exit::CommitLater => control.commit_signal(expected_end + T4_SERVICES - TEARDOWN_END),
            Exit::Uncommitted | Exit::AlreadyCommitted | Exit::NonEnding => {}
        }
    };
    let (result, ()) = tokio::join!(
        tokio::time::timeout_at(expected_end + Duration::from_millis(5), settle),
        commit,
    );
    if matches!(exit, Exit::NonEnding) {
        assert!(result.is_err(), "retention should still hold the lifetime");
        assert!(
            !abort.0.is_finished(),
            "retention was cut without a process exit"
        );
        return Ok(());
    }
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
async fn service_teardown_preserves_the_earliest_applicable_deadline() {
    let mut failures = Vec::new();
    for exit in [
        Exit::Uncommitted,
        Exit::CommitEarlier,
        Exit::CommitLater,
        Exit::AlreadyCommitted,
        Exit::NonEnding,
    ] {
        if let Err(error) = assert_retention_exit(exit).await {
            failures.push(format!("{exit:?}: {error:#}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
