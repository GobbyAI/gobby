//! The rows the workspace, tab and pane operations change
//! (`src/gobby/terminals/workspace_ops.py`). The service sweeps before one, publishes after it and
//! then kills the terminals a close leaves.

use std::collections::BTreeSet;

use serde::Serialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::layout::Axis;
use super::mcp::pane_text;
use super::model::{Error, ExpectedPanes, LayoutChange, Tab, Workspace, python_repr};
use super::occupancy::{self, Scope, SpawnOwners};
use super::read_store::WorkspaceReadStore;
use super::read_sweep::WorkspaceReadSweeper;
use super::repository::{self, rows};
use super::ws::{WorkspaceOpError, WorkspaceOperation};
use super::{ops, snapshot};
use crate::repository::{self as terminals, State, Terminal};

/// One event an operation announces; its tabs name the project it is published for.
pub struct WorkspaceChange {
    pub kind: &'static str,
    pub workspace_id: Uuid,
    pub workspace: Value,
    pub tabs: Vec<Value>,
    pub panes: Vec<Value>,
}

/// The rows an operation answers.
pub enum WorkspaceReply {
    /// One row, and the name a tool gives it.
    Row(&'static str, Value),
    Rows(Value),
}

impl WorkspaceReply {
    pub fn into_socket(self) -> Value {
        match self {
            Self::Row(_, rows) | Self::Rows(rows) => rows,
        }
    }

    /// A tool names a pane's unset role as null; the socket leaves it out.
    pub fn into_tool(self) -> Value {
        let mut reply = match self {
            Self::Row(name, row) => json!({name: row}),
            Self::Rows(rows) => rows,
        };
        for (name, rows) in reply.as_object_mut().into_iter().flatten() {
            let panes = match name.as_str() {
                "pane" => std::slice::from_mut(rows),
                "panes" | "removed_panes" => rows
                    .as_array_mut()
                    .map(Vec::as_mut_slice)
                    .unwrap_or_default(),
                _ => continue,
            };
            for pane in panes.iter_mut().filter_map(Value::as_object_mut) {
                pane.entry("role").or_insert(Value::Null);
            }
        }
        reply
    }
}

pub struct WorkspaceOutcome {
    pub reply: WorkspaceReply,
    pub changes: Vec<WorkspaceChange>,
    /// The workspace to sweep after the changes: a create has none to sweep before.
    pub sweep: Option<Uuid>,
    /// The terminals a close left behind, to kill once its changes are announced.
    pub doomed: Vec<Terminal>,
}

/// A close before any row changes: the panes it read and every terminal it will kill, owned and
/// adopted alike.
pub struct WorkspaceClosing {
    name: &'static str,
    home: Uuid,
    id: Uuid,
    expected: ExpectedPanes,
    doomed: Vec<Terminal>,
}

impl WorkspaceClosing {
    pub fn doomed(&self) -> &[Terminal] {
        &self.doomed
    }
}

impl WorkspaceOutcome {
    fn new(reply: WorkspaceReply, changes: Vec<WorkspaceChange>) -> Self {
        Self {
            reply,
            changes,
            sweep: None,
            doomed: vec![],
        }
    }

    fn workspace(kind: &'static str, workspace: &Workspace) -> Result<Self, Error> {
        let row = encode(workspace)?;
        let mut change = WorkspaceChange::new(kind, workspace.id, vec![], vec![]);
        change.workspace = row.clone();
        Ok(Self::new(
            WorkspaceReply::Row("workspace", row),
            vec![change],
        ))
    }

    fn tab(kind: &'static str, tab: &Tab) -> Result<Self, Error> {
        let row = encode(tab)?;
        let change = WorkspaceChange::new(kind, tab.workspace_id, vec![row.clone()], vec![]);
        Ok(Self::new(WorkspaceReply::Row("tab", row), vec![change]))
    }

