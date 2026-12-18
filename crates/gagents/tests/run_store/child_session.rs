//! A run's child-session move clears the label of the pane its own terminal shows when the
//! run leaves a different, non-null prior child session, and announces that pane once the
//! move commits (`storage/agents/_runtime.py:310-340`, `storage/workspace_pane_labels.py:36-51`).

use std::sync::Arc;
use std::time::Duration;

use gobby_agents::runs::child_session::{ChildSessionMove, move_child_session};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_terminals::{
    WorkspaceEventScope, WorkspaceOpError, WorkspaceRead, WorkspaceReadPorts,
    WorkspaceReadSelection, WorkspaceReadSnapshot,
};
use serde_json::Value;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use uuid::Uuid;

use super::{CHILD, CLAIMED, MACHINE, PROJECT, at, fixture, seed_run};

/// The child session a run moves to.
const NEXT: Uuid = CLAIMED;
const WORKSPACE: Uuid = Uuid::from_u128(0xc5_0000);
const TAB: Uuid = Uuid::from_u128(0xc5_0001);
/// The label every seeded pane starts with.
const LABEL: &str = "prior child label";
/// When every seeded run was last updated.
const SEEDED: u64 = 2600;

/// Workspace ports that report each pane asked to be announced, and know no pane.
struct AnnouncedPanes(UnboundedSender<Uuid>);

impl WorkspaceReadPorts for AnnouncedPanes {
    fn publish(&self, _: &str, _: WorkspaceEventScope<'_>, _: Value) {}

    fn read(
        &self,
        _: WorkspaceReadSelection,
        _: bool,
    ) -> BoxFut<'_, Result<WorkspaceReadSnapshot, WorkspaceOpError>> {
        panic!("a label announcement reads no snapshot")
    }

    fn pane(&self, pane: Uuid) -> BoxFut<'_, Result<Option<(String, Value)>, WorkspaceOpError>> {
        self.0
            .send(pane)
            .expect("the test reads every announcement");
        Box::pin(async { Ok(None) })
    }
}

fn announcer() -> (Arc<WorkspaceRead>, UnboundedReceiver<Uuid>) {
    let (asked, announced) = unbounded_channel();
    (
        Arc::new(WorkspaceRead::new(Arc::new(AnnouncedPanes(asked)))),
        announced,
    )
}

/// One run placed in a labelled pane.
#[derive(Clone, Copy)]
struct Placed {
    run: Uuid,
    pane: Uuid,
}

async fn seed_workspace(pool: &Pool) {
    pool.get()
        .await
        .expect("workspace seed connection")
        .batch_execute(&format!(
            r#"INSERT INTO workspaces (id, machine_id, ref, name)
                 VALUES ('{WORKSPACE}', '{MACHINE}', 1, 'fixture-child-session');
               INSERT INTO workspace_tabs (id, workspace_id, ref, project_id, position, layout)
                 VALUES ('{TAB}', '{WORKSPACE}', 1, '{PROJECT}', 0, '{{"kind":"empty"}}');"#
        ))
        .await
        .expect("seed the workspace and its tab");
}

/// Seed run `index` with child session `prior`, a `state` terminal that names `owner` (the
/// run itself when `None`) as its run, and a labelled pane showing that terminal.
async fn seed_placed(
    pool: &Pool,
    index: u16,
    prior: Option<Uuid>,
    state: &str,
    owner: Option<Uuid>,
) -> Placed {
    let run = Uuid::from_u128(0xc5_1000 + u128::from(index));
    let terminal = Uuid::from_u128(0xc5_2000 + u128::from(index));
    let pane = Uuid::from_u128(0xc5_3000 + u128::from(index));
    seed_run(pool, run, "running", at(SEEDED)).await;
    let owner = owner.unwrap_or(run);
    let client = pool.get().await.expect("placement seed connection");
    client
        .execute(
            "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                                    project_id, agent_run_id)
             VALUES ($1, 'native', 'gobby', $2, $3, $4, $5, $6)",
            &[
                &terminal,
                &state,
                &format!("child-session-{index}"),
                &MACHINE,
                &PROJECT,
                &owner,
            ],
        )
        .await
        .expect("seed the run's terminal");
    client
        .execute(
            "UPDATE agent_runs SET terminal_id = $2, child_session_id = $3, updated_at = $4
             WHERE id = $1",
            &[&run, &terminal, &prior, &at(SEEDED)],
        )
        .await
        .expect("place the run on its terminal");
    client
        .execute(
            "INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal, label)
             VALUES ($1, $2, $3, $4, TRUE, $5)",
            &[&pane, &TAB, &i32::from(index), &terminal, &LABEL],
        )
        .await
        .expect("seed the labelled pane");
    Placed { run, pane }
}

/// The run's child session, whether it was updated after seeding, and its pane's label.
async fn state(pool: &Pool, placed: Placed) -> (Option<Uuid>, bool, Option<String>) {
    let row = pool
        .get()
        .await
        .expect("state read connection")
        .query_one(
            "SELECT run.child_session_id, run.updated_at > $3, pane.label
             FROM agent_runs run, workspace_panes pane
             WHERE run.id = $1 AND pane.id = $2",
            &[&placed.run, &placed.pane, &at(SEEDED)],
        )
        .await
        .expect("read the run and its pane");
    (row.get(0), row.get(1), row.get(2))
}

async fn commit_move(
    pool: &Pool,
    workspaces: Option<&Arc<WorkspaceRead>>,
    run: Uuid,
    child: Uuid,
) -> ChildSessionMove {
    pool.transaction(None, async |tx| {
        move_child_session(tx, workspaces, run, child).await
    })
    .await
    .expect("the move commits")
}

