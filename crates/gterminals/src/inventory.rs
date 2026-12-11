//! Query and result types shared by terminal inventory routes.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use gobby_core::{admission::Caller, family::FamilyContext};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::repository::{Backend, State, Terminal};
use crate::ws::{Locator, TerminalLease};
use crate::ws_protocol::{Page, WsProtocolError, inventory_item, isoformat, list_cursor};

pub const DEFAULT_STATES: [State; 2] = [State::Pending, State::Live];
pub const ALL_STATES: [State; 4] = [State::Pending, State::Live, State::Exited, State::Orphaned];

pub fn parse_state(state: &str) -> Option<State> {
    ALL_STATES.into_iter().find(|item| item.as_str() == state)
}

/// A machine-scoped page. `projects: None` selects all projects on that machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InventoryQuery {
    pub machine: Uuid,
    pub projects: Option<Vec<Uuid>>,
    pub states: Vec<State>,
    pub backend: Option<Backend>,
    pub before: Option<(DateTime<Utc>, Uuid)>,
    pub limit: usize,
}

#[derive(Debug, Default)]
pub struct InventoryPage {
    pub rows: Vec<Terminal>,
    pub has_more: bool,
}

#[derive(Debug, Default, serde::Deserialize)]
pub struct InventoryMetadata {
    #[serde(skip)]
    pub locator: Option<Locator>,
    pub command: Option<String>,
    pub cwd: Option<String>,
}

pub async fn owned_machine(
    context: &FamilyContext,
    lease: &TerminalLease,
    caller: &Caller,
) -> Result<Uuid, &'static str> {
    let id = tokio::fs::read_to_string(context.home().join("machine_id"))
        .await
        .map_err(|_| "machine_identity_unavailable")?;
    let machine = Uuid::parse_str(id.trim()).map_err(|_| "machine_identity_unavailable")?;
    crate::ws::require_machine_owned(lease.effects().as_ref(), caller, machine).await?;
    Ok(machine)
}

/// The project a caller is held to, `None` for one held to no project. A terminal is
/// reachable, by inventory, detail or attach, only inside this project (D106).
pub fn confined_project(caller: &Caller) -> Option<&str> {
    match caller {
        Caller::BrowserConfined(confinement) => Some(&confinement.project_id),
        Caller::Agent(claims) | Caller::AgentRenewal(claims) => Some(&claims.project_id),
        // Machine ownership already refuses the last three at attach: none is bound to
        // a user, and none comes from a terminal socket.
        Caller::ApiKey { .. }
        | Caller::BreakGlass
        | Caller::Browser { .. }
        | Caller::RuntimeGrant(_)
        | Caller::Internal { .. }
        | Caller::DaemonOwned { .. } => None,
    }
}

/// Whether `caller` may reach a terminal of `project`: any project for a caller held to
/// none, otherwise exactly its own.
pub fn project_visible(caller: &Caller, project: Uuid) -> bool {
    confined_project(caller).is_none_or(|claim| Uuid::parse_str(claim) == Ok(project))
}

/// Both transports share item fields, cursors and the encoded page byte limit.
pub async fn encode_page(
    lease: Option<&TerminalLease>,
    page: &InventoryPage,
    snapshot: Option<&Value>,
    envelope: &Map<String, Value>,
    http: bool,
) -> Result<Value, WsProtocolError> {
    let mut items = Vec::with_capacity(page.rows.len());
    if let Some(lease) = lease {
        let mut metadata = metadata(lease, &page.rows).await;
        for row in &page.rows {
            items.push(
                encode_item(
                    lease,
                    row,
                    metadata.remove(&row.id).unwrap_or_default(),
                    http,
                )
                .await,
            );
        }
    }
    let item_cursors: Vec<_> = page.rows.iter().map(list_cursor).collect();
    Page {
        items: &items,
        next_cursor: item_cursors
            .last()
            .filter(|_| page.has_more)
            .map(String::as_str),
        snapshot,
        item_cursors: &item_cursors,
        envelope,
    }
    .encode()
}

pub async fn item(lease: &TerminalLease, row: &Terminal, http: bool) -> Value {
    let mut metadata = metadata(lease, std::slice::from_ref(row)).await;
    encode_item(
        lease,
        row,
        metadata.remove(&row.id).unwrap_or_default(),
        http,
    )
    .await
}

async fn metadata(lease: &TerminalLease, rows: &[Terminal]) -> HashMap<Uuid, InventoryMetadata> {
    if rows.is_empty() {
        return HashMap::new();
    }
    lease.effects().inventory_metadata(rows).await
}

async fn encode_item(
    lease: &TerminalLease,
    row: &Terminal,
    metadata: InventoryMetadata,
    http: bool,
) -> Value {
    let mut item = inventory_item(row, lease.registry().holder_info(row).await);
    let shell = row
        .process
        .as_ref()
        .and_then(|process| process["shell"].as_str())
        .filter(|shell| !shell.is_empty());
    item.insert(
        "command".into(),
        json!(metadata.command.as_deref().or(shell)),
    );
    item.insert("cwd".into(), json!(metadata.cwd));
    if http {
        let attach = metadata.locator.and_then(|locator| {
            Some(json!({
                "backend": "native",
                "frame_host_epoch": locator.host_epoch,
                "host_terminal_id": locator.host_terminal_id?,
                "host_socket": locator.frame_socket,
                "socket_path": null,
                "pane_id": null,
                "server_pid": null,
                "server_start_time": null,
            }))
        });
        item.insert("id".into(), json!(row.id));
        item.insert("created_at".into(), json!(isoformat(&row.created_at)));
        item.insert("attach".into(), json!(attach));
    }
    Value::Object(item)
}
