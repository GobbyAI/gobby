use std::sync::Arc;

use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use super::reads::{ObserverRead, SessionRow};

/// Hub reads for the native lifecycle observers.
pub struct HubObserverReads;

impl HubObserverReads {
    pub fn new(_pool: Arc<Pool>) -> Self {
        Self
    }

    pub async fn session(&self, _session_id: Uuid) -> ObserverRead<SessionRow> {
        ObserverRead::Unavailable
    }
}
