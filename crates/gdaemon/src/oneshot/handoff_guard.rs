//! `gdaemon handoff-guard`: whether a pending handoff blocks a daemon stop. Changes nothing.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use gobby_core::bootstrap::read_hub_database_bootstrap_file;
use gobby_core::machine::read_machine_id_from_home;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use tokio::time::{Instant, sleep_until, timeout_at};

use crate::admin_lifecycle::handoff_guard::PgHandoffGuard;
use crate::admin_lifecycle::ports::{GuardRefusal, HandoffGuardPort};
use crate::logging::raw_stderr;

use super::Caller;

const WAIT_LIMIT: Duration = Duration::from_secs(30 * 60);
const RETRY_INTERVAL: Duration = Duration::from_secs(1);
const SESSION_LIMIT: Duration = Duration::from_secs(5);

#[derive(Debug, clap::Args)]
pub struct Options {
    #[arg(long)]
    pub wait: bool,
}

pub fn run(options: Options, _caller: Caller) -> i32 {
    let deadline = Instant::now() + WAIT_LIMIT;
    // This current-thread check emits only the command's fixed diagnostics on database errors.
    let result =
        tracing::subscriber::with_default(tracing::subscriber::NoSubscriber::default(), || {
            check(options.wait, deadline)
        });
    match result {
        Ok(()) => 0,
        Err(refusal) => {
            match refusal {
                GuardRefusal::Unavailable => raw_stderr("Unable to check for pending handoffs"),
                GuardRefusal::Blocked(message) => report_blocked("", &message),
            }
            1
        }
    }
}

fn check(wait: bool, deadline: Instant) -> Result<(), GuardRefusal> {
    let home = gobby_core::gobby_home().map_err(|_| GuardRefusal::Unavailable)?;
    let (machine, guard) = hub_guard(&home).ok_or(GuardRefusal::Unavailable)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| GuardRefusal::Unavailable)?;
    runtime.block_on(wait_for_clear(&guard, &machine, wait, deadline))
}

/// The machine that `home` names and the handoff lock of its hub. Nothing is dialled yet.
pub(super) fn hub_guard(home: &Path) -> Option<(String, PgHandoffGuard)> {
    let machine = read_machine_id_from_home(home).ok()?;
    let database_url =
        read_hub_database_bootstrap_file(&gobby_core::bootstrap::runtime_bootstrap_path(&home))
            .ok()??
            .database_url?;
    let pool = Pool::build(
        &database_url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-handoff-guard".into(),
            acquire_timeout: SESSION_LIMIT,
        },
    )
    .ok()?;
    Some((machine, PgHandoffGuard::new(Arc::new(pool))))
}

async fn wait_for_clear(
    guard: &impl HandoffGuardPort,
    machine: &str,
    wait: bool,
    deadline: Instant,
) -> Result<(), GuardRefusal> {
    let mut last_blocked = None;
    loop {
        match timeout_at(deadline, guard.try_guard(machine)).await {
            Ok(Ok(held)) => {
                let release_deadline = (Instant::now() + SESSION_LIMIT).min(deadline);
                return held
                    .release(release_deadline)
                    .await
                    .map_err(|_| GuardRefusal::Unavailable);
            }
            Ok(Err(GuardRefusal::Blocked(message))) if wait => {
                if last_blocked.is_none() {
                    report_blocked("Waiting for handoff completion: ", &message);
                }
                last_blocked = Some(message);
                // A blocked attempt has rolled back before the next wait begins.
                sleep_until((Instant::now() + RETRY_INTERVAL).min(deadline)).await;
                if Instant::now() >= deadline {
                    break;
                }
            }
            Ok(Err(refusal)) => return Err(refusal),
            Err(_) => break,
        }
    }
    Err(last_blocked.map_or(GuardRefusal::Unavailable, GuardRefusal::Blocked))
}

fn report_blocked(prefix: &str, message: &str) {
    let mut line = String::with_capacity(prefix.len() + message.len());
    line.push_str(prefix);
    for character in message.chars() {
        if character.is_control() {
            line.extend(character.escape_unicode());
        } else {
            line.push(character);
        }
    }
    raw_stderr(&line);
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use futures_util::future::BoxFuture;

    use super::*;
    use crate::admin_lifecycle::ports::HandoffGuard;

    struct StalledRetry(AtomicBool);

    impl HandoffGuardPort for StalledRetry {
        fn try_guard(
            &self,
            _machine_id: &str,
        ) -> BoxFuture<'_, Result<HandoffGuard, GuardRefusal>> {
            Box::pin(async {
                if self.0.swap(true, Ordering::Relaxed) {
                    tokio::time::sleep(WAIT_LIMIT).await;
                    return Err(GuardRefusal::Unavailable);
                }
                Err(GuardRefusal::Blocked("fixture handoff pending".into()))
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn wait_budget_includes_time_spent_in_a_retry() {
        let start = Instant::now();
        let guard = StalledRetry(AtomicBool::new(false));
        let result = wait_for_clear(&guard, "fixture", true, start + WAIT_LIMIT).await;
        assert!(
            matches!(result, Err(GuardRefusal::Blocked(message)) if message == "fixture handoff pending")
        );
        assert_eq!(start.elapsed(), WAIT_LIMIT);
    }
}
