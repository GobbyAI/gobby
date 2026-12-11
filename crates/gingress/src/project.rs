//! Hook project resolution, in the order of Python's `resolve_hook_project_context`.
//!
//! The admitted delivery's machine binds every step: a node payload never names the
//! project or the machine a session row must belong to.

use std::path::{Component, Path};

use gobby_core::hook_ledger::EpochScope;
use gobby_core::project::{GLOBAL_PROJECT_ID, PERSONAL_PROJECT_ID};
use gobby_core::route_family::BoxFut;
use gobby_workflows::event::HookEvent;
use serde_json::Value;
use uuid::Uuid;

use crate::cwd_marker_checkout::CwdMarker;
use crate::project_checkouts::CheckoutRow;

/// The parts of a session row resolution reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnedRow {
    pub project_id: Option<String>,
    pub machine_id: Option<String>,
}

/// Which step chose the project; Python's `HookProjectResolution.source`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProjectSource {
    Explicit,
    PlatformSession,
    TerminalContext,
    ExistingSession,
    ContractProbe,
    CurrentContext,
    Cwd,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Resolution {
    Project {
        id: String,
        source: ProjectSource,
        /// The hub cwd marker that named the project; only a hub `Cwd` resolution has
        /// one, and only it registers a checkout.
        marker: Option<CwdMarker>,
    },
    Skipped {
        reason: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProjectError {
    /// No checkout row of the node's machine encloses the cwd.
    NoCheckoutRow { machine: Uuid },
    /// A hub read failed; resolution fails closed.
    ReadUnavailable(String),
    /// The hub cwd has no project metadata.
    NoProjectJson(String),
}

impl std::fmt::Display for ProjectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoCheckoutRow { machine } => write!(
                f,
                "checkout_read_unavailable: no_checkout_row (machine {machine})"
            ),
            Self::ReadUnavailable(cause) => write!(f, "project read unavailable: {cause}"),
            Self::NoProjectJson(cwd) => write!(
                f,
                "No .gobby/project.json found in {cwd}. Run 'gobby init' in your project directory first."
            ),
        }
    }
}

/// The hub reads resolution needs. Session lookups answer `None` on a failed read,
/// as Python's do; the checkout read and the cwd read fail closed.
pub trait HookProjectReads: Sync {
    /// A session row by Gobby session id.
    fn session<'a>(&'a self, session_id: &'a str) -> BoxFut<'a, Option<OwnedRow>>;
    /// The cached row for a CLI session id and source.
    fn cached_session<'a>(
        &'a self,
        external_id: &'a str,
        source: &'a str,
    ) -> BoxFut<'a, Option<OwnedRow>>;
    /// The active row for a CLI session id and source.
    fn active_session<'a>(
        &'a self,
        external_id: &'a str,
        source: &'a str,
    ) -> BoxFut<'a, Option<OwnedRow>>;
    /// The recovered row for a CLI session id across projects.
    fn recover_session<'a>(
        &'a self,
        external_id: &'a str,
        source: &'a str,
    ) -> BoxFut<'a, Option<OwnedRow>>;
    /// Every checkout root `machine` registered, ordered by root path.
    fn checkout_rows(&self, machine: Uuid) -> BoxFut<'_, Result<Vec<CheckoutRow>, ProjectError>>;
    /// The daemon's own current project, for an unusable hub cwd.
    fn current_context(&self) -> Option<String>;
    /// The project a hub cwd's metadata names.
    fn cwd_project(&self, cwd: &str) -> Result<CwdMarker, ProjectError>;
}

/// Resolve the project of an admitted hook event and write it onto the event.
pub async fn resolve_hook_project(
    event: &mut HookEvent,
    scope: EpochScope,
    hub_machine: &str,
    reads: &dyn HookProjectReads,
) -> Result<Resolution, ProjectError> {
    let (machine, node) = match scope {
        EpochScope::Local => (hub_machine.to_owned(), None),
        EpochScope::Remote(id) => (id.to_string(), Some(id)),
    };
    if node.is_some() {
        // A node's claimed project is untrusted: drop it so no later reader sees it.
        event.project_id = None;
        event.data.remove("project_id");
    }
    let explicit = nonempty(event.project_id.as_deref())
        .or_else(|| nonempty(event.data.get("project_id").and_then(Value::as_str)))
        .map(str::to_owned);
    if let Some(id) = explicit {
        return Ok(apply(event, id, ProjectSource::Explicit));
    }

    for (source, session_id) in candidate_session_ids(event) {
        if let Some(id) = bound_project(reads.session(&session_id).await, &machine) {
            return Ok(apply(event, id, source));
        }
    }

    if !event.session_id.is_empty() {
        let external = event.session_id.clone();
        let source = event.source.as_str();
        let existing = match bound_project(reads.cached_session(&external, source).await, &machine)
        {
            Some(id) => Some(id),
            None => match bound_project(reads.active_session(&external, source).await, &machine) {
                Some(id) => Some(id),
                None => bound_project(reads.recover_session(&external, source).await, &machine),
            },
        };
        if let Some(id) = existing {
            return Ok(apply(event, id, ProjectSource::ExistingSession));
        }
    }

    let cwd = nonempty(event.cwd.as_deref())
        .or_else(|| nonempty(event.data.get("cwd").and_then(Value::as_str)))
        .map(str::to_owned);
    // Node events never reach the hub's probe shortcut or its disk markers.
    if let Some(node) = node {
        return node_cwd_project(event, reads, node, cwd.as_deref()).await;
    }
    let cwd = cwd.as_deref();
    if is_contract_probe_cwd(cwd) {
        return Ok(apply(
            event,
            GLOBAL_PROJECT_ID.to_owned(),
            ProjectSource::ContractProbe,
        ));
    }
    if let Some(unusable) = cwd.filter(|cwd| is_unusable_cwd(cwd)) {
        return Ok(match reads.current_context().filter(|id| !id.is_empty()) {
            Some(id) => apply(event, id, ProjectSource::CurrentContext),
            None => skipped(unusable),
        });
    }
    let Some(cwd) = cwd else {
        return Ok(apply(
            event,
            PERSONAL_PROJECT_ID.to_owned(),
            ProjectSource::Cwd,
        ));
    };
    let marker = reads.cwd_project(cwd)?;
    bind(event, &marker.id);
    Ok(Resolution::Project {
        id: marker.id.clone(),
        source: ProjectSource::Cwd,
        marker: Some(marker),
    })
}

