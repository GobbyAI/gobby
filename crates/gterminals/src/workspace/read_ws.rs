use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use futures_util::future::{Either, FutureExt, Shared, join_all, select};
use gobby_core::admission::Caller;
use gobby_core::family::publisher::PublishRefused;
use gobby_core::family::websocket::{
    WsConnection, WsConnectionId, WsFrame, WsSchedule, WsSendRefused, WsSender,
};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};
use tokio::sync::{RwLock, oneshot};
use tokio::time::timeout;
use uuid::Uuid;

use super::ws::{WorkspaceOpError, decode_read};

pub(crate) const ATTACH_MESSAGE: &str = "workspace_attach";
pub(crate) const SNAPSHOT_MESSAGE: &str = "workspace_snapshot";

/// How long one label read may hold the fence, which every workspace read waits on. The pool's
/// and the statement's own limits end first; this one covers a server that stops answering.
const LABEL_READ_BOUND: Duration = Duration::from_secs(15);

pub(crate) fn schedule(_: &Value) -> WsSchedule {
    // Use the workspace operation chain without classifying a read as a mutation.
    super::ws::schedule(&Value::Null)
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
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
    /// The existing lifecycle authority's watermark at the row read boundary.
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
    pub fn selects(&self, workspace_id: &str, scope: WorkspaceEventScope<'_>) -> bool {
        self.workspace_id == workspace_id
            && match (self.project_id.as_deref(), scope) {
                (None, _) | (_, WorkspaceEventScope::Global) => true,
                (Some(project), WorkspaceEventScope::Project(event_project)) => {
                    project == event_project
                }
                (Some(_), WorkspaceEventScope::Ambiguous) => false,
            }
    }
}

pub trait WorkspaceReadPorts: Send + Sync + 'static {
    /// Enqueue an already stamped event in the broker while the read fence is held.
    fn publish(&self, workspace_id: &str, scope: WorkspaceEventScope<'_>, event: Value);

    fn read(
        &self,
        selection: WorkspaceReadSelection,
        confined: bool,
    ) -> BoxFut<'_, Result<WorkspaceReadSnapshot, WorkspaceOpError>>;

    /// The workspace and current row of `pane`, `None` when no such pane exists.
    fn pane(&self, _pane: Uuid) -> BoxFut<'_, Result<Option<(String, Value)>, WorkspaceOpError>> {
        Box::pin(async { Ok(None) })
    }

    fn subscribe(
        &self,
        _connection: WsConnectionId,
        sender: &dyn WsSender,
        subscription: WorkspaceSubscription,
    ) -> Result<(), PublishRefused> {
        sender
            .subscribe_workspace(
                &subscription.workspace_id,
                subscription.project_id.as_deref(),
            )
            .map_err(|_| PublishRefused)
    }
}

/// Composition point for isolated attach and snapshot fixtures.
pub struct WorkspaceRead(Arc<ReadState>);

struct ReadState {
    ports: Arc<dyn WorkspaceReadPorts>,
    fence: Arc<RwLock<()>>,
    flights: Mutex<HashMap<ReadKey, Weak<AttachFlight>>>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct ReadKey {
    selection: WorkspaceReadSelection,
    confined_project: Option<String>,
}

struct AttachFlight {
    state: Weak<ReadState>,
    key: ReadKey,
    waiters: Mutex<Vec<AttachWaiter>>,
    drive: Shared<BoxFut<'static, ()>>,
}

struct AttachWaiter {
    connection: WsConnectionId,
    sender: Arc<dyn WsSender>,
    request_id: Value,
    written: Option<oneshot::Sender<Result<(), WsSendRefused>>>,
}

impl Drop for AttachFlight {
    fn drop(&mut self) {
        if let Some(state) = self.state.upgrade() {
            let mut flights = state.flights.lock().unwrap_or_else(|err| err.into_inner());
            if flights
                .get(&self.key)
                .is_some_and(|flight| std::ptr::eq(flight.as_ptr(), self))
            {
                flights.remove(&self.key);
            }
        }
    }
}

impl WorkspaceRead {
    pub fn new(ports: Arc<dyn WorkspaceReadPorts>) -> Self {
        Self::with_fence(ports, Arc::new(RwLock::new(())))
    }

    /// Share the publication fence with the MCP path to the same workspace rows.
    pub fn with_fence(ports: Arc<dyn WorkspaceReadPorts>, fence: Arc<RwLock<()>>) -> Self {
        Self(Arc::new(ReadState {
            ports,
            fence,
            flights: Mutex::default(),
        }))
    }

    pub async fn publish(&self, workspace_id: &str, scope: WorkspaceEventScope<'_>, event: Value) {
        let _fence = self.0.fence.write().await;
        self.0.ports.publish(workspace_id, scope, event);
    }