    fn focus(
        kind: &'static str,
        (workspace, tab): &(Workspace, Option<Tab>),
    ) -> Result<Self, Error> {
        let row = encode(workspace)?;
        let tabs = encode_all(tab.iter())?;
        let reply = WorkspaceReply::Rows(json!([row, tabs.first()]));
        let mut change = WorkspaceChange::new(kind, workspace.id, tabs, vec![]);
        change.workspace = row;
        Ok(Self::new(reply, vec![change]))
    }
}

impl WorkspaceChange {
    fn new(kind: &'static str, workspace_id: Uuid, tabs: Vec<Value>, panes: Vec<Value>) -> Self {
        Self {
            kind,
            workspace_id,
            workspace: Value::Null,
            tabs,
            panes,
        }
    }
}

impl WorkspaceReadStore {
    /// The workspace to sweep before `request`, or none for a create. Another node's rows are
    /// refused here, before any sweep.
    pub async fn entry(
        &self,
        request: &WorkspaceOperation,
    ) -> Result<Option<Uuid>, WorkspaceOpError> {
        let fields = &request.arguments;
        let named = match request.name {
            "workspace.create" => return Ok(None),
            "tab.rebalance" if text(fields, "workspace").is_some() => "workspace",
            "workspace.rename"
            | "workspace.set_focus_hints"
            | "workspace.select"
            | "workspace.close"
            | "tab.reorder" => "workspace",
            "tab.rename" | "tab.move" | "tab.rebalance" | "tab.close" => "tab",
            "pane.swap" | "pane.move" | "pane.resize" | "pane.rename" | "pane.close" => "pane",
            _ => return Err(WorkspaceOpError::unavailable()),
        };
        let target = self
            .target(pane_text(fields, named)?, text(fields, "node"))
            .await?;
        Ok(Some(target.workspace.id))
    }

    /// The rename that fits what `ref` names.
    pub async fn rename_operation(
        &self,
        request: &WorkspaceOperation,
    ) -> Result<WorkspaceOperation, WorkspaceOpError> {
        let fields = &request.arguments;
        let node = text(fields, "node");
        let named = self.locate(pane_text(fields, "ref")?, node).await?;
        let (name, item, value) = if named.pane.is_some() {
            ("pane.rename", "pane", "label")
        } else if named.tab.is_some() {
            ("tab.rename", "tab", "title")
        } else if text(fields, "name").is_some() {
            ("workspace.rename", "workspace", "name")
        } else {
            return Err(Error::InvalidOp("A workspace rename needs a name".into()).into());
        };
        let arguments = [
            (item, json!(text(fields, "ref"))),
            (value, json!(text(fields, "name"))),
            ("node", json!(node)),
        ];
        Ok(WorkspaceOperation {
            name,
            arguments: arguments
                .map(|(name, value)| (name.to_owned(), value))
                .into_iter()
                .collect(),
        })
    }

    async fn workspace(
        &self,
        reference: &str,
        node: Option<&str>,
    ) -> Result<Workspace, WorkspaceOpError> {
        Ok(self
            .target(reference, node)
            .await?
            .into_workspace(reference)?)
    }

    async fn tab(&self, reference: &str, node: Option<&str>) -> Result<Tab, WorkspaceOpError> {
        Ok(self.target(reference, node).await?.into_tab(reference)?)
    }

    /// The pane a `pane.close` names.
    pub async fn closing_pane(
        &self,
        request: &WorkspaceOperation,
    ) -> Result<Uuid, WorkspaceOpError> {
        let fields = &request.arguments;
        self.pane_id(pane_text(fields, "pane")?, text(fields, "node"))
            .await
    }

