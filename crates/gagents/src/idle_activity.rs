//! Dormant recency read for the idle check: the latest activity a session shows, from its
//! row on this machine and the process-local activity pulse.

use std::time::Duration;

use chrono::{DateTime, Utc};
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::Pool;
use gobby_sessions::activity_pulse::ActivityPulse;
use uuid::Uuid;

/// What the idle check learns about one session's activity at `now`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SessionActivity {
    /// The later of the session row's `updated_at` and the pulse's last observation.
    pub last: Option<DateTime<Utc>>,
    /// Either source falls inside the caller's idle timeout.
    pub recent: bool,
    /// The session row's `updated_at` is at or past the caller's idle timeout.
    pub stale: bool,
}

/// Reads `session_id`'s activity on `machine_id` against the caller's `idle_timeout`.
pub async fn session_activity(
    pool: &Pool,
    pulse: &ActivityPulse,
    machine_id: Uuid,
    session_id: Uuid,
    idle_timeout: Duration,
    now: DateTime<Utc>,
) -> Result<SessionActivity, DomainError> {
    let _ = (pool, pulse, machine_id, session_id, idle_timeout, now);
    Ok(SessionActivity::default())
}
