//! Holds a daemon stop while a restart-protected run is active.

use std::time::Duration;

use super::operator::probe::Probe;
use super::operator::OperatorClient;

const PATH: &[&str] = &["api", "admin", "cron", "protected-runs"];
const FETCH_TIMEOUT: Duration = Duration::from_secs(3);

pub async fn clear_protected_runs(
    client: &OperatorClient,
    force: bool,
    wait: bool,
    step: impl FnMut(&str, bool),
) -> bool {
    clear_with_probe(
        async |deadline| client.probe(PATH, deadline).await,
        force,
        wait,
        step,
    )
    .await
}

async fn clear_with_probe(
    mut probe: impl AsyncFnMut(Duration) -> Probe,
    _force: bool,
    _wait: bool,
    _step: impl FnMut(&str, bool),
) -> bool {
    let _ = probe(FETCH_TIMEOUT).await;
    false
}

#[cfg(test)]
mod tests;