async fn next_announcement(announced: &mut UnboundedReceiver<Uuid>) -> Uuid {
    tokio::time::timeout(Duration::from_secs(5), announced.recv())
        .await
        .expect("an announcement arrives")
        .expect("the announcer stays open")
}

/// Move a sentinel run off its prior child and prove the sentinel's pane is the first and
/// only announcement, so nothing earlier in the test announced.
async fn assert_only_sentinel_announced(
    pool: &Pool,
    workspaces: &Arc<WorkspaceRead>,
    announced: &mut UnboundedReceiver<Uuid>,
) {
    let sentinel = seed_placed(pool, 99, Some(CHILD), "pending", None).await;
    let moved = commit_move(pool, Some(workspaces), sentinel.run, NEXT).await;
    assert_eq!(
        moved,
        ChildSessionMove::Moved {
            cleared_pane: Some(sentinel.pane)
        }
    );
    assert_eq!(next_announcement(announced).await, sentinel.pane);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(announced.try_recv().is_err(), "only the sentinel announced");
}

#[test]
fn a_move_from_another_child_clears_the_label_and_announces_it_after_commit() {
    fixture(async |pool| {
        seed_workspace(pool).await;
        let (workspaces, mut announced) = announcer();
        let placed = seed_placed(pool, 1, Some(CHILD), "pending", None).await;

        let moved = pool
            .transaction(None, async |tx| {
                let moved = move_child_session(tx, Some(&workspaces), placed.run, NEXT).await?;
                tokio::time::sleep(Duration::from_millis(50)).await;
                assert!(
                    announced.try_recv().is_err(),
                    "nothing is announced before the commit"
                );
                Ok::<_, gobby_core::postgres_pool::TransactionError>(moved)
            })
            .await
            .expect("the move commits");

        assert_eq!(
            moved,
            ChildSessionMove::Moved {
                cleared_pane: Some(placed.pane)
            }
        );
        assert_eq!(state(pool, placed).await, (Some(NEXT), true, None));
        assert_eq!(next_announcement(&mut announced).await, placed.pane);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(announced.try_recv().is_err(), "the pane is announced once");

        let unannounced = seed_placed(pool, 2, Some(CHILD), "pending", None).await;
        assert_eq!(
            commit_move(pool, None, unannounced.run, NEXT).await,
            ChildSessionMove::Moved {
                cleared_pane: Some(unannounced.pane)
            },
            "without an announcer the label is still cleared"
        );
        assert_eq!(state(pool, unannounced).await, (Some(NEXT), true, None));
    });
}

#[test]
fn a_move_to_the_same_child_or_from_no_child_keeps_the_label() {
    fixture(async |pool| {
        seed_workspace(pool).await;
        let (workspaces, mut announced) = announcer();
        let same = seed_placed(pool, 1, Some(CHILD), "pending", None).await;
        let first = seed_placed(pool, 2, None, "pending", None).await;

        for (placed, child) in [(same, CHILD), (first, NEXT)] {
            assert_eq!(
                commit_move(pool, Some(&workspaces), placed.run, child).await,
                ChildSessionMove::Moved { cleared_pane: None }
            );
            assert_eq!(
                state(pool, placed).await,
                (Some(child), true, Some(LABEL.into()))
            );
        }
        assert_only_sentinel_announced(pool, &workspaces, &mut announced).await;
    });
}

#[test]
fn a_rolled_back_move_keeps_the_label_and_announces_nothing() {
    fixture(async |pool| {
        seed_workspace(pool).await;
        let (workspaces, mut announced) = announcer();
        let placed = seed_placed(pool, 1, Some(CHILD), "pending", None).await;

        let rolled_back: anyhow::Result<()> = pool
            .transaction(None, async |tx| {
                assert_eq!(
                    move_child_session(tx, Some(&workspaces), placed.run, NEXT).await?,
                    ChildSessionMove::Moved {
                        cleared_pane: Some(placed.pane)
                    }
                );
                anyhow::bail!("the caller fails after the move")
            })
            .await;

        assert!(rolled_back.is_err());
        assert_eq!(
            state(pool, placed).await,
            (Some(CHILD), false, Some(LABEL.into()))
        );
        assert_only_sentinel_announced(pool, &workspaces, &mut announced).await;
    });
}

#[test]
fn a_settled_or_foreign_terminal_keeps_its_label() {
    fixture(async |pool| {
        seed_workspace(pool).await;
        let (workspaces, mut announced) = announcer();
        let settled = seed_placed(pool, 1, Some(CHILD), "exited", None).await;
        let owner = Uuid::from_u128(0xc5_1fff);
        seed_run(pool, owner, "running", at(SEEDED)).await;
        let foreign = seed_placed(pool, 2, Some(CHILD), "pending", Some(owner)).await;

        for placed in [settled, foreign] {
            assert_eq!(
                commit_move(pool, Some(&workspaces), placed.run, NEXT).await,
                ChildSessionMove::Moved { cleared_pane: None }
            );
            assert_eq!(
                state(pool, placed).await,
                (Some(NEXT), true, Some(LABEL.into()))
            );
        }
        assert_only_sentinel_announced(pool, &workspaces, &mut announced).await;
    });
}

#[test]
fn a_missing_run_changes_nothing() {
    fixture(async |pool| {
        seed_workspace(pool).await;
        let (workspaces, _announced) = announcer();
        let placed = seed_placed(pool, 1, Some(CHILD), "pending", None).await;

        assert_eq!(
            commit_move(pool, Some(&workspaces), Uuid::from_u128(0xc5_0bad), NEXT).await,
            ChildSessionMove::Missing
        );
        assert_eq!(
            state(pool, placed).await,
            (Some(CHILD), false, Some(LABEL.into()))
        );
    });
}
