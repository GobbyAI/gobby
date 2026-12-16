use std::convert::Infallible;

use gobby_agents::spawn_eligibility::{
    ActiveSpawnCounts, SpawnParent, SpawnSlotScope, can_spawn_agent,
};
use serde_json::json;
use uuid::Uuid;

const PARENT: Uuid = Uuid::from_u128(1);
const PROJECT: Uuid = Uuid::from_u128(2);

fn scope() -> SpawnSlotScope {
    SpawnSlotScope {
        project_id: PROJECT,
        cap: 3,
    }
}

async fn unexpected_slot_read(_: Uuid, _: Uuid) -> Result<ActiveSpawnCounts, Infallible> {
    panic!("slot counts should only be read for a depth-eligible parent and an admitted project")
}

#[tokio::test]
async fn missing_and_unresolved_parents_keep_distinct_replies() {
    let unresolved = "Session 'synthetic-missing-session' not found";
    for (parent, success, reason) in [
        (
            SpawnParent::NoContext,
            false,
            "No parent_session_id provided and no context available".to_string(),
        ),
        (
            SpawnParent::Unresolved(unresolved),
            false,
            unresolved.into(),
        ),
        (
            SpawnParent::Missing(PARENT),
            true,
            format!("Parent session {PARENT} not found"),
        ),
    ] {
        assert_eq!(
            can_spawn_agent(parent, 5, Some(scope()), unexpected_slot_read)
                .await
                .unwrap(),
            json!({"success": success, "can_spawn": false, "reason": reason})
        );
    }
}

#[tokio::test]
async fn configured_depth_limit_precedes_project_capacity() {
    let parent = SpawnParent::Present {
        id: PARENT,
        depth: Some(3),
    };
    assert_eq!(
        can_spawn_agent(parent, 3, Some(scope()), unexpected_slot_read)
            .await
            .unwrap(),
        json!({
            "success": true,
            "can_spawn": false,
            "reason": "Max agent depth (3) exceeded. Current depth: 3"
        })
    );

    let parent = SpawnParent::Present {
        id: PARENT,
        depth: None,
    };
    assert_eq!(
        can_spawn_agent(parent, 1, None, unexpected_slot_read)
            .await
            .unwrap(),
        json!({"success": true, "can_spawn": true, "reason": "OK"})
    );
}

#[tokio::test]
async fn project_capacity_counts_the_selected_parent_separately() {
    for total in [2, 3, 4] {
        let parent = SpawnParent::Present {
            id: PARENT,
            depth: Some(1),
        };
        let response = can_spawn_agent(parent, 3, Some(scope()), async |project, parent| {
            assert_eq!(project, PROJECT);
            assert_eq!(parent, PARENT);
            Ok::<_, Infallible>(ActiveSpawnCounts {
                total,
                spawned_by_parent: 1,
            })
        })
        .await
        .unwrap();
        let expected = if total < 3 {
            json!({"success": true, "can_spawn": true, "reason": "OK"})
        } else {
            json!({
                "success": true,
                "can_spawn": false,
                "reason": format!("max_active_agents cap reached ({total}/3); 1 of these were spawned by this session"),
                "cap_reached": true
            })
        };
        assert_eq!(response, expected);
    }
}
