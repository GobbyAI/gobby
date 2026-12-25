//! Dormant hub-side reader for Codex seat ownership.

use gobby_core::{postgres_pool::Pool, route_family::BoxFut};
use gobby_ingress::{
    pipeline::DispatchError,
    sessions::seat_search::{SeatOwner, SeatOwners},
};
use uuid::Uuid;

/// Classifies ownership on the daemon's configured hub machine.
pub struct HubSeatOwners<'a> {
    pool: &'a Pool,
    hub_machine: Uuid,
}

impl<'a> HubSeatOwners<'a> {
    pub fn new(pool: &'a Pool, hub_machine: Uuid) -> Self {
        Self { pool, hub_machine }
    }

    /// Who records this TUI besides `session_id`, the thread's own row as the daemon resolved it.
    pub async fn other_owner(
        &self,
        _session_id: Uuid,
        _pid: u32,
        _create_time: f64,
    ) -> Result<SeatOwner, DispatchError> {
        Ok(SeatOwner::Possible)
    }
}

impl SeatOwners for HubSeatOwners<'_> {
    fn seat_owner<'a>(
        &'a self,
        hub_machine: &'a str,
        pid: u32,
        create_time: f64,
    ) -> BoxFut<'a, Result<SeatOwner, DispatchError>> {
        Box::pin(async move {
            if self.hub_machine.is_nil()
                || Uuid::parse_str(hub_machine).ok() != Some(self.hub_machine)
            {
                return Err(DispatchError::CallerScopeRefused);
            }
            if pid == 0 || !create_time.is_finite() {
                return Err(DispatchError::SeamUnavailable);
            }
            let pid = pid.to_string();
            let client = self
                .pool
                .get()
                .await
                .map_err(|_| DispatchError::SeamUnavailable)?;
            let rows = client
                .query(
                    "SELECT NULLIF(terminal_context->>'parent_pid', '') AS parent_pid,
                            terminal_context->>'parent_create_time' AS parent_create_time
                     FROM sessions
                     WHERE source = 'codex' AND machine_id = $1 AND session_type = 'terminal'
                       AND (terminal_context->>'parent_pid' = $2
                            OR (NULLIF(terminal_context->>'parent_pid', '') IS NULL
                                AND created_at > to_timestamp($3)))",
                    &[&self.hub_machine, &pid, &create_time],
                )
                .await
                .map_err(|_| DispatchError::SeamUnavailable)?;
            let mut owner = SeatOwner::None;
            for row in rows {
                let recorded_pid: Option<&str> = row
                    .try_get("parent_pid")
                    .map_err(|_| DispatchError::SeamUnavailable)?;
                let recorded_time: Option<&str> = row
                    .try_get("parent_create_time")
                    .map_err(|_| DispatchError::SeamUnavailable)?;
                if recorded_pid.is_none() {
                    owner = SeatOwner::Possible;
                    continue;
                }
                let Some(birth) = recorded_time
                    .and_then(|value| value.trim().parse::<f64>().ok())
                    .filter(|time| time.is_finite())
                else {
                    owner = SeatOwner::Possible;
                    continue;
                };
                if (birth - create_time).abs() < 1.0 {
                    return Ok(SeatOwner::Recorded);
                }
            }
            Ok(owner)
        })
    }
}

#[cfg(test)]
mod tests;