/// Map a node cwd to the innermost checkout row of the node that encloses it.
async fn node_cwd_project(
    event: &mut HookEvent,
    reads: &dyn HookProjectReads,
    node: Uuid,
    cwd: Option<&str>,
) -> Result<Resolution, ProjectError> {
    if let Some(unusable) = cwd.filter(|cwd| is_unusable_cwd(cwd)) {
        return Ok(skipped(unusable));
    }
    let rows = reads.checkout_rows(node).await?;
    let target = cwd.map(path_parts).unwrap_or_default();
    // The longest enclosing root wins; a tie keeps the first row in root order.
    let mut innermost: Option<(usize, String)> = None;
    for row in rows {
        let root = path_parts(&row.root_path);
        let longer = innermost
            .as_ref()
            .is_none_or(|(length, _)| root.len() > *length);
        if !root.is_empty() && target.starts_with(&root) && longer {
            innermost = Some((root.len(), row.project_id));
        }
    }
    match innermost {
        Some((_, id)) => Ok(apply(event, id, ProjectSource::Cwd)),
        None => Err(ProjectError::NoCheckoutRow { machine: node }),
    }
}

fn candidate_session_ids(event: &HookEvent) -> Vec<(ProjectSource, String)> {
    let platform = event
        .metadata
        .get("_platform_session_id")
        .and_then(Value::as_str);
    let terminal = event
        .data
        .get("terminal_context")
        .and_then(|context| context.get("gobby_session_id"))
        .and_then(Value::as_str);
    [
        (ProjectSource::PlatformSession, platform),
        (ProjectSource::TerminalContext, terminal),
    ]
    .into_iter()
    .filter_map(|(source, id)| nonempty(id).map(|id| (source, id.to_owned())))
    .collect()
}

/// A row's project, only when the row belongs to the admitted machine.
fn bound_project(row: Option<OwnedRow>, machine: &str) -> Option<String> {
    row.filter(|row| !machine.is_empty() && row.machine_id.as_deref() == Some(machine))
        .and_then(|row| row.project_id)
        .filter(|id| !id.is_empty())
}

fn apply(event: &mut HookEvent, id: String, source: ProjectSource) -> Resolution {
    bind(event, &id);
    Resolution::Project {
        id,
        source,
        marker: None,
    }
}

/// Python's `apply_project_id_to_event`.
fn bind(event: &mut HookEvent, id: &str) {
    event.project_id = Some(id.to_owned());
    event
        .data
        .insert("project_id".to_owned(), Value::String(id.to_owned()));
}

fn skipped(cwd: &str) -> Resolution {
    Resolution::Skipped {
        reason: format!("unusable hook cwd: {cwd}"),
    }
}

fn nonempty(value: Option<&str>) -> Option<&str> {
    value.filter(|value| !value.is_empty())
}

/// A filesystem root is a runtime artifact, never a project (Python `is_unusable_hook_cwd`).
fn is_unusable_cwd(cwd: &str) -> bool {
    let path = Path::new(cwd);
    path.is_absolute() && path.parent().is_none()
}

/// Python `is_hook_contract_probe_cwd`.
fn is_contract_probe_cwd(cwd: Option<&str>) -> bool {
    let Some(path) = cwd.map(Path::new).filter(|path| path.is_absolute()) else {
        return false;
    };
    let normal = || {
        path.components().filter_map(|component| match component {
            Component::Normal(part) => part.to_str(),
            _ => None,
        })
    };
    normal().any(|part| part == "tmp")
        && normal().any(|part| part.starts_with("gobby-contract-probe-"))
}

/// Python `PurePath(os.path.normpath(path)).parts` on POSIX, lexically: `.`, empty and
/// repeated separators drop, `..` removes its parent and stays at the root.
fn path_parts(path: &str) -> Vec<&str> {
    let absolute = path.starts_with('/');
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." if parts.last().is_some_and(|last| *last != "..") => {
                parts.pop();
            }
            ".." if absolute => {}
            _ => parts.push(part),
        }
    }
    if absolute {
        parts.insert(0, "/");
    }
    parts
}
