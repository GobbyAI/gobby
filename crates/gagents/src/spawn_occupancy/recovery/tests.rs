use chrono::Utc;
use gobby_terminals::repository::{Backend, Ownership};

use super::*;

fn pending(id: u128) -> Terminal {
    let id = Uuid::from_u128(id);
    let now = Utc::now();
    Terminal {
        id,
        backend: Backend::Native,
        ownership: Ownership::Gobby,
        state: State::Pending,
        spawn_key: Some(id.to_string()),
        machine_id: Uuid::from_u128(1),
        project_id: Uuid::from_u128(2),
        session_id: None,
        agent_run_id: None,
        locator: None,
        locator_key: None,
        title: None,
        host_epoch: Some("current".into()),
        rows: None,
        cols: None,
        attempt_generation: 0,
        attempt_started_at: now,
        process: None,
        unresolved_writes: serde_json::json!([]),
        automatic_write_quarantined_at: None,
        automatic_write_quarantine_action_key: None,
        created_at: now,
        updated_at: now,
        liveness_at: None,
    }
}

fn workspace(row: &mut Terminal, pane_id: Uuid, attempt_id: Uuid) {
    row.spawn_key = Some(format!("workspace:{pane_id}:{attempt_id}"));
}

#[test]
fn terminal_recovered_claims_cover_each_pending_owner_and_ignore_settled_children() {
    let ordinary = pending(3);
    let mut remote = pending(4);
    let run_id = Uuid::from_u128(10);
    remote.agent_run_id = Some(run_id);
    remote.spawn_key = Some(format!("remote:{run_id}"));
    let mut placed = pending(5);
    let pane_id = Uuid::from_u128(11);
    let attempt_id = Uuid::from_u128(12);
    workspace(&mut placed, pane_id, attempt_id);
    let mut settled = pending(6);
    settled.state = State::Live;
    let ordinary_id = ordinary.id;
    let remote_id = remote.id;
    let placed_id = placed.id;

    let claims = project_claims(&[ordinary, remote, placed, settled]).unwrap();
    assert_eq!(
        claims,
        [
            SpawnClaim {
                resource: SpawnResource::WorkspacePane(pane_id),
                attempt_id
            },
            SpawnClaim {
                resource: SpawnResource::Terminal(ordinary_id),
                attempt_id: ordinary_id
            },
            SpawnClaim {
                resource: SpawnResource::Terminal(remote_id),
                attempt_id: run_id
            },
            SpawnClaim {
                resource: SpawnResource::Terminal(placed_id),
                attempt_id
            },
        ]
    );
}

#[test]
fn terminal_recovered_claims_refuse_wrong_owner_and_conflicting_attempts() {
    let good = pending(3);
    let mut wrong = pending(4);
    wrong.spawn_key = Some(format!("remote:{}", Uuid::from_u128(10)));
    wrong.agent_run_id = Some(Uuid::from_u128(20));
    assert!(project_claims(&[good, wrong]).is_err());

    let pane_id = Uuid::from_u128(11);
    let mut left = pending(5);
    let mut right = pending(6);
    workspace(&mut left, pane_id, Uuid::from_u128(12));
    workspace(&mut right, pane_id, Uuid::from_u128(13));
    assert!(project_claims(&[left, right]).is_err());
}
