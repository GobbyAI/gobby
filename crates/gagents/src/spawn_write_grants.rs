//! External write grant checks for native spawn.

use std::future::Future;

use chrono::{DateTime, Utc};
use serde_json::Value;
use uuid::Uuid;

pub struct WriteGrantRequest<'a> {
    pub paths: &'a [String],
    pub reason: Option<&'a str>,
    pub local_machine_id: Uuid,
    pub launch_machine_id: Uuid,
    pub asserted_at: DateTime<Utc>,
}

pub struct WriteGrantSession<'a> {
    pub id: Uuid,
    pub machine_id: Uuid,
    pub parent_session_id: Option<Uuid>,
    pub agent_run_id: Option<Uuid>,
    pub run: Option<WriteGrantRun<'a>>,
}

pub struct WriteGrantRun<'a> {
    pub id: Uuid,
    pub machine_id: Uuid,
    pub child_session_id: Option<Uuid>,
    pub resume_metadata: Option<&'a Value>,
}

pub async fn resolve_write_grant<Fut>(
    _request: WriteGrantRequest<'_>,
    _session: Option<&WriteGrantSession<'_>>,
    _canonicalize: impl FnMut(Vec<String>) -> Fut,
) -> Result<Option<Value>, String>
where
    Fut: Future<Output = Result<Vec<String>, String>>,
{
    Ok(None)
}
