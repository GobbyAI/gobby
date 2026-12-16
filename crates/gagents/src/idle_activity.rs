//! Dormant recency read for the idle check: the latest activity a session shows, from its
//! row on this machine and the process-local activity pulse.

use std::time::Duration;

use chrono::{DateTime, Utc};
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_sessions::activity_pulse::ActivityPulse;
use uuid::Uuid;

/// The session row the idle check reads (`idle_check_handler.py:510-520`), on this machine only.
const SESSION_UPDATED_AT: &str =
    "SELECT updated_at FROM sessions WHERE id = $1 AND machine_id = $2";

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
///
/// A session with no row on `machine_id` reads as no activity: the pulse is shared by every
/// session this process admits, so it is consulted only for a session this machine holds.
pub async fn session_activity(
    pool: &Pool,
    pulse: &ActivityPulse,
    machine_id: Uuid,
    session_id: Uuid,
    idle_timeout: Duration,
    now: DateTime<Utc>,
) -> Result<SessionActivity, DomainError> {
    let updated_at: Option<DateTime<Utc>> = pool
        .transaction(None, async |tx| {
            let rows = tx
                .query(SESSION_UPDATED_AT, &[&session_id, &machine_id])
                .await?;
            rows.first()
                .map(|row| row.try_get(0))
                .transpose()
                .map_err(TransactionError::from)
        })
        .await
        .map_err(DomainError::internal)?;
    let Some(updated_at) = updated_at else {
        return Ok(SessionActivity::default());
    };
    let inside = |at: DateTime<Utc>| {
        now.signed_duration_since(at)
            .to_std()
            .map_or(true, |elapsed| elapsed < idle_timeout)
    };
    let pulsed = pulse.last(&session_id.to_string());
    Ok(SessionActivity {
        last: Some(pulsed.map_or(updated_at, |at| at.max(updated_at))),
        recent: inside(updated_at) || pulsed.is_some_and(inside),
        stale: !inside(updated_at),
    })
}
