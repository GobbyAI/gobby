use std::sync::Arc;

use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};
use uuid::Uuid;

use super::model::{Error, Node, Pane, Target, Workspace, python_repr};
use super::read_ws::WorkspaceReadSelection;
use super::ws::WorkspaceOpError;
use super::{STATEMENT_LIMIT, read_selection, repository, snapshot};

/// Local workspace row access shared by the WebSocket and MCP readers.
pub struct WorkspaceReadStore {
    pub(super) pool: Arc<Pool>,
    pub(super) machine: Uuid,
}

/// A workspace and its ordered children from the same database read.
pub struct WorkspaceRows {
    pub workspace: Value,
    pub tabs: Vec<Value>,
    pub panes: Vec<Value>,
}

impl WorkspaceReadStore {
    pub fn new(pool: Arc<Pool>, machine: Uuid) -> Self {
        Self { pool, machine }
    }

    pub async fn resolve(
        &self,
        selection: &WorkspaceReadSelection,
        confined: bool,
    ) -> Result<Uuid, WorkspaceOpError> {
        let node = selection.node.as_deref();
        if let Some(reference) = selection.workspace.as_deref().filter(|_| !confined) {
            let target = self.target(reference, node).await?;
            return Ok(target.into_workspace(reference)?.id);
        }
        self.require_local_node(node, confined).await?;
        if let Some(reference) = &selection.workspace {
            let target = repository::resolve_local(&self.pool, self.machine, reference).await?;
            return Ok(target
                .require_local(self.machine)?
                .into_workspace(reference)?
                .id);
        }
        let project = selection
            .project_id
            .as_deref()
            .map(str::parse)
            .transpose()
            .map_err(|_| WorkspaceOpError::from(Error::NotFound("Workspace not found".into())))?;
        read_selection::existing_default(&self.pool, self.machine, project)
            .await
            .map_err(WorkspaceOpError::from)?
            .ok_or_else(|| WorkspaceOpError::from(Error::NotFound("Workspace not found".into())))
    }

    /// The row `reference` names. `node` selects the machine of a lone ref or a name; a uuid or
    /// an `n:w` ref names its own.
    pub(super) async fn locate(
        &self,
        reference: &str,
        node: Option<&str>,
    ) -> Result<Target, WorkspaceOpError> {
        let text = reference.trim();
        let machine = if text.contains(':') || text.parse::<Uuid>().is_ok() {
            self.machine
        } else {
            self.resolve_node(node, false).await?.id
        };
        Ok(repository::resolve(&self.pool, machine, reference).await?)
    }

    /// The row `reference` names on this machine; another machine's is refused.
    pub(super) async fn target(
        &self,
        reference: &str,
        node: Option<&str>,
    ) -> Result<Target, WorkspaceOpError> {
        let target = self.locate(reference, node).await?;
        Ok(target.require_local(self.machine)?)
    }

    pub async fn snapshot(&self, workspace: Uuid) -> Result<WorkspaceRows, WorkspaceOpError> {
        let rows = snapshot::read(&self.pool, self.machine, workspace)
            .await
            .map_err(WorkspaceOpError::from)?;
        let encode = |error| WorkspaceOpError::from(Error::Encoding(error));
        let mut workspace = serde_json::to_value(rows.workspace).map_err(encode)?;
        workspace["node_ref"] = json!(rows.node_ref);
        Ok(WorkspaceRows {
            workspace,
            tabs: rows
                .tabs
                .into_iter()
                .map(serde_json::to_value)
                .collect::<Result<_, _>>()
                .map_err(encode)?,
            panes: rows
                .panes
                .into_iter()
                .map(serde_json::to_value)
                .collect::<Result<_, _>>()
                .map_err(encode)?,
        })
    }

    /// The workspace and current row of this machine's `pane`, projected as a snapshot
    /// projects it.
    pub async fn pane(&self, pane: Uuid) -> Result<Option<(String, Value)>, WorkspaceOpError> {
        self.pool
            .transaction_with_local(Some(STATEMENT_LIMIT), None, async |tx| {
                let row = tx
                    .query_opt(
                        "SELECT w.id, to_jsonb(p)::text
                         FROM workspace_panes p
                         JOIN workspace_tabs t ON t.id = p.tab_id
                         JOIN workspaces w ON w.id = t.workspace_id
                         WHERE p.id = $1 AND w.machine_id = $2",
                        &[&pane, &self.machine],
                    )
                    .await?;
                let Some(row) = row else { return Ok(None) };
                let pane: Pane = serde_json::from_str(row.get(1))?;
                Ok(Some((
                    row.get::<_, Uuid>(0).to_string(),
                    serde_json::to_value(pane)?,
                )))
            })
            .await
            .map_err(|error: Error| error.into())
    }

    pub async fn list(&self, node: Option<&str>) -> Result<Value, WorkspaceOpError> {
        self.require_local_node(node, false).await?;
        self.list_rows(self.machine).await
    }

    pub async fn list_inventory(&self, node: Option<&str>) -> Result<Value, WorkspaceOpError> {
        let node = self.resolve_node(node, false).await?;
        let rows = self.list_rows(node.id).await?;
        Ok(json!({"node_ref": node.reference, "workspaces": rows}))
    }