    async fn pane_id(&self, reference: &str, node: Option<&str>) -> Result<Uuid, WorkspaceOpError> {
        Ok(self.target(reference, node).await?.into_pane(reference)?.id)
    }
}

impl<O: SpawnOwners> WorkspaceReadSweeper<O> {
    /// Changes the rows `request` names.
    pub async fn apply(
        &self,
        store: &WorkspaceReadStore,
        request: &WorkspaceOperation,
    ) -> Result<WorkspaceOutcome, WorkspaceOpError> {
        let (pool, owners) = (self.pool.as_ref(), &self.owners);
        let fields = &request.arguments;
        let node = text(fields, "node");
        Ok(match request.name {
            "workspace.create" => {
                store.require_local_node(node, false).await?;
                let (workspace, created) =
                    repository::create(pool, store.machine, text(fields, "name")).await?;
                let mut outcome = WorkspaceOutcome::workspace("workspace.created", &workspace)?;
                if !created {
                    outcome.changes.clear();
                }
                outcome.sweep = Some(workspace.id);
                outcome
            }
            "workspace.rename" => {
                let workspace = store
                    .workspace(pane_text(fields, "workspace")?, node)
                    .await?;
                let renamed =
                    rows::rename_workspace(pool, workspace.id, pane_text(fields, "name")?).await?;
                WorkspaceOutcome::workspace("workspace.renamed", &renamed)?
            }
            "workspace.set_focus_hints" => {
                let workspace = store
                    .workspace(pane_text(fields, "workspace")?, node)
                    .await?;
                let tab = match text(fields, "tab") {
                    Some(tab) => Some(store.tab(tab, node).await?.id),
                    None => None,
                };
                let pane = match text(fields, "pane") {
                    Some(pane) => Some(store.pane_id(pane, node).await?),
                    None => None,
                };
                let project = text(fields, "project_id").map(uuid).transpose()?;
                let focused =
                    repository::set_focus_hints(pool, workspace.id, project, tab, pane).await?;
                WorkspaceOutcome::focus("focus_hints", &focused)?
            }
            "workspace.select" => {
                let workspace = store
                    .workspace(pane_text(fields, "workspace")?, node)
                    .await?;
                let tab = store.tab(pane_text(fields, "tab")?, node).await?;
                let focused = match text(fields, "pane") {
                    Some(pane) => {
                        let pane = store.pane_id(pane, node).await?;
                        repository::set_focus_hints(
                            pool,
                            workspace.id,
                            Some(tab.project_id),
                            Some(tab.id),
                            Some(pane),
                        )
                        .await?
                    }
                    None => repository::select(pool, workspace.id, tab.id).await?,
                };
                WorkspaceOutcome::focus("focus_requested", &focused)?
            }
            "tab.rename" => {
                let tab = store.tab(pane_text(fields, "tab")?, node).await?;
                let renamed = rows::rename_tab(pool, tab.id, text(fields, "title")).await?;
                WorkspaceOutcome::tab("tab.renamed", &renamed)?
            }
            "tab.move" => {
                let tab = store.tab(pane_text(fields, "tab")?, node).await?;
                let destination = match text(fields, "workspace") {
                    Some(workspace) => store.workspace(workspace, node).await?.id,
                    None => tab.workspace_id,
                };
                let position = integer(fields, "position").unwrap_or_default();
                let change = ops::move_tab(pool, owners, tab.id, destination, position).await?;
                let mut outcome = moved_tabs(destination, &change)?;
                if destination != tab.workspace_id {
                    let moved = encode_all(change.tabs.iter().filter(|row| row.id == tab.id))?;
                    outcome.changes.push(WorkspaceChange::new(
                        "tab.moved",
                        tab.workspace_id,
                        moved,
                        vec![],
                    ));
                }
                outcome
            }
            "tab.reorder" => {
                let workspace = store
                    .workspace(pane_text(fields, "workspace")?, node)
                    .await?;
                let order = fields["order"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(uuid)
                    .collect::<Result<Vec<_>, _>>()?;
                let change = repository::reorder_tabs(pool, workspace.id, &order).await?;
                moved_tabs(workspace.id, &change)?
            }
            "tab.rebalance" => {
                let named = pane_text(fields, "tab")?;
                let tab = match text(fields, "workspace") {
                    Some(workspace) => titled_tab(store, workspace, node, named).await?,
                    None => store.tab(named, node).await?.id,
                };
                let balanced = ops::rebalance(
                    pool,
                    owners,
                    tab,
                    integer(fields, "columns").unwrap_or(80),
                    integer(fields, "rows"),
                    text(fields, "arrangement").unwrap_or("balanced"),
                )
                .await?;
                WorkspaceOutcome::tab("pane.resized", &balanced)?
            }
            "pane.swap" => {
                let first = store.pane_id(pane_text(fields, "pane")?, node).await?;
                let second = store.pane_id(pane_text(fields, "other")?, node).await?;
                let tab = ops::swap(pool, owners, first, second).await?;
                WorkspaceOutcome::tab("pane.swapped", &tab)?
            }
            "pane.move" => self.move_pane(store, fields, node).await?,
            "pane.resize" => {
                let pane = store.pane_id(pane_text(fields, "pane")?, node).await?;
                let ratio = &fields["ratio"];
                // No whole number is a ratio, and Python names one without a fraction.
                if ratio.is_i64() || ratio.is_u64() {
                    return Err(rows::invalid_ratio(ratio).into());
                }
                let ratio = ratio.as_f64().unwrap_or(f64::NAN);
                WorkspaceOutcome::tab("pane.resized", &rows::resize_pane(pool, pane, ratio).await?)?
            }
            "pane.rename" => {
                let reference = pane_text(fields, "pane")?;
                let target = store.target(reference, node).await?;
                let workspace = target.workspace.id;
                let pane = target.into_pane(reference)?.id;
                let renamed = encode(&rows::rename_pane(pool, pane, text(fields, "label")).await?)?;
                let change =
                    WorkspaceChange::new("pane.renamed", workspace, vec![], vec![renamed.clone()]);
                WorkspaceOutcome::new(WorkspaceReply::Row("pane", renamed), vec![change])
            }
            _ => return Err(WorkspaceOpError::unavailable()),
        })
    }

    /// Reads what `request` closes. The caller checks its access to every doomed terminal before it
    /// hands the result to [`Self::close`].
    pub async fn closing(
        &self,
        store: &WorkspaceReadStore,
        request: &WorkspaceOperation,
    ) -> Result<WorkspaceClosing, WorkspaceOpError> {
        let (fields, name) = (&request.arguments, request.name);
        let node = text(fields, "node");
        let (home, id, expected) = match name {
            "workspace.close" => {
                let id = store
                    .workspace(pane_text(fields, "workspace")?, node)
                    .await?
                    .id;
                (
                    id,
                    id,
                    occupancy::read_panes(&self.pool, Scope::Workspace(id)).await?,
                )
            }
            "tab.close" => {
                let tab = store.tab(pane_text(fields, "tab")?, node).await?;
                let expected = occupancy::read_panes(&self.pool, Scope::Tab(tab.id)).await?;
                (tab.workspace_id, tab.id, expected)
            }
            "pane.close" => {
                let reference = pane_text(fields, "pane")?;
                let target = store.target(reference, node).await?;
                let home = target.workspace.id;
                let id = target.into_pane(reference)?.id;
                (
                    home,
                    id,
                    occupancy::read_panes(&self.pool, Scope::Panes(&[id])).await?,
                )
            }
            _ => return Err(WorkspaceOpError::unavailable()),
        };
        let doomed = self
            .pool
            .transaction(None, async |tx| -> Result<_, Error> {
                // A refusal names the first terminal in this order. The terminals come from
                // `expected`, which the delete compares with the rows again.
                let panes: Vec<Uuid> = expected.keys().copied().collect();
                let ordered = tx
                    .query(
                        "SELECT p.id FROM workspace_panes p
                         JOIN workspace_tabs t ON t.id = p.tab_id
                         WHERE p.id = ANY($1) ORDER BY t.position, t.ref, p.ref",
                        &[&panes],
                    )
                    .await?;
                let mut doomed = Vec::new();
                for row in ordered {
                    let pane: Uuid = row.get(0);
                    if let Some(id) = expected[&pane]
                        && let Some(terminal) = terminals::get(tx, id).await?
                        && terminal.state != State::Exited
                    {
                        doomed.push(terminal);
                    }
                }
                Ok(doomed)
            })
            .await?;
        Ok(WorkspaceClosing {
            name,
            home,
            id,
            expected,
            doomed,
        })
    }

    /// Deletes the panes that were read, or nothing when one of them changed since.
    pub async fn close(
        &self,
        closing: WorkspaceClosing,
    ) -> Result<WorkspaceOutcome, WorkspaceOpError> {
        let (pool, owners) = (self.pool.as_ref(), &self.owners);
        let (home, id, expected) = (closing.home, closing.id, &closing.expected);
        let mut outcome = match closing.name {
            "workspace.close" => {
                let closed = ops::close_workspace(pool, owners, id, expected).await?;
                WorkspaceOutcome::workspace("workspace.closed", &closed)?
            }
            "tab.close" => {
                let change = ops::close_tab(pool, owners, id, expected).await?;
                let tabs = encode_all(change.removed_tabs.iter())?;
                let panes = encode_all(change.removed_panes.iter())?;
                let closed = WorkspaceChange::new("tab.closed", home, tabs, panes);
                WorkspaceOutcome::new(WorkspaceReply::Rows(encode(&change)?), vec![closed])
            }
            _ => {
                let change = ops::remove_pane(pool, owners, id, expected).await?;
                let tabs = encode_all(change.tabs.iter())?;
                let panes = encode_all(change.removed_panes.iter())?;
                let mut changes = vec![WorkspaceChange::new("pane.removed", home, tabs, panes)];
                if !change.removed_tabs.is_empty() {
                    let tabs = encode_all(change.removed_tabs.iter())?;
                    changes.push(WorkspaceChange::new("tab.removed", home, tabs, vec![]));
                }
                WorkspaceOutcome::new(WorkspaceReply::Rows(encode(&change)?), changes)
            }
        };
        outcome.doomed = closing.doomed;
        Ok(outcome)
    }

    /// Whether a spawn owner holds `terminal`, or cannot say.
    pub async fn in_doubt(&self, terminal: Uuid) -> bool {
        let asked = BTreeSet::from([terminal]);
        occupancy::subset(self.owners.terminal_spawns_in_doubt(&[terminal]), &asked)
            .await
            .map_or(true, |held| !held.is_empty())
    }

    /// Keeps a live terminal whose kill was not proven listed as orphaned.
    pub async fn kill_failed(&self, terminal: &Terminal) -> Result<(), WorkspaceOpError> {
        self.pool
            .transaction(None, async |tx| -> Result<_, Error> {
                Ok(terminals::mark_kill_failed_in(tx, terminal).await?)
            })
            .await?;
        Ok(())
    }

    async fn move_pane(
        &self,
        store: &WorkspaceReadStore,
        fields: &Map<String, Value>,
        node: Option<&str>,
    ) -> Result<WorkspaceOutcome, WorkspaceOpError> {
        let reference = pane_text(fields, "pane")?;
        let target = store.target(reference, node).await?;
        let source = target.workspace.id;
        let project = target.tab.as_ref().map(|tab| tab.project_id);
        let pane = target.into_pane(reference)?.id;
        let destination = store.tab(pane_text(fields, "tab")?, node).await?;
        if Some(destination.project_id) != project {
            return Err(WorkspaceOpError {
                code: "invalid_move",
                reason: "destination belongs to another project".into(),
            });
        }
        let beside = match text(fields, "beside") {
            Some(beside) => Some(store.pane_id(beside, node).await?),
            None => None,
        };
        let axis = Axis::try_from(text(fields, "axis").unwrap_or("horizontal"))?;
        let change =
            ops::move_pane(&self.pool, &self.owners, pane, destination.id, beside, axis).await?;
        let mut homes = vec![destination.workspace_id];
        if source != destination.workspace_id {
            homes.push(source);
        }
        // Each workspace hears its own tabs, and both hear which pane moved.
        let mut changes = Vec::with_capacity(homes.len() + 1);
        for home in homes {
            changes.push(WorkspaceChange::new(
                "pane.moved",
                home,
                encode_all(change.tabs.iter().filter(|tab| tab.workspace_id == home))?,
                encode_all(change.panes.iter())?,
            ));
        }
        if !change.removed_tabs.is_empty() {
            changes.push(WorkspaceChange::new(
                "tab.removed",
                source,
                encode_all(change.removed_tabs.iter())?,
                vec![],
            ));
        }
        Ok(WorkspaceOutcome::new(
            WorkspaceReply::Rows(encode(&change)?),
            changes,
        ))
    }
}

/// The one tab of `workspace` titled `title`.
async fn titled_tab(
    store: &WorkspaceReadStore,
    workspace: &str,
    node: Option<&str>,
    title: &str,
) -> Result<Uuid, WorkspaceOpError> {
    let found = store.workspace(workspace, node).await?;
    let tabs: Vec<Uuid> = snapshot::read(&store.pool, store.machine, found.id)
        .await?
        .tabs
        .iter()
        .filter(|tab| tab.title.as_deref() == Some(title))
        .map(|tab| tab.id)
        .collect();
    match tabs.as_slice() {
        [tab] => Ok(*tab),
        _ => Err(Error::InvalidRef(
            format!(
                "Workspace {} needs exactly one tab titled {}; {} tabs have that title",
                python_repr(workspace),
                python_repr(title),
                tabs.len()
            )
            .into(),
        )
        .into()),
    }
}

fn moved_tabs(workspace: Uuid, change: &LayoutChange) -> Result<WorkspaceOutcome, Error> {
    let moved = WorkspaceChange::new(
        "tab.moved",
        workspace,
        encode_all(change.tabs.iter())?,
        vec![],
    );
    Ok(WorkspaceOutcome::new(
        WorkspaceReply::Rows(encode(change)?),
        vec![moved],
    ))
}

fn encode(row: &impl Serialize) -> Result<Value, Error> {
    Ok(serde_json::to_value(row)?)
}

fn encode_all<'a, T: Serialize + 'a>(
    rows: impl Iterator<Item = &'a T>,
) -> Result<Vec<Value>, Error> {
    rows.map(encode).collect()
}

fn text<'a>(fields: &'a Map<String, Value>, name: &str) -> Option<&'a str> {
    fields.get(name).and_then(Value::as_str)
}

/// A JSON integer, held at the range of `i64`.
fn integer(fields: &Map<String, Value>, name: &str) -> Option<i64> {
    let value = fields.get(name)?;
    value
        .as_i64()
        .or_else(|| value.as_f64().map(|value| value as i64))
}

fn uuid(value: &str) -> Result<Uuid, Error> {
    // workspaces.py:79–83
    value
        .trim()
        .parse()
        .map_err(|_| Error::InvalidRef(format!("{} is not a uuid", python_repr(value)).into()))
}
