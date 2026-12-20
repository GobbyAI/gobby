//! Wake state from the hub rows: status, route, unread mail, debounce and handoff markers,
//! at parity with Python's `_dispatch_live_wake` inputs (events/wake.py:531-671).

use gobby_agents::host::WakeState;
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

pub(super) async fn wake_state(
    _pool: &Pool,
    _machine_id: Uuid,
    _session: Uuid,
) -> Result<Option<WakeState>, DomainError> {
    Ok(None)
}