    /// Publish `pane.renamed` with the current row of a pane whose label was cleared
    /// (workspace_ops.py:656–670). The fence covers the read and the publish, so a stale
    /// label is never the last one sent. A missing pane or a failed read sends nothing.
    pub async fn publish_pane_label(&self, pane: Uuid) {
        let _fence = self.0.fence.write().await;
        let read = timeout(LABEL_READ_BOUND, self.0.ports.pane(pane)).await;
        let Ok(Ok(Some((workspace, row)))) = read else {
            return;
        };
        let event = json!({
            "type": "workspace_event", "kind": "pane.renamed", "workspace_id": workspace,
            "workspace": null, "tabs": [], "panes": [row], "project_id": null,
            "timestamp": chrono::Utc::now().to_rfc3339(),
        });
        self.0
            .ports
            .publish(&workspace, WorkspaceEventScope::Ambiguous, event);
    }

    pub async fn handle(
        &self,
        connection: &WsConnection,
        request: &Value,
    ) -> Result<(), WsSendRefused> {
        let request_id = &request["request_id"];
        let key = match ReadKey::from_request(&connection.caller, request) {
            Ok(key) => key,
            Err(error) => {
                return connection
                    .sender
                    .send(error_frame(request_id, &error))
                    .await;
            }
        };
        if request["type"] == ATTACH_MESSAGE {
            return self.attach(key, connection, request_id.clone()).await;
        }
        let result = if key.selection.sweep_dead_panes {
            let _fence = self.0.fence.write().await;
            self.0.snapshot(&key).await
        } else {
            self.0.snapshot(&key).await
        };
        connection
            .sender
            .send(snapshot_frame(request_id, &result))
            .await
    }

    async fn attach(
        &self,
        key: ReadKey,
        connection: &WsConnection,
        request_id: Value,
    ) -> Result<(), WsSendRefused> {
        let (written, receipt) = oneshot::channel();
        let flight = self.0.register(
            key,
            AttachWaiter {
                connection: connection.id,
                sender: Arc::clone(&connection.sender),
                request_id,
                written: Some(written),
            },
        );
        let result = match select(flight.drive.clone(), receipt).await {
            Either::Left(((), receipt)) => receipt.await,
            Either::Right((result, _)) => result,
        };
        result.unwrap_or(Err(WsSendRefused))
    }
}

impl ReadState {
    fn register(self: &Arc<Self>, key: ReadKey, waiter: AttachWaiter) -> Arc<AttachFlight> {
        let mut flights = self.flights.lock().unwrap_or_else(|err| err.into_inner());
        let entry = flights.entry(key.clone());
        let shared = entry.or_default();
        let flight = shared.upgrade().unwrap_or_else(|| {
            let flight = Arc::new_cyclic(|weak: &Weak<AttachFlight>| {
                let weak = weak.clone();
                let state = Arc::clone(self);
                let selection = key.clone();
                let drive: BoxFut<'static, ()> =
                    Box::pin(async move { state.attach_snapshot(selection, weak).await });
                AttachFlight {
                    state: Arc::downgrade(self),
                    key,
                    waiters: Mutex::default(),
                    drive: drive.shared(),
                }
            });
            *shared = Arc::downgrade(&flight);
            flight
        });
        let mut waiters = flight.waiters.lock().unwrap_or_else(|err| err.into_inner());
        waiters.retain(|waiter| {
            waiter
                .written
                .as_ref()
                .is_some_and(|written| !written.is_closed())
        });
        waiters.push(waiter);
        drop(waiters);
        drop(flights);
        flight
    }

    async fn snapshot(&self, key: &ReadKey) -> Result<WorkspaceReadSnapshot, WorkspaceOpError> {
        let confined = key.confined_project.is_some();
        let snapshot = self
            .ports
            .read(key.selection.clone(), confined)
            .await
            .map_err(|error| {
                if confined && matches!(error.code, "not_found" | "invalid_ref" | "invalid_op") {
                    not_found()
                } else {
                    error
                }
            })?;
        if let Some(project) = key.confined_project.as_deref()
            && !snapshot.is_visible(project, key.selection.workspace.is_none())
        {
            return Err(not_found());
        }
        Ok(snapshot)
    }

    async fn attach_snapshot(&self, key: ReadKey, weak: Weak<AttachFlight>) {
        let fence = if key.selection.sweep_dead_panes {
            Either::Left(self.fence.write().await)
        } else {
            Either::Right(self.fence.read().await)
        };
        let snapshot = self.snapshot(&key).await;
        let Some(flight) = weak.upgrade() else { return };
        let mut waiters = {
            let mut flights = self.flights.lock().unwrap_or_else(|err| err.into_inner());
            flights.remove(&key);
            std::mem::take(&mut *flight.waiters.lock().unwrap_or_else(|err| err.into_inner()))
        };
        drop(flight);
        // Queuing the reply happens synchronously. Do it before unlocking the
        // fence, but let the socket writes and any queued publishers settle independently.
        let receipts: Vec<_> = waiters
            .iter_mut()
            .filter_map(|waiter| {
                let written = waiter.written.take()?;
                if written.is_closed() {
                    return None;
                }
                let frame = self.attach_frame(&snapshot, &key, waiter);
                let receipt = waiter.sender.send(frame);
                Some(async move {
                    let _ = written.send(receipt.await);
                })
            })
            .collect();
        drop(fence);
        let _ = join_all(receipts).await;
    }

