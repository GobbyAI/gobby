use std::sync::Arc;

use gobby_agents::spawn_occupancy::{OccupancyError, SpawnClaim, SpawnOccupancy, SpawnResource};
use tokio::sync::oneshot;
use uuid::Uuid;

const PANE: Uuid = Uuid::from_u128(1);
const TERMINAL: Uuid = Uuid::from_u128(2);
const OTHER: Uuid = Uuid::from_u128(3);
const FIRST: Uuid = Uuid::from_u128(4);
const SECOND: Uuid = Uuid::from_u128(5);

const PANE_CLAIM: SpawnClaim = SpawnClaim {
    resource: SpawnResource::WorkspacePane(PANE),
    attempt_id: FIRST,
};
const TERMINAL_CLAIM: SpawnClaim = SpawnClaim {
    resource: SpawnResource::Terminal(TERMINAL),
    attempt_id: FIRST,
};
const SUCCESSOR: SpawnClaim = SpawnClaim {
    attempt_id: SECOND,
    ..TERMINAL_CLAIM
};

fn ready() -> SpawnOccupancy {
    let owner = SpawnOccupancy::default();
    assert_eq!(owner.initialize(&[]), Ok(()));
    owner
}

#[test]
fn reserved_pane_is_visible_before_insert_until_settlement() {
    let owner = ready();
    let marked = owner.mark(PANE_CLAIM);
    assert_eq!(
        (marked, owner.workspace_spawns_in_flight(&[PANE, OTHER])),
        (Ok(()), Ok(vec![PANE])),
    );
    assert_eq!(owner.settle(PANE_CLAIM), Ok(true));
    assert_eq!(owner.workspace_spawns_in_flight(&[PANE]), Ok(vec![]));
}

#[test]
fn in_doubt_terminal_probe_returns_only_requested_terminal_ids() {
    let owner = ready();
    let pane = owner.mark(PANE_CLAIM);
    let terminal = owner.mark(TERMINAL_CLAIM);
    assert_eq!(
        (
            pane,
            terminal,
            owner.terminal_spawns_in_doubt(&[OTHER, TERMINAL, PANE, TERMINAL]),
        ),
        (Ok(()), Ok(()), Ok(vec![TERMINAL])),
    );
    assert_eq!(owner.workspace_spawns_in_flight(&[TERMINAL]), Ok(vec![]));
}

#[test]
fn competing_attempt_cannot_take_an_existing_claim() {
    let owner = ready();
    assert_eq!(
        (
            owner.mark(TERMINAL_CLAIM),
            owner.mark(TERMINAL_CLAIM),
            owner.mark(SUCCESSOR),
        ),
        (Ok(()), Ok(()), Err(OccupancyError::Conflict)),
    );
    assert_eq!(owner.settle(TERMINAL_CLAIM), Ok(true));
}

#[test]
fn stale_settlement_preserves_a_successor_claim() {
    let owner = ready();
    let first = owner.mark(TERMINAL_CLAIM);
    let settled = owner.settle(TERMINAL_CLAIM);
    let second = owner.mark(SUCCESSOR);
    assert_eq!(
        (
            first,
            settled,
            second,
            owner.settle(TERMINAL_CLAIM),
            owner.terminal_spawns_in_doubt(&[TERMINAL]),
        ),
        (Ok(()), Ok(true), Ok(()), Ok(false), Ok(vec![TERMINAL])),
    );
    assert_eq!(owner.settle(SUCCESSOR), Ok(true));
    assert_eq!(owner.settle(SUCCESSOR), Ok(false));
}

#[tokio::test]
async fn requester_cancellation_keeps_claim_and_restart_requires_recovery() {
    let owner = Arc::new(ready());
    let (started, marked) = oneshot::channel();
    let requester = tokio::spawn({
        let owner = Arc::clone(&owner);
        async move {
            started.send(owner.mark(TERMINAL_CLAIM)).unwrap();
            std::future::pending::<()>().await;
        }
    });
    let marked = marked.await.unwrap();
    requester.abort();
    assert!(requester.await.unwrap_err().is_cancelled());
    assert_eq!(
        (marked, owner.terminal_spawns_in_doubt(&[TERMINAL])),
        (Ok(()), Ok(vec![TERMINAL])),
    );

    drop(owner);
    let restarted = SpawnOccupancy::default();
    assert_eq!(
        restarted.workspace_spawns_in_flight(&[PANE]),
        Err(OccupancyError::Unavailable),
    );
    assert_eq!(
        restarted.terminal_spawns_in_doubt(&[]),
        Err(OccupancyError::Unavailable),
    );
    assert_eq!(restarted.mark(SUCCESSOR), Err(OccupancyError::Unavailable));
    assert_eq!(
        restarted.settle(TERMINAL_CLAIM),
        Err(OccupancyError::Unavailable),
    );
    assert_eq!(
        restarted.initialize(&[TERMINAL_CLAIM, SUCCESSOR]),
        Err(OccupancyError::Conflict),
    );
    assert_eq!(
        restarted.terminal_spawns_in_doubt(&[TERMINAL]),
        Err(OccupancyError::Unavailable),
    );
    assert_eq!(restarted.initialize(&[TERMINAL_CLAIM]), Ok(()));
    assert_eq!(restarted.mark(SUCCESSOR), Err(OccupancyError::Conflict));
    assert_eq!(
        restarted.terminal_spawns_in_doubt(&[TERMINAL]),
        Ok(vec![TERMINAL]),
    );
    assert_eq!(restarted.settle(TERMINAL_CLAIM), Ok(true));
    assert_eq!(restarted.terminal_spawns_in_doubt(&[TERMINAL]), Ok(vec![]));
}

#[test]
fn a_second_initialize_cannot_replace_live_claims() {
    let owner = ready();
    let marked = owner.mark(PANE_CLAIM);
    assert_eq!(
        owner.initialize(&[]),
        Err(OccupancyError::AlreadyInitialized)
    );
    assert_eq!(marked, Ok(()));
    assert_eq!(owner.workspace_spawns_in_flight(&[PANE]), Ok(vec![PANE]));
}
