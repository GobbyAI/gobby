use std::{collections::HashSet, sync::Arc};

use gobby_core::admission::Caller;
use gobby_core::route_family::BoxFut;
use gobby_terminals::ws::{TerminalHandle, TerminalLease};
use gobby_terminals::ws_protocol::{TERMINAL_LIST_MAX_ENCODED_BYTES, fragment_event};
use gobby_terminals::{
    SpawnOwners, WorkspaceChange, WorkspaceEventScope, WorkspaceMcpScope, WorkspaceOpError,
    WorkspaceOpService, WorkspaceOperation, WorkspaceReadPorts, WorkspaceReadSelection,
    WorkspaceReadSnapshot, WorkspaceReadStore, WorkspaceReadSweeper, WorkspaceReply,
};
use serde_json::{Value, json};
use tokio::sync::RwLock;
use uuid::Uuid;

use crate::websocket::broker::{Batch, BroadcastBroker};
#[cfg(unix)]
use crate::workspace_effects::pane_refs::LayoutEdit;
#[cfg(not(unix))]
type LayoutEdit = ();

pub(super) struct ReadService<O> {
    pub(super) store: WorkspaceReadStore,
    pub(super) sweeper: WorkspaceReadSweeper<O>,
    pub(super) terminal: Arc<TerminalHandle>,
    pub(super) broker: BroadcastBroker,
    pub(super) fence: Arc<RwLock<()>>,
}

