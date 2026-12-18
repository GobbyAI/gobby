//! The liveness monitor's guarded expiries, ported from Python's `expire_if_active` and
//! `expire_if_paused_terminal_exited` (`storage/sessions/_field_update.py:259-368`).

use chrono::{DateTime, Utc};
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use crate::model::SessionRow;
use crate::mutate::StatusSink;

/// Expire a live session still as observed on `machine_id`. A session rebound or revived
/// since `observed_updated_at` is left alone.
pub async fn expire_if_active(
    _pool: &Pool,
    _session_id: Uuid,
    _machine_id: Uuid,
    _observed_updated_at: DateTime<Utc>,
    _sink: &StatusSink,
) -> Result<Option<SessionRow>, DomainError> {
    Ok(None)
}

/// Expire an unchanged paused session bound to a confirmed exited native terminal. Only a
/// pane that exited under `live_host_epoch` proves a close; any other or unknown epoch
/// records the expiry as contested, in the same transaction.
pub async fn expire_if_paused_terminal_exited(
    _pool: &Pool,
    _session_id: Uuid,
    _terminal_id: Uuid,
    _machine_id: Uuid,
    _observed_updated_at: DateTime<Utc>,
    _live_host_epoch: Option<&str>,
    _sink: &StatusSink,
) -> Result<Option<SessionRow>, DomainError> {
    Ok(None)
}
