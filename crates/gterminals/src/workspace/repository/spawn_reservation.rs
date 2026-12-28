use gobby_core::postgres_pool::Transaction;
use uuid::Uuid;

use super::super::placement::PlacementTarget;
use super::{
    Axis, Error, Layout, Siblings, free_ref, lock_tabs, lock_workspaces, missing, write_layout,
};

pub(in crate::workspace) async fn reserve_spawn_pane(
    tx: &Transaction<'_>,
    target: &PlacementTarget,
    pane: Uuid,
    machine: Uuid,
    project: Uuid,
) -> Result<(), Error> {
    let tab = match target {
        PlacementTarget::Tab { workspace, title } => {
            lock_workspaces(tx, &[*workspace]).await?;
            if tx
                .query_opt(
                    "SELECT id FROM workspaces WHERE id = $1 AND machine_id = $2",
                    &[workspace, &machine],
                )
                .await?
                .is_none()
            {
                return Err(missing("workspace", workspace));
            }
            let reference = free_ref(tx, Siblings::Tabs, *workspace).await?;
            let layout = serde_json::to_string(&Layout::pane(pane))?;
            let tab = Uuid::new_v4();
            tx.execute(
                "INSERT INTO workspace_tabs (id, workspace_id, ref, project_id, position, layout, title)
                 SELECT $1, $2, $3, $4, COALESCE(MAX(position) + 1, 0), $5::text::jsonb, $6
                 FROM workspace_tabs WHERE workspace_id = $2",
                &[&tab, workspace, &reference, &project, &layout, title],
            )
            .await?;
            tab
        }
        PlacementTarget::Split { pane: beside, axis } => {
            let row = tx
                .query_opt(
                    "SELECT t.id FROM workspace_panes p JOIN workspace_tabs t ON p.tab_id = t.id
                 JOIN workspaces w ON w.id = t.workspace_id
                 WHERE p.id = $1 AND w.machine_id = $2 AND t.project_id = $3",
                    &[beside, &machine, &project],
                )
                .await?
                .ok_or_else(|| missing("pane", beside))?;
            let id = row.get(0);
            let tab = lock_tabs(tx, &[id])
                .await?
                .remove(&id)
                .ok_or_else(|| missing("tab", id))?;
            if tab.project_id != project
                || tx
                    .query_opt(
                        "SELECT id FROM workspaces WHERE id = $1 AND machine_id = $2",
                        &[&tab.workspace_id, &machine],
                    )
                    .await?
                    .is_none()
            {
                return Err(missing("pane", beside));
            }
            let layout = Layout::place(
                Some(tab.layout),
                pane,
                Some(*beside),
                Axis::try_from(axis.as_str())?,
            )?;
            write_layout(tx, id, layout).await?;
            id
        }
    };
    let reference = free_ref(tx, Siblings::Panes, tab).await?;
    tx.execute(
        "INSERT INTO workspace_panes (id, tab_id, ref, owns_terminal) VALUES ($1, $2, $3, true)",
        &[&pane, &tab, &reference],
    )
    .await?;
    Ok(())
}