impl<O: SpawnOwners + Send + Sync + 'static> ReadService<O> {
    async fn snapshot(
        &self,
        selection: WorkspaceReadSelection,
        confined: bool,
    ) -> Result<WorkspaceReadSnapshot, WorkspaceOpError> {
        let lease = self
            .terminal
            .current()
            .ok_or_else(WorkspaceOpError::unavailable)?;
        let workspace = self.store.resolve(&selection, confined).await?;
        if selection.sweep_dead_panes && !confined {
            let (sweep, _edit) = self.withdraw_pane_map(false).await;
            if sweep {
                self.sweep(&lease, workspace).await?;
            }
        }
        let rows = self.store.snapshot(workspace).await?;
        Ok(WorkspaceReadSnapshot {
            workspace: rows.workspace,
            tabs: rows.tabs,
            panes: rows.panes,
            watermark: lease.inventory_snapshot(),
        })
    }

    /// Withdraw the local pane map while the layout changes. Without that, no sweep may run.
    /// `wait` repeats the attempt for a change that cannot do without it.
    async fn withdraw_pane_map(&self, wait: bool) -> (bool, Option<LayoutEdit>) {
        #[cfg(unix)]
        if let Some(publisher) = self.broker.pane_refs() {
            let edit = if wait {
                publisher.wait_for_layout_edit().await
            } else {
                publisher.begin_layout_edit().await
            };
            return match edit {
                Ok(edit) => (true, Some(edit)),
                Err(_) => {
                    tracing::warn!(target: "gobby.workspace", "Skipped workspace sweep because the local pane map could not be withdrawn");
                    (false, None)
                }
            };
        }
        #[cfg(not(unix))]
        let _ = wait;
        (true, None)
    }

    /// Sweep `workspace` and announce what left it. The caller holds the fence.
    async fn sweep(&self, lease: &TerminalLease, workspace: Uuid) -> Result<(), WorkspaceOpError> {
        match self.sweeper.sweep(workspace, true).await? {
            Some(change) => self.publish_removal(lease, workspace, &change),
            None => Ok(()),
        }
    }

    /// Sweep the named workspace, change its rows and announce each change.
    async fn operate(
        &self,
        request: WorkspaceOperation,
    ) -> Result<WorkspaceReply, WorkspaceOpError> {
        let lease = self
            .terminal
            .current()
            .ok_or_else(WorkspaceOpError::unavailable)?;
        let entry = self.store.entry(&request).await?;
        let moves_panes = matches!(
            request.name,
            "tab.move"
                | "tab.reorder"
                | "tab.rebalance"
                | "pane.move"
                | "pane.swap"
                | "pane.resize"
        );
        let (sweep, _edit) = self.withdraw_pane_map(moves_panes).await;
        if moves_panes && !sweep {
            return Err(WorkspaceOpError {
                code: "busy",
                reason: "The local pane map is in use; retry".into(),
            });
        }
        if let Some(workspace) = entry.filter(|_| sweep) {
            let _fence = self.fence.write().await;
            self.sweep(&lease, workspace).await?;
        }
        let outcome = self.sweeper.apply(&self.store, &request).await?;
        for change in &outcome.changes {
            let _fence = self.fence.write().await;
            self.announce(&lease, change, change_project(change))?;
        }
        if let Some(workspace) = outcome.sweep.filter(|_| sweep) {
            let _fence = self.fence.write().await;
            self.sweep(&lease, workspace).await?;
        }
        Ok(outcome.reply)
    }

    fn announce(
        &self,
        lease: &TerminalLease,
        change: &WorkspaceChange,
        project: Option<&str>,
    ) -> Result<(), WorkspaceOpError> {
        let workspace = change.workspace_id.to_string();
        let scope = project.map_or(WorkspaceEventScope::Ambiguous, WorkspaceEventScope::Project);
        self.publish_event(
            lease,
            &workspace,
            scope,
            json!({
                "type": "workspace_event", "kind": change.kind, "workspace_id": workspace,
                "workspace": change.workspace, "tabs": change.tabs, "panes": change.panes,
                "project_id": project, "timestamp": chrono::Utc::now().to_rfc3339(),
            }),
        )
    }

    fn publish_removal(
        &self,
        lease: &TerminalLease,
        workspace: Uuid,
        change: &Value,
    ) -> Result<(), WorkspaceOpError> {
        for (kind, tabs, panes) in [
            ("pane.removed", &change["tabs"], &change["removed_panes"]),
            ("tab.removed", &change["removed_tabs"], &Value::Null),
        ] {
            let removed = if kind == "pane.removed" { panes } else { tabs };
            if removed.as_array().is_none_or(Vec::is_empty) {
                continue;
            }
            let pane_rows = panes.as_array().map_or(&[][..], Vec::as_slice);
            let project = removal_project(tabs, &change["removed_tabs"], pane_rows);
            let change = WorkspaceChange {
                kind,
                workspace_id: workspace,
                workspace: Value::Null,
                tabs: tabs.as_array().cloned().unwrap_or_default(),
                panes: pane_rows.to_vec(),
            };
            self.announce(lease, &change, project)?;
        }
        Ok(())
    }

    fn publish_event(
        &self,
        lease: &TerminalLease,
        workspace: &str,
        scope: WorkspaceEventScope<'_>,
        event: Value,
    ) -> Result<(), WorkspaceOpError> {
        lease.publish(event, |mut event| {
            let raw = event.to_string();
            let batch = if raw.len() <= TERMINAL_LIST_MAX_ENCODED_BYTES {
                Batch::text(raw.into())
            } else {
                let sequence = event["seq"]
                    .as_u64()
                    .ok_or_else(WorkspaceOpError::unavailable)?;
                match fragment_event(
                    "workspace_event",
                    workspace,
                    workspace,
                    sequence,
                    raw.as_bytes(),
                ) {
                    Ok(frames) => {
                        Batch::new(frames.into_iter().map(|frame| frame.to_string()).collect())
                    }
                    Err(_) => {
                        tracing::warn!(
                            "Workspace event exceeded the fragment limit; sending without rows"
                        );
                        event["workspace"] = Value::Null;
                        event["tabs"] = json!([]);
                        event["panes"] = json!([]);
                        Batch::text(event.to_string().into())
                    }
                }
            }
            .map_err(|_| WorkspaceOpError::unavailable())?;
            self.broker.publish_workspace(workspace, scope, &batch);
            Ok(())
        })
    }
}

/// The one project the tabs of `change` belong to.
fn change_project(change: &WorkspaceChange) -> Option<&str> {
    let mut projects = change.tabs.iter().map(|tab| tab["project_id"].as_str());
    let project = projects.next()??;
    projects
        .all(|other| other == Some(project))
        .then_some(project)
}

fn removal_project<'a>(
    tabs: &'a Value,
    removed_tabs: &'a Value,
    panes: &[Value],
) -> Option<&'a str> {
    let tabs = tabs.as_array()?.iter().chain(removed_tabs.as_array()?);
    let project = tabs.clone().next()?.get("project_id")?.as_str()?;
    let mut tab_ids = HashSet::new();
    for tab in tabs {
        if tab["project_id"].as_str() != Some(project) {
            return None;
        }
        tab_ids.insert(tab["id"].as_str()?);
    }
    if panes.iter().any(|pane| {
        pane["tab_id"]
            .as_str()
            .is_none_or(|tab| !tab_ids.contains(tab))
    }) {
        return None;
    }
    Some(project)
}

