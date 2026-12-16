//! Dormant owner for the agent spawn eligibility query.

use serde_json::{Value, json};
use uuid::Uuid;

/// The outcome of resolving the requested parent or the current session.
pub enum SpawnParent<'a> {
    NoContext,
    Unresolved(&'a str),
    Missing(Uuid),
    Present { id: Uuid, depth: Option<i32> },
}

/// The admitted project whose active agents count against the configured cap.
pub struct SpawnSlotScope {
    pub project_id: Uuid,
    pub cap: u32,
}

pub struct ActiveSpawnCounts {
    pub total: i64,
    pub spawned_by_parent: i64,
}

pub async fn can_spawn_agent<E>(
    _parent: SpawnParent<'_>,
    _max_depth: i32,
    _scope: Option<SpawnSlotScope>,
    _count_active: impl AsyncFnOnce(Uuid, Uuid) -> Result<ActiveSpawnCounts, E>,
) -> Result<Value, E> {
    Ok(json!({"success": true, "can_spawn": true, "reason": "OK"}))
}
