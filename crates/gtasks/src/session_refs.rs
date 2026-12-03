use std::collections::BTreeMap;

use tokio_postgres::{Error, GenericClient};
use uuid::Uuid;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct TaskRefsByRole {
    pub claimed: Vec<i32>,
    pub created: Vec<i32>,
    pub closed: Vec<i32>,
}

/// Task sequence numbers grouped by the session and the role of the reference.
pub async fn fetch_task_refs_by_session(
    _client: &impl GenericClient,
    _session_ids: &[Uuid],
) -> Result<BTreeMap<Uuid, TaskRefsByRole>, Error> {
    Ok(BTreeMap::new())
}

/// Task IDs linked to the session, newest link first, for claimed-task context.
pub async fn claimed_tasks(
    _client: &impl GenericClient,
    _session_id: Uuid,
) -> Result<Vec<Uuid>, Error> {
    Ok(Vec::new())
}