impl<O: SpawnOwners + Send + Sync + 'static> WorkspaceReadPorts for ReadService<O> {
    fn publish(&self, workspace: &str, scope: WorkspaceEventScope<'_>, event: Value) {
        if let Some(lease) = self.terminal.current()
            && self.publish_event(&lease, workspace, scope, event).is_err()
        {
            tracing::warn!("Workspace event exceeded the broker batch limit");
        }
    }

    fn read(
        &self,
        selection: WorkspaceReadSelection,
        confined: bool,
    ) -> BoxFut<'_, Result<WorkspaceReadSnapshot, WorkspaceOpError>> {
        Box::pin(self.snapshot(selection, confined))
    }

    fn pane(&self, pane: Uuid) -> BoxFut<'_, Result<Option<(String, Value)>, WorkspaceOpError>> {
        Box::pin(self.store.pane(pane))
    }
}

impl<O: SpawnOwners + Send + Sync + 'static> WorkspaceOpService for ReadService<O> {
    fn execute<'a>(
        &'a self,
        _caller: &'a Caller,
        request: WorkspaceOperation,
    ) -> BoxFut<'a, Result<Value, WorkspaceOpError>> {
        Box::pin(async move {
            match request.name {
                "workspace.list" => self.store.list(argument(&request, "node")).await,
                _ => Ok(self.operate(request).await?.into_socket()),
            }
        })
    }

    fn execute_mcp<'a>(
        &'a self,
        scope: &'a WorkspaceMcpScope,
        mut request: WorkspaceOperation,
    ) -> BoxFut<'a, Result<Value, WorkspaceOpError>> {
        Box::pin(async move {
            request.name = match request.name {
                "list_nodes" => return self.store.list_nodes(mcp_node(&request)?).await,
                "list_workspaces" => {
                    return self.store.list_inventory(mcp_node(&request)?).await;
                }
                "get_workspace" => {
                    let workspace = argument(&request, "workspace")
                        .filter(|value| !value.trim().is_empty())
                        .ok_or_else(|| WorkspaceOpError {
                            code: "invalid_op",
                            reason: "workspace must be a nonempty string".into(),
                        })?;
                    let node = mcp_node(&request)?;
                    let _fence = if scope.sweep_dead_panes {
                        futures_util::future::Either::Left(self.fence.write().await)
                    } else {
                        futures_util::future::Either::Right(self.fence.read().await)
                    };
                    let rows = self
                        .snapshot(
                            WorkspaceReadSelection {
                                workspace: Some(workspace.to_owned()),
                                node: node.map(str::to_owned),
                                project_id: None,
                                sweep_dead_panes: scope.sweep_dead_panes,
                            },
                            false,
                        )
                        .await?;
                    return Ok(WorkspaceReply::Rows(json!({
                        "workspace": rows.workspace, "tabs": rows.tabs, "panes": rows.panes
                    }))
                    .into_tool());
                }
                "create_workspace" => "workspace.create",
                "move_tab" => "tab.move",
                "move_pane" => "pane.move",
                "swap_panes" => "pane.swap",
                "rebalance_tab" => {
                    if let Some(layout) = request.arguments.remove("layout") {
                        request.arguments.insert("arrangement".into(), layout);
                    }
                    "tab.rebalance"
                }
                "rename_workspace_item" => {
                    mcp_node(&request)?;
                    request = self.store.rename_operation(&request).await?;
                    request.name
                }
                _ => return Err(WorkspaceOpError::unavailable()),
            };
            mcp_node(&request)?;
            Ok(self.operate(request).await?.into_tool())
        })
    }
}

fn argument<'a>(request: &'a WorkspaceOperation, name: &str) -> Option<&'a str> {
    request.arguments.get(name).and_then(Value::as_str)
}

fn mcp_node(request: &WorkspaceOperation) -> Result<Option<&str>, WorkspaceOpError> {
    match request.arguments.get("node") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(node)) => Ok(Some(node)),
        _ => Err(WorkspaceOpError {
            code: "invalid_op",
            reason: "node must be a string".into(),
        }),
    }
}
