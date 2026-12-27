//! Dormant owner for the agent spawn eligibility query.

use serde_json::{Value, json};
use uuid::Uuid;

pub const MAX_AGENT_DEPTH: i32 = 5;

/// The refusal shared by spawn admission and the read-only previews.
pub fn depth_refusal(depth: Option<i32>, max_depth: i32) -> Option<String> {
    let depth = depth.unwrap_or_default();
    (depth >= max_depth)
        .then(|| format!("Max agent depth ({max_depth}) exceeded. Current depth: {depth}"))
}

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

/// Evaluate an already-resolved parent with the configured depth and project cap.
///
/// The count reader receives the admitted project and resolved parent IDs, in that order.
/// It counts pending and running runs by the project of their parent session.
pub async fn can_spawn_agent<E>(
    parent: SpawnParent<'_>,
    max_depth: i32,
    scope: Option<SpawnSlotScope>,
    count_active: impl AsyncFnOnce(Uuid, Uuid) -> Result<ActiveSpawnCounts, E>,
) -> Result<Value, E> {
    let (parent_id, depth) = match parent {
        SpawnParent::NoContext => {
            return Ok(json!({
                "success": false,
                "can_spawn": false,
                "reason": "No parent_session_id provided and no context available"
            }));
        }
        SpawnParent::Unresolved(reason) => {
            return Ok(json!({"success": false, "can_spawn": false, "reason": reason}));
        }
        SpawnParent::Missing(id) => {
            return Ok(json!({
                "success": true,
                "can_spawn": false,
                "reason": format!("Parent session {id} not found")
            }));
        }
        SpawnParent::Present { id, depth } => (id, depth),
    };
    if let Some(reason) = depth_refusal(depth, max_depth) {
        return Ok(json!({
            "success": true,
            "can_spawn": false,
            "reason": reason
        }));
    }
    if let Some(scope) = scope {
        let counts = count_active(scope.project_id, parent_id).await?;
        if counts.total >= i64::from(scope.cap) {
            return Ok(json!({
                "success": true,
                "can_spawn": false,
                "reason": format!(
                    "max_active_agents cap reached ({}/{}); {} of these were spawned by this session",
                    counts.total, scope.cap, counts.spawned_by_parent
                ),
                "cap_reached": true
            }));
        }
    }
    Ok(json!({"success": true, "can_spawn": true, "reason": "OK"}))
}