    /// The receiving machine anchors the owner scope, including for a remote selection.
    pub async fn list_nodes(&self, node: Option<&str>) -> Result<Value, WorkspaceOpError> {
        let node = node.filter(|node| !node.is_empty());
        let selected = match node {
            Some(node) => {
                let needle = node.trim();
                let numeric =
                    !needle.is_empty() && needle.bytes().all(|byte| byte.is_ascii_digit());
                let id = if needle.is_empty() {
                    Some(self.machine)
                } else if numeric {
                    None
                } else {
                    needle.parse::<Uuid>().ok()
                };
                let reference = if numeric { needle.parse().ok() } else { None };
                let name = (id.is_none() && !numeric).then_some(needle);
                Some(self.find_node(needle, id, reference, name, false).await?.id)
            }
            None => None,
        };
        self.pool
            .transaction_with_local(Some(STATEMENT_LIMIT), None, async |tx| {
                let rows = tx
                    .query(
                        "SELECT m.id, m.hostname, m.os, m.label, m.tailscale_name, m.owner_user_id,
                                to_char(m.first_seen AT TIME ZONE 'UTC',
                                        'YYYY-MM-DD\"T\"HH24:MI:SS.US\"+00:00\"'),
                                to_char(m.last_seen AT TIME ZONE 'UTC',
                                        'YYYY-MM-DD\"T\"HH24:MI:SS.US\"+00:00\"'), m.ref
                         FROM machines m
                         JOIN machines local ON local.owner_user_id = m.owner_user_id
                         WHERE local.id = $1 AND ($2::uuid IS NULL OR m.id = $2)
                         ORDER BY m.first_seen, m.id",
                        &[&self.machine, &selected],
                    )
                    .await?;
                if rows.is_empty() {
                    let reason = match node {
                        Some(node) => format!("Node {} not found", python_repr(node.trim())),
                        None => format!("Local machine {} is not registered", self.machine),
                    };
                    return Err(Error::NotFound(reason.into()));
                }
                let nodes: Vec<Value> = rows
                    .iter()
                    .map(|row| {
                        let id: Uuid = row.get(0);
                        json!({
                            "id": id,
                            "hostname": row.get::<_, Option<&str>>(1),
                            "os": row.get::<_, Option<&str>>(2),
                            "label": row.get::<_, Option<&str>>(3),
                            "tailscale_name": row.get::<_, Option<&str>>(4),
                            "owner_user_id": row.get::<_, Uuid>(5),
                            "first_seen": row.get::<_, &str>(6).replacen(".000000+", "+", 1),
                            "last_seen": row.get::<_, &str>(7).replacen(".000000+", "+", 1),
                            "ref": row.get::<_, Option<i32>>(8),
                            "local": id == self.machine,
                        })
                    })
                    .collect();
                Ok(json!({"nodes": nodes}))
            })
            .await
            .map_err(WorkspaceOpError::from)
    }

    async fn list_rows(&self, machine: Uuid) -> Result<Value, WorkspaceOpError> {
        self.pool
            .transaction_with_local(Some(STATEMENT_LIMIT), None, async |tx| {
                let rows = tx
                    .query(
                        "SELECT to_jsonb(w)::text FROM workspaces w WHERE machine_id = $1 ORDER BY ref",
                        &[&machine],
                    )
                    .await?;
                let workspaces = rows
                    .into_iter()
                    .map(|row| serde_json::from_str::<Workspace>(row.get(0)))
                    .collect::<Result<Vec<_>, _>>()?;
                serde_json::to_value(workspaces).map_err(Error::from)
            })
            .await
            .map_err(WorkspaceOpError::from)
    }

    pub(super) async fn require_local_node(
        &self,
        node: Option<&str>,
        confined: bool,
    ) -> Result<(), WorkspaceOpError> {
        let node = self.resolve_node(node, confined).await?;
        if node.id == self.machine {
            return Ok(());
        }
        let name = node
            .reference
            .map_or_else(|| node.id.to_string(), |r| r.to_string());
        let hostname = node
            .hostname
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("unnamed");
        Err(WorkspaceOpError::from(Error::InvalidOp(
            format!("Workspace ops on node {name} ({hostname}) run on that node").into(),
        )))
    }

    async fn resolve_node(
        &self,
        node: Option<&str>,
        confined: bool,
    ) -> Result<Node, WorkspaceOpError> {
        let node = node.unwrap_or_default().trim();
        let id = if node.is_empty() {
            Some(self.machine)
        } else {
            node.parse::<Uuid>().ok()
        };
        let reference = node.parse::<i32>().ok();
        let name = (id.is_none() && reference.is_none()).then_some(node);
        self.find_node(node, id, reference, name, confined).await
    }

    async fn find_node(
        &self,
        node: &str,
        id: Option<Uuid>,
        reference: Option<i32>,
        name: Option<&str>,
        confined: bool,
    ) -> Result<Node, WorkspaceOpError> {
        self.pool
            .transaction_with_local(Some(STATEMENT_LIMIT), None, async |tx| {
                let nodes = tx
                    .query(
                        "SELECT m.id, m.ref, m.hostname FROM machines m
                         JOIN machines local ON local.owner_user_id = m.owner_user_id
                         WHERE local.id = $1 AND (m.id = $2 OR m.ref = $3 OR m.hostname = $4 OR m.label = $4)
                         AND (NOT $5 OR m.id = local.id)
                         LIMIT 2",
                        &[&self.machine, &id, &reference, &name, &confined],
                    )
                    .await?;
                match nodes.as_slice() {
                    [] => Err(Error::NotFound(format!("Node {} not found", python_repr(node)).into())),
                    [row] => Ok(Node { id: row.get(0), reference: row.get(1), hostname: row.get(2) }),
                    _ => Err(Error::InvalidRef(format!("Node {} matches several machines; use its ref", python_repr(node)).into())),
                }
            })
            .await
            .map_err(WorkspaceOpError::from)
    }
}

impl From<Error> for WorkspaceOpError {
    fn from(error: Error) -> Self {
        Self {
            code: error.code(),
            reason: error.to_string(),
        }
    }
}
