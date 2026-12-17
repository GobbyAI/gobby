//! A read or sweep that meets another session's lock ends with an error, changes nothing and
//! gives its pooled connection back usable.

use std::sync::Arc;
use std::time::Duration;

use uuid::Uuid;

use super::{FIRST, Fixture, HOME, LOCAL_MACHINE, SECOND};
use crate::{
    SpawnOwners, Uncertain, WorkspaceOpError, WorkspaceReadSelection, WorkspaceReadStore,
    WorkspaceReadSweeper,
};

/// Ends a case whose statement never does.
const OUTER_LIMIT: Duration = Duration::from_secs(12);

struct NoSpawns;

impl SpawnOwners for NoSpawns {
    async fn workspace_spawns_in_flight(&self, _: &[Uuid]) -> Result<Vec<Uuid>, Uncertain> {
        Ok(Vec::new())
    }

    async fn terminal_spawns_in_doubt(&self, _: &[Uuid]) -> Result<Vec<Uuid>, Uncertain> {
        Ok(Vec::new())
    }
}

fn store(fixture: &Fixture) -> WorkspaceReadStore {
    WorkspaceReadStore::new(Arc::clone(&fixture.pool), LOCAL_MACHINE.parse().unwrap())
}

fn selection(workspace: Option<&str>) -> WorkspaceReadSelection {
    WorkspaceReadSelection {
        workspace: workspace.map(str::to_owned),
        node: None,
        project_id: None,
        sweep_dead_panes: false,
    }
}

/// The code of a call that had to fail, or why it did not.
async fn refusal<T>(call: impl Future<Output = Result<T, WorkspaceOpError>>) -> &'static str {
    match tokio::time::timeout(OUTER_LIMIT, call).await {
        Ok(Err(error)) => error.code,
        Ok(Ok(_)) => "answered",
        Err(_) => "still waiting",
    }
}

#[tokio::test]
async fn workspace_resolution_ends_when_the_rows_stay_locked() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let store = store(&fixture);
    let (by_id, default) = (selection(Some(HOME)), selection(None));

    let held = fixture
        .hold("LOCK TABLE workspaces IN ACCESS EXCLUSIVE MODE")
        .await?;
    let (open, confined) = tokio::join!(
        refusal(store.resolve(&by_id, false)),
        refusal(store.resolve(&by_id, true)),
    );
    let (defaulted, listed) = tokio::join!(
        refusal(store.resolve(&default, false)),
        refusal(store.list(None)),
    );
    held.release().await?;

    assert_eq!([open, confined, defaulted, listed], ["terminal_failed"; 4]);
    assert!(store.resolve(&by_id, false).await.is_ok());
    Ok(())
}

#[tokio::test]
async fn workspace_rows_and_pane_reads_end_when_the_rows_stay_locked() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let store = store(&fixture);
    let (home, first): (Uuid, Uuid) = (HOME.parse()?, FIRST.parse()?);

    let held = fixture
        .hold("LOCK TABLE workspaces IN ACCESS EXCLUSIVE MODE")
        .await?;
    let (rows, pane) = tokio::join!(refusal(store.snapshot(home)), refusal(store.pane(first)));
    held.release().await?;
    assert_eq!([rows, pane], ["terminal_failed"; 2]);

    // The pool holds two connections, and the reads above were cut off on both.
    let (rows, pane) = tokio::join!(store.snapshot(home), store.pane(first));
    assert!(rows.is_ok_and(|rows| !rows.panes.is_empty()));
    assert!(pane.is_ok_and(|row| row.is_some()));
    Ok(())
}

#[tokio::test]
async fn node_lookup_ends_when_the_machine_rows_stay_locked() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let store = store(&fixture);
    let held = fixture
        .hold("LOCK TABLE machines IN ACCESS EXCLUSIVE MODE")
        .await?;
    let refused = refusal(store.require_local_node(None, false)).await;
    held.release().await?;
    assert_eq!(refused, "terminal_failed");
    assert!(store.require_local_node(None, false).await.is_ok());
    Ok(())
}

#[tokio::test]
async fn dead_pane_sweep_changes_nothing_when_its_rows_stay_locked() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    fixture
        .seed("UPDATE terminals SET state = 'exited';")
        .await?;
    let before = fixture.snapshot().await?;
    let sweeper = WorkspaceReadSweeper::bind(Arc::clone(&fixture.pool), NoSpawns, true, true)
        .expect("both routes are native");
    let home: Uuid = HOME.parse()?;

    for (stage, lock) in [
        (
            "candidates",
            "LOCK TABLE workspace_panes IN ACCESS EXCLUSIVE MODE".to_owned(),
        ),
        (
            "workspace lock",
            format!("SELECT 1 FROM workspaces WHERE id = '{HOME}' FOR UPDATE"),
        ),
        (
            "delete",
            format!("SELECT 1 FROM workspace_panes WHERE id = '{SECOND}' FOR UPDATE"),
        ),
    ] {
        let held = fixture.hold(&lock).await?;
        let refused = refusal(sweeper.sweep(home, true)).await;
        held.release().await?;
        assert_eq!(refused, "terminal_failed", "{stage}");
        assert_eq!(fixture.snapshot().await?, before, "{stage}");
    }

    let change = sweeper
        .sweep(home, true)
        .await
        .map_err(|error| anyhow::anyhow!(error.reason))?
        .expect("an allowed sweep reports its change");
    let removed = change["removed_panes"].as_array().map_or(0, Vec::len);
    assert_eq!(removed, 2, "{change}");
    Ok(())
}
