//! Host-side reads for dormant native observers.

use std::path::Path;
use std::sync::Arc;

use gobby_core::postgres_pool::Pool;
use gobby_sessions::model::SessionRow;
use gobby_sessions::transcripts::raw_read::TranscriptRoots;
use gobby_workflows::engine::observers::{ContextConfig, ObserverRead};
use serde_json::{Map, Value};
use tokio::sync::Semaphore;
use uuid::Uuid;

pub struct ObserverTranscripts<'a> {
    pub local_machine: Uuid,
    pub roots: TranscriptRoots<'a>,
    pub user_home: &'a Path,
    pub permits: &'a Arc<Semaphore>,
}

impl ObserverTranscripts<'_> {
    pub async fn read(
        &self,
        _row: &SessionRow,
        _session_id: Uuid,
        _path: &str,
        _tail: Option<u64>,
    ) -> ObserverRead<String> {
        ObserverRead::Unavailable
    }
}

pub async fn terminal_live(_pool: &Pool, _row: &SessionRow) -> ObserverRead<bool> {
    ObserverRead::Unavailable
}

pub async fn checkout_root(_raw: &str) -> ObserverRead<String> {
    ObserverRead::Missing
}

pub fn context_config(_active_values: &Map<String, Value>) -> Option<ContextConfig> {
    None
}
