//! A layout change and the local pane map: it waits briefly for the map's lock, then refuses.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::ErrorKind;
use std::path::Path;

use gobby_terminals::direct_pane_refs::DirectPaneRefs;

use super::*;
use crate::workspace_effects::pane_refs;

/// A desk whose local pane map names `LEFT`, and the lock that keeps it in use.
async fn desk_with_held_map(home: &Path) -> Result<(Desk, File)> {
    let desk = Desk::with_broker(|pool| {
        let publisher = pane_refs::start(Arc::clone(pool), home.to_owned(), MACHINE);
        BroadcastBroker::default().with_pane_refs(publisher)
    })
    .await?;
    let taken = async {
        loop {
            match DirectPaneRefs::try_write_lock(home) {
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                lock => return lock,
            }
        }
    };
    let held = tokio::time::timeout(Duration::from_secs(5), taken).await??;
    let refs = BTreeMap::from([("1:1:1:1".to_owned(), LEFT)]);
    DirectPaneRefs::new("fixture-host".into(), 1, refs).publish(home)?;
    Ok((desk, held))
}

/// Every workspace, tab and pane row.
async fn rows(desk: &Desk) -> Result<String> {
    Ok(desk
        .fixture
        .pool
        .get()
        .await?
        .query_one(
            "SELECT (SELECT jsonb_agg(to_jsonb(w) ORDER BY w.id) FROM workspaces w)::text
                 || (SELECT jsonb_agg(to_jsonb(t) ORDER BY t.id) FROM workspace_tabs t)::text
                 || (SELECT jsonb_agg(to_jsonb(p) ORDER BY p.id) FROM workspace_panes p)::text",
            &[],
        )
        .await?
        .get(0))
}

#[tokio::test]
async fn a_layout_change_waits_for_the_local_pane_map() -> Result<()> {
    let home = tempfile::tempdir()?;
    let (mut desk, held) = desk_with_held_map(home.path()).await?;
    let release = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(500)).await;
        drop(held);
    });
    let swapped = desk
        .done("swap_panes", json!({"pane": LEFT, "other": RIGHT}))
        .await?["tab"]
        .clone();
    assert!(release.is_finished(), "the swap waited for the lock");
    assert!(
        DirectPaneRefs::load(home.path()).is_err(),
        "the old map is withdrawn"
    );
    assert_eq!(
        desk.heard().await?,
        [event(
            "pane.swapped",
            WORKSPACE,
            Some(PROJECT),
            json!({"tabs": [swapped]})
        )]
    );
    Ok(())
}

#[tokio::test]
async fn a_held_local_pane_map_refuses_every_layout_change() -> Result<()> {
    let home = tempfile::tempdir()?;
    let (mut desk, _held) = desk_with_held_map(home.path()).await?;
    // A dead pane in the same workspace: the refusal comes before the sweep too.
    desk.fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE terminals SET state = 'exited' WHERE id = $1",
            &[&Uuid::from_u128(203)],
        )
        .await?;
    let before = rows(&desk).await?;

    let (moved_tab, balanced, moved_pane, swapped, reordered, resized) = tokio::join!(
        desk.tool(
            "move_tab",
            json!({"tab": TAB, "workspace": SECOND, "position": 0})
        ),
        desk.tool("rebalance_tab", json!({"tab": TAB, "rows": 24})),
        desk.tool("move_pane", json!({"pane": LEFT, "tab": SIDE_TAB})),
        desk.tool("swap_panes", json!({"pane": LEFT, "other": RIGHT})),
        desk.socket(
            "tab.reorder",
            json!({"workspace": WORKSPACE, "order": [OTHER_TAB, SIDE_TAB, TAB]})
        ),
        desk.socket("pane.resize", json!({"pane": LEFT, "ratio": 0.25})),
    );
    for reply in [moved_tab, balanced, moved_pane, swapped] {
        assert_eq!(
            reply?,
            refusal("busy", "The local pane map is in use; retry")
        );
    }
    for (name, reply) in [("tab.reorder", reordered), ("pane.resize", resized)] {
        assert_eq!(
            reply.err().context("a held map refuses")?.to_string(),
            format!("{name}: busy: The local pane map is in use; retry")
        );
    }
    assert_eq!(rows(&desk).await?, before);
    assert_eq!(
        DirectPaneRefs::load(home.path())?.resolve("1:1:1:1"),
        Ok(LEFT)
    );
    assert!(desk.heard().await?.is_empty());

    desk.done(
        "rename_workspace_item",
        json!({"ref": TAB, "name": "Renamed"}),
    )
    .await?;
    let heard = desk.heard().await?;
    assert_eq!(heard.len(), 1, "a rename goes on and sweeps nothing");
    assert_eq!(heard[0]["kind"], "tab.renamed");
    Ok(())
}
