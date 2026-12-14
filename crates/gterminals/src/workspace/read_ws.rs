use std::sync::Arc;

use gobby_core::family::publisher::PublishRefused;
use gobby_core::family::websocket::{WsConnection, WsConnectionId, WsFrame, WsSendRefused};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};

use super::ws::WorkspaceOpError;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceReadSelection {
    pub workspace: Option<String>,
    pub node: Option<String>,
    pub project_id: Option<String>,
    pub sweep_dead_panes: bool,
}

pub struct WorkspaceReadSnapshot {
    pub workspace: Value,
    pub tabs: Vec<Value>,
    pub panes: Vec<Value>,
    pub watermark: Value,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceSubscription {
    pub workspace_id: String,
    pub project_id: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkspaceEventScope<'a> {
    Project(&'a str),
    Global,
    Ambiguous,
}

impl WorkspaceSubscription {
    pub fn selects(&self, _workspace_id: &str, _scope: WorkspaceEventScope<'_>) -> bool {
        false
    }
}

pub trait WorkspaceReadPorts: Send + Sync + 'static {
    fn publish(&self, workspace_id: &str, scope: WorkspaceEventScope<'_>, event: Value);

    fn read(
        &self,
        selection: WorkspaceReadSelection,
    ) -> BoxFut<'_, Result<WorkspaceReadSnapshot, WorkspaceOpError>>;

    fn subscribe(
        &self,
        connection: WsConnectionId,
        subscription: WorkspaceSubscription,
    ) -> Result<(), PublishRefused>;
}

/// Composition point for isolated attach and snapshot fixtures.
pub struct WorkspaceRead;

impl WorkspaceRead {
    pub async fn publish(
        &self,
        _workspace_id: &str,
        _scope: WorkspaceEventScope<'_>,
        _event: Value,
    ) {
    }

    pub fn new(_ports: Arc<dyn WorkspaceReadPorts>) -> Self {
        Self
    }

    pub async fn handle(
        &self,
        connection: &WsConnection,
        request: &Value,
    ) -> Result<(), WsSendRefused> {
        let error = WorkspaceOpError::unavailable();
        let response = json!({"type":"workspace_error","request_id":request["request_id"],"code":error.code,"reason":error.reason});
        connection
            .sender
            .send(WsFrame::Text(response.to_string()))
            .await
    }
}
