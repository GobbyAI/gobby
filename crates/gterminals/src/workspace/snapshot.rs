use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use super::STATEMENT_LIMIT;
use super::model::{Error, Pane, Tab, Workspace, python_repr};

#[derive(Debug)]
pub(super) struct Snapshot {
    pub(super) workspace: Workspace,
    pub(super) tabs: Vec<Tab>,
    pub(super) panes: Vec<Pane>,
    pub(super) node_ref: Option<i32>,
}

/// Read an already-resolved local workspace and its ordered children in one statement.
pub(super) async fn read(
    pool: &Pool,
    local_machine: Uuid,
    workspace_id: Uuid,
) -> Result<Snapshot, Error> {
    pool.transaction_with_local(Some(STATEMENT_LIMIT), None, async |tx| {
        let row = tx
            .query_opt(
                "SELECT to_jsonb(w)::text,
                        (SELECT COALESCE(jsonb_agg(to_jsonb(t) ORDER BY t.position, t.ref),
                                         '[]'::jsonb)::text
                         FROM workspace_tabs t
                         WHERE t.workspace_id = w.id),
                        (SELECT COALESCE(jsonb_agg(to_jsonb(p) ORDER BY t.position, t.ref, p.ref),
                                         '[]'::jsonb)::text
                         FROM workspace_panes p
                         JOIN workspace_tabs t ON t.id = p.tab_id
                         WHERE t.workspace_id = w.id), m.ref
                 FROM workspaces w JOIN machines m ON m.id = w.machine_id
                 WHERE w.id = $1 AND w.machine_id = $2",
                &[&workspace_id, &local_machine],
            )
            .await?
            .ok_or_else(|| {
                let reference = python_repr(&workspace_id.to_string());
                Error::NotFound(format!("Workspace {reference} not found").into())
            })?;
        Ok(Snapshot {
            workspace: serde_json::from_str(row.get(0))?,
            tabs: serde_json::from_str(row.get(1))?,
            panes: serde_json::from_str(row.get(2))?,
            node_ref: row.get(3),
        })
    })
    .await
}
