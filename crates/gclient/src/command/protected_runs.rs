//! Holds a daemon stop while a restart-protected run is active.

use std::time::Duration;

use reqwest::StatusCode;
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use tokio::time::{sleep_until, Instant};

use super::operator::probe::Probe;
use super::operator::{escape_terminal_text, OperatorClient};

const PATH: &[&str] = &["api", "admin", "cron", "protected-runs"];
const FETCH_TIMEOUT: Duration = Duration::from_secs(3);
const POLL_INTERVAL: Duration = Duration::from_secs(15);
const MAX_WAIT: Duration = Duration::from_secs(600);

#[derive(Deserialize)]
struct ProtectedRun {
    job_name: Option<String>,
    run_id: Option<String>,
    #[serde(default, deserialize_with = "run_duration")]
    elapsed_seconds: Duration,
    #[serde(default, deserialize_with = "run_duration")]
    remaining_seconds: Duration,
}

impl ProtectedRun {
    fn describe(&self) -> String {
        let name = self
            .job_name
            .as_deref()
            .filter(|name| !name.is_empty())
            .or_else(|| self.run_id.as_deref().filter(|id| !id.is_empty()))
            .unwrap_or("cron run");
        format!(
            "{} (running {}, at most {} left)",
            escape_terminal_text(name),
            format_duration(self.elapsed_seconds),
            format_duration(self.remaining_seconds)
        )
    }
}

fn run_duration<'de, D: Deserializer<'de>>(input: D) -> Result<Duration, D::Error> {
    let seconds = Option::<f64>::deserialize(input)?.unwrap_or_default();
    Duration::try_from_secs_f64(seconds).map_err(serde::de::Error::custom)
}

fn format_duration(duration: Duration) -> String {
    let total = duration.as_secs();
    let (hours, minutes, seconds) = (total / 3_600, total / 60 % 60, total % 60);
    let mut parts = Vec::with_capacity(3);
    if hours > 0 {
        parts.push(format!("{hours}h"));
    }
    if minutes > 0 {
        parts.push(format!("{minutes}m"));
    }
    if seconds > 0 || parts.is_empty() {
        parts.push(format!("{seconds}s"));
    }
    parts.join(" ")
}

/// Checks the protected runs after caller admission and before issuing a stop.
///
/// Returns whether the stop may proceed. `step` receives a message and whether it is an error.
/// The caller must bind the stop to the daemon generation it checked. If that generation is
/// replaced, repeat admission and the run check before stopping the replacement. If no daemon
/// was present, the stop is already complete.
pub async fn clear_protected_runs(
    client: &OperatorClient,
    force: bool,
    wait: bool,
    step: impl FnMut(&str, bool),
) -> bool {
    clear_proved_runs(client, async || Ok(()), force, wait, step).await
}

/// As [`clear_protected_runs`], but `prove` runs before every request that carries the key.
/// Its error refuses, also under `force`.
pub(super) async fn clear_proved_runs(
    client: &OperatorClient,
    mut prove: impl AsyncFnMut() -> Result<(), String>,
    force: bool,
    wait: bool,
    step: impl FnMut(&str, bool),
) -> bool {
    clear_with_probe(
        async |deadline| {
            prove().await?;
            Ok(client.probe(PATH, deadline).await)
        },
        force,
        wait,
        step,
    )
    .await
}

async fn clear_with_probe(
    mut probe: impl AsyncFnMut(Duration) -> Result<Probe, String>,
    force: bool,
    wait: bool,
    mut step: impl FnMut(&str, bool),
) -> bool {
    let Some(mut runs) = checked_runs(probe(FETCH_TIMEOUT).await, force, &mut step) else {
        return false;
    };
    if runs.is_empty() {
        return true;
    }
    if force {
        for run in &runs {
            step(
                &format!(
                    "Interrupting protected cron run {}; it resumes after the next start",
                    run.describe()
                ),
                false,
            );
        }
        return true;
    }
    if !wait {
        for run in &runs {
            step(
                &format!("Protected cron run active: {}", run.describe()),
                true,
            );
        }
        step(
            "Refusing to stop the daemon; re-run with --wait to defer until it finishes \
             or --force to interrupt it now",
            true,
        );
        return false;
    }

    let budget = runs
        .iter()
        .map(|run| run.remaining_seconds)
        .max()
        .unwrap_or_default()
        .saturating_add(POLL_INTERVAL)
        .min(MAX_WAIT);
    let deadline = Instant::now() + budget;
    let descriptions = runs.iter().map(ProtectedRun::describe).collect::<Vec<_>>();
    step(
        &format!(
            "Waiting for protected cron run(s) to finish: {}",
            descriptions.join(", ")
        ),
        false,
    );
    loop {
        sleep_until((Instant::now() + POLL_INTERVAL).min(deadline)).await;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            for run in &runs {
                step(
                    &format!("Protected cron run still active: {}", run.describe()),
                    true,
                );
            }
            step(
                &format!(
                    "Refusing to stop the daemon after waiting {}; re-run with --wait later \
                     or --force to interrupt it now",
                    format_duration(budget)
                ),
                true,
            );
            return false;
        }
        let probed = probe(FETCH_TIMEOUT.min(remaining)).await;
        let Some(current) = checked_runs(probed, force, &mut step) else {
            return false;
        };
        if current.is_empty() {
            step("Protected cron run(s) finished", false);
            return true;
        }
        runs = current;
    }
}

/// Returns the active runs, or `None` when the caller must refuse.
/// Only `force` passes an unknown answer, after saying so. Nothing passes a failed proof.
fn checked_runs(
    probe: Result<Probe, String>,
    force: bool,
    step: &mut impl FnMut(&str, bool),
) -> Option<Vec<ProtectedRun>> {
    let probe = match probe {
        Ok(probe) => probe,
        Err(reason) => {
            step(&format!("Refusing to stop the daemon: {reason}"), true);
            return None;
        }
    };
    let reason = match probe {
        Probe::Refused => return Some(Vec::new()),
        Probe::Unanswered(_) => "the protected-run probe did not receive a complete answer".into(),
        Probe::Answered {
            status: StatusCode::OK,
            body: Some(mut body),
        } => {
            let rows = body
                .as_object_mut()
                .and_then(|object| object.remove("runs"))
                .filter(|value| {
                    value
                        .as_array()
                        .is_some_and(|rows| rows.iter().all(Value::is_object))
                });
            if let Some(runs) = rows.and_then(|rows| serde_json::from_value(rows).ok()) {
                return Some(runs);
            }
            "the daemon's protected-run answer held no valid run list".into()
        }
        Probe::Answered {
            status: StatusCode::OK,
            body: None,
        } => "the daemon's protected-run answer was not JSON".into(),
        Probe::Answered {
            status: StatusCode::SERVICE_UNAVAILABLE,
            ..
        } => {
            "HTTP 503 from the protected-run probe does not establish that protected runs are clear"
                .into()
        }
        Probe::Answered { status, .. } => format!(
            "the daemon answered HTTP {} to the protected-run probe",
            status.as_u16()
        ),
    };
    if force {
        step(&unknown_runs(&reason), false);
        return Some(Vec::new());
    }
    step(
        &format!("The daemon was not stopped because {reason}."),
        true,
    );
    None
}

/// What a forced stop says when it cannot learn the protected runs.
pub(super) fn unknown_runs(reason: &str) -> String {
    format!(
        "The daemon's protected-run answer is unknown ({reason}); \
         proceeding without knowing whether a cron run is active"
    )
}

#[cfg(test)]
pub(super) mod tests;