    fn attach_frame(
        &self,
        snapshot: &Result<WorkspaceReadSnapshot, WorkspaceOpError>,
        key: &ReadKey,
        waiter: &AttachWaiter,
    ) -> WsFrame {
        if let Ok(snapshot) = snapshot {
            let Some(workspace_id) = snapshot.workspace["id"].as_str() else {
                return error_frame(&waiter.request_id, &WorkspaceOpError::unavailable());
            };
            let subscription = WorkspaceSubscription {
                workspace_id: workspace_id.to_owned(),
                project_id: key.confined_project.clone(),
            };
            if self
                .ports
                .subscribe(waiter.connection, waiter.sender.as_ref(), subscription)
                .is_err()
            {
                return error_frame(
                    &waiter.request_id,
                    &WorkspaceOpError {
                        code: "terminal_failed",
                        reason: "Workspace subscription unavailable".into(),
                    },
                );
            }
        }
        snapshot_frame(&waiter.request_id, snapshot)
    }
}

impl ReadKey {
    fn from_request(caller: &Caller, request: &Value) -> Result<Self, WorkspaceOpError> {
        if !matches!(
            request["type"].as_str(),
            Some(ATTACH_MESSAGE | SNAPSHOT_MESSAGE)
        ) {
            return Err(invalid("Unknown workspace read message"));
        }
        let fields = decode_read(request)?;
        let string = |name: &str| fields.get(name).and_then(Value::as_str).map(str::to_owned);
        let confined_project = match caller {
            Caller::BrowserConfined(scope) => Some(scope.project_id.clone()),
            _ => None,
        };
        let project_id = string("project_id");
        if let (Some(verified), Some(requested)) = (&confined_project, &project_id)
            && verified != requested
        {
            return Err(not_found());
        }
        let workspace = string("workspace");
        let sweep = fields
            .get("sweep_dead_panes")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        if confined_project.is_none() && !sweep && workspace.is_none() {
            return Err(invalid("Read-only snapshots require an explicit workspace"));
        }
        let selection = WorkspaceReadSelection {
            workspace,
            node: string("node"),
            project_id: confined_project.clone().or(project_id),
            sweep_dead_panes: confined_project.is_none() && sweep,
        };
        Ok(Self {
            selection,
            confined_project,
        })
    }
}

impl WorkspaceReadSnapshot {
    fn is_visible(&self, project: &str, project_default: bool) -> bool {
        let Some(workspace_id) = self.workspace["id"].as_str() else {
            return false;
        };
        let owner = self.workspace["default_project_id"].as_str();
        if (project_default || self.tabs.is_empty()) && owner != Some(project) {
            return false;
        }
        for field in ["default_project_id", "focused_project_id"] {
            if !self.workspace[field].is_null() && self.workspace[field].as_str() != Some(project) {
                return false;
            }
        }
        let mut tabs = HashSet::new();
        for tab in &self.tabs {
            let Some(id) = tab["id"].as_str() else {
                return false;
            };
            if tab["workspace_id"].as_str() != Some(workspace_id)
                || tab["project_id"].as_str() != Some(project)
                || !tabs.insert(id)
            {
                return false;
            }
        }
        if !self.workspace["focused_tab_id"].is_null()
            && !self.workspace["focused_tab_id"]
                .as_str()
                .is_some_and(|id| tabs.contains(id))
        {
            return false;
        }
        self.panes
            .iter()
            .all(|pane| pane["tab_id"].as_str().is_some_and(|id| tabs.contains(id)))
    }
}

fn snapshot_frame(
    request_id: &Value,
    result: &Result<WorkspaceReadSnapshot, WorkspaceOpError>,
) -> WsFrame {
    match result {
        Ok(snapshot) => WsFrame::Text(json!({"type":"workspace_snapshot","request_id":request_id,"workspace":snapshot.workspace,"tabs":snapshot.tabs,"panes":snapshot.panes,"snapshot":snapshot.watermark}).to_string()),
        Err(error) => error_frame(request_id, error),
    }
}

fn error_frame(request_id: &Value, error: &WorkspaceOpError) -> WsFrame {
    WsFrame::Text(json!({"type":"workspace_error","request_id":request_id,"code":error.code,"reason":error.reason}).to_string())
}

fn not_found() -> WorkspaceOpError {
    WorkspaceOpError {
        code: "not_found",
        reason: "Workspace not found".into(),
    }
}

fn invalid(reason: &str) -> WorkspaceOpError {
    WorkspaceOpError {
        code: "invalid_op",
        reason: reason.to_owned(),
    }
}
