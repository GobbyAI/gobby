//! Python's terminal cleanup returns the child's worktrees and the run's clone
//! before a replacement agent tries to claim them.

use super::*;

fn worktree_of(run: Uuid) -> Uuid {
    Uuid::from_u128(run.as_u128() + 30_000)
}

fn clone_of(run: Uuid) -> Uuid {
    Uuid::from_u128(run.as_u128() + 40_000)
}

async fn bind(world: &World<'_>, run: Uuid) {
    let child = child_of(run);
    let tree = worktree_of(run);
    let clone = clone_of(run);
    execute(
        world.pool,
        &format!(
            "INSERT INTO worktrees (id, project_id, machine_id, branch_name, worktree_path,
                                    agent_session_id, status)
             VALUES ('{tree}', '{PROJECT}', '{MACHINE}', 'fixture-{run}', '/tree/{run}',
                     '{child}', 'active');
             INSERT INTO clones (id, project_id, machine_id, branch_name, clone_path,
                                 agent_session_id, status)
             VALUES ('{clone}', '{PROJECT}', '{MACHINE}', 'fixture-{run}', '/clone/{run}',
                     '{child}', 'active');
             UPDATE agent_runs SET worktree_id = '{tree}', clone_id = '{clone}' WHERE id = '{run}'"
        ),
    )
    .await;
}

async fn claimable_rows(world: &World<'_>, run: Uuid) -> (u64, u64) {
    let client = world.pool.get().await.expect("replacement connection");
    let trees = client
        .execute(
            "UPDATE worktrees SET agent_session_id = $2
             WHERE id = $1 AND agent_session_id IS NULL",
            &[&worktree_of(run), &PARENT],
        )
        .await
        .expect("claim worktree");
    let clones = client
        .execute(
            "UPDATE clones SET agent_session_id = $2
             WHERE id = $1 AND agent_session_id IS NULL",
            &[&clone_of(run), &PARENT],
        )
        .await
        .expect("claim clone");
    (trees, clones)
}

async fn assert_still_bound(world: &World<'_>, run: Uuid) {
    assert_owner(world, run, child_of(run)).await;
}

async fn assert_owner(world: &World<'_>, run: Uuid, owner: Uuid) {
    let row = world
        .pool
        .get()
        .await
        .expect("read connection")
        .query_one(
            "SELECT w.agent_session_id, c.agent_session_id
             FROM worktrees w CROSS JOIN clones c WHERE w.id = $1 AND c.id = $2",
            &[&worktree_of(run), &clone_of(run)],
        )
        .await
        .expect("bindings");
    assert_eq!(row.get::<_, Uuid>(0), owner);
    assert_eq!(row.get::<_, Uuid>(1), owner);
}

#[test]
fn the_sweep_releases_only_the_ended_runs_bindings() {
    fixture(async |world| {
        let ended = world.control().await;
        let live = world.run(1, healthy()).await;
        world.terminal(live, Pane::new(Presence::Here)).await;
        bind(world, ended).await;
        bind(world, live).await;

        let pass = world.pass(&mut UnhealthySweep::default()).await;

        assert_eq!(pass.ended, [ended]);
        assert_still_bound(world, live).await;
        assert_eq!(claimable_rows(world, ended).await, (1, 1));
    });
}

#[test]
fn the_sweep_preserves_bindings_reassigned_during_capture() {
    fixture(async |world| {
        let run = world.run(1, healthy()).await;
        let tree = worktree_of(run);
        let clone = clone_of(run);
        let pane = Pane::new(Presence::Gone).meanwhile(format!(
            "UPDATE worktrees SET agent_session_id = '{PARENT}' WHERE id = '{tree}';
             UPDATE clones SET agent_session_id = '{PARENT}' WHERE id = '{clone}'"
        ));
        world.terminal(run, pane).await;
        bind(world, run).await;

        let pass = world.pass(&mut UnhealthySweep::default()).await;

        assert_eq!(pass.ended, [run]);
        assert_owner(world, run, PARENT).await;
    });
}

#[test]
fn a_failed_clone_release_rolls_back_the_run_end_and_worktree_release() {
    fixture(async |world| {
        let run = world.control().await;
        bind(world, run).await;
        // Fail only the second release, after the worktree has been updated.
        let url = world.processes.url.clone();
        tokio::task::spawn_blocking(move || {
            connect_readwrite_without_grant(&url)
                .expect("owner connection")
                .batch_execute(
                    "ALTER TABLE clones ADD CONSTRAINT keep_owner CHECK (agent_session_id IS NOT NULL)",
                )
                .expect("the refusing constraint");
        })
        .await
        .expect("owner thread");

        let pass = world.pass(&mut UnhealthySweep::default()).await;

        assert!(pass.ended.is_empty());
        assert_eq!(pass.failed.len(), 1);
        assert_eq!(world.stored(run).await.status, "running");
        assert_still_bound(world, run).await;
    });
}

#[test]
fn a_stale_lease_before_admission_keeps_both_bindings() {
    fixture(async |world| {
        let run = world.control().await;
        bind(world, run).await;
        execute(
            world.pool,
            "UPDATE deployment_runtime SET fencing_epoch = fencing_epoch + 1",
        )
        .await;

        let pass = world.pass(&mut UnhealthySweep::default()).await;

        assert!(pass.ended.is_empty());
        assert_eq!(pass.failed.len(), 1);
        assert_eq!(world.stored(run).await.status, "running");
        assert_still_bound(world, run).await;
    });
}

fn assert_lease_loss_keeps_bindings(pane: Pane) {
    fixture(async |world| {
        let run = world.run(1, healthy()).await;
        world.terminal(run, pane).await;
        bind(world, run).await;

        let pass = world.pass(&mut UnhealthySweep::default()).await;

        assert!(pass.ended.is_empty());
        assert_eq!(pass.failed.len(), 1);
        assert_eq!(world.stored(run).await.status, "running");
        assert_still_bound(world, run).await;
    });
}

#[test]
fn superseding_the_lease_during_capture_keeps_both_bindings() {
    assert_lease_loss_keeps_bindings(Pane::new(Presence::Gone).meanwhile(format!(
        "UPDATE deployment_runtime SET fencing_epoch = fencing_epoch + 1
         WHERE deployment_token = '{DEPLOYMENT}'"
    )));
}

#[test]
fn revoking_the_lease_during_capture_keeps_both_bindings() {
    let mut pane = Pane::new(Presence::Gone);
    pane.revoke_on_capture = true;
    assert_lease_loss_keeps_bindings(pane);
}
