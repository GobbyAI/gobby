//! Project resolution from admitted machine and owning row reads.

use std::path::{Component, Path, PathBuf};

use gobby_core::{hook_ledger::EpochScope, route_family::BoxFut};
use gobby_workflows::{engine::driver::PassProject, event::HookEvent};
use serde_json::Value;
use uuid::Uuid;

use super::DispatchError;
use crate::sessions::preparation::{CachedProjectSession, SessionCandidate};

const GLOBAL_PROJECT_ID: &str = "00000000-0000-0000-0000-000000000002";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectSession {
    pub machine_id: Option<String>,
    pub project_id: Option<String>,
    /// The validated registration-cache row, when returned by the cache read.
    pub cached_candidate: Option<SessionCandidate>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectCheckout {
    pub root_path: String,
    pub project_id: String,
}

/// The owner supplies rows or a typed failure; these reads do not grant authority.
/// Bindings must map every genuine row-read failure to `DispatchError::ProjectUnavailable`.
/// An absent binding remains `DispatchError::SeamUnavailable`; only candidate
/// lookup failures fall through, while final resolver failures propagate.
pub trait ProjectReads: Send + Sync {
    fn by_session_id<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFut<'a, Result<Option<ProjectSession>, DispatchError>>;
    fn cached_session<'a>(
        &'a self,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<Option<ProjectSession>, DispatchError>>;
    fn active_session<'a>(
        &'a self,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<Option<ProjectSession>, DispatchError>>;
    fn recover_session<'a>(
        &'a self,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<Option<ProjectSession>, DispatchError>>;
    fn checkouts<'a>(
        &'a self,
        machine_id: &'a str,
    ) -> BoxFut<'a, Result<Vec<ProjectCheckout>, DispatchError>>;
    fn current_context(&self) -> BoxFut<'_, Result<Option<String>, DispatchError>>;
    fn local_project<'a>(
        &'a self,
        cwd: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<String>, DispatchError>>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProjectSource {
    Explicit,
    PlatformSession,
    TerminalContext,
    ExistingSession,
    CurrentContext,
    ContractProbe,
    Cwd,
    Skipped,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectResolution {
    pub project: PassProject,
    pub source: ProjectSource,
    pub cached_session: Option<CachedProjectSession>,
}

pub fn resolve_project<'a>(
    event: &'a mut HookEvent,
    scope: EpochScope,
    hub_machine: &'a str,
    reads: &'a dyn ProjectReads,
) -> BoxFut<'a, Result<ProjectResolution, DispatchError>> {
    Box::pin(async move {
        let machine = match scope {
            EpochScope::Local => hub_machine.to_owned(),
            EpochScope::Remote(machine) => machine.to_string(),
        };
        if matches!(scope, EpochScope::Remote(_)) {
            event.project_id = None;
            event.data.remove("project_id");
        } else if let Some(project) = nonempty(event.project_id.as_deref())
            .or_else(|| nonempty(event.data.get("project_id").and_then(Value::as_str)))
        {
            let project = project.to_owned();
            return apply(event, Some(project), ProjectSource::Explicit);
        }
        let candidates = [
            (
                ProjectSource::PlatformSession,
                nonempty(
                    event
                        .metadata
                        .get("_platform_session_id")
                        .and_then(Value::as_str),
                ),
            ),
            (
                ProjectSource::TerminalContext,
                nonempty(
                    event
                        .data
                        .get("terminal_context")
                        .and_then(|context| context.get("gobby_session_id"))
                        .and_then(Value::as_str),
                ),
            ),
        ];
        let mut resolved = None;
        for (source, hint) in candidates {
            if let Some(hint) = hint
                && let Some(project) = bound_project(
                    reads.by_session_id(hint).await,
                    &machine,
                    "Failed to resolve hook session",
                )?
            {
                resolved = Some((project, source));
                break;
            }
        }
        if let Some((project, source)) = resolved {
            return apply(event, Some(project), source);
        }
        if !event.session_id.is_empty() {
            if let Some((project, candidate)) = bound_project_row(
                reads.cached_session(event).await,
                &machine,
                "Failed to read hook session cache",
            )? {
                let mut resolved = apply(event, Some(project), ProjectSource::ExistingSession)?;
                if let PassProject::Project(project_id) = resolved.project {
                    resolved.cached_session = candidate.map(|candidate| CachedProjectSession {
                        project_id,
                        candidate,
                    });
                }
                return Ok(resolved);
            }
            if let Some(project) = bound_project(
                reads.active_session(event).await,
                &machine,
                "Failed active hook session lookup",
            )? {
                return apply(event, Some(project), ProjectSource::ExistingSession);
            }
            if let Some(project) = bound_project(
                reads.recover_session(event).await,
                &machine,
                "Failed hook session recovery",
            )? {
                return apply(event, Some(project), ProjectSource::ExistingSession);
            }
        }
        let cwd = nonempty(event.cwd.as_deref())
            .or_else(|| nonempty(event.data.get("cwd").and_then(Value::as_str)));
        let root = cwd.is_some_and(|cwd| {
            let path = Path::new(cwd);
            path.is_absolute() && path.parent().is_none()
        });
        if matches!(scope, EpochScope::Remote(_)) {
            if root {
                return apply(event, None, ProjectSource::Skipped);
            }
            let rows = reads.checkouts(&machine).await?;
            let matched = cwd.and_then(|cwd| {
                let target = lexical_path(cwd);
                rows.into_iter()
                    .filter_map(|row| {
                        let root = lexical_path(&row.root_path);
                        let depth = root.components().count();
                        (depth > 0 && target.starts_with(&root)).then_some((depth, row.project_id))
                    })
                    .reduce(|best, candidate| {
                        if candidate.0 > best.0 {
                            candidate
                        } else {
                            best
                        }
                    })
                    .map(|(_, project)| project)
            });
            return match matched {
                Some(project) => apply(event, Some(project), ProjectSource::Cwd),
                None => Err(DispatchError::NodeCheckoutUnavailable {
                    machine_id: machine,
                }),
            };
        }
        if cwd.is_some_and(is_contract_probe_cwd) {
            return apply(
                event,
                Some(GLOBAL_PROJECT_ID.to_owned()),
                ProjectSource::ContractProbe,
            );
        }
        if root {
            let project = reads.current_context().await?;
            let source = if project.is_some() {
                ProjectSource::CurrentContext
            } else {
                ProjectSource::Skipped
            };
            return apply(event, project, source);
        }
        let project = reads.local_project(cwd).await?;
        apply(event, project, ProjectSource::Cwd)
    })
}

fn is_contract_probe_cwd(cwd: &str) -> bool {
    let path = Path::new(cwd);
    path.is_absolute()
        && path.components().any(|part| part.as_os_str() == "tmp")
        && path.components().any(|part| {
            part.as_os_str()
                .to_str()
                .is_some_and(|part| part.starts_with("gobby-contract-probe-"))
        })
}

fn nonempty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn bound_project(
    read: Result<Option<ProjectSession>, DispatchError>,
    machine: &str,
    failure_message: &str,
) -> Result<Option<String>, DispatchError> {
    Ok(bound_project_row(read, machine, failure_message)?.map(|(project, _)| project))
}

fn bound_project_row(
    read: Result<Option<ProjectSession>, DispatchError>,
    machine: &str,
    failure_message: &str,
) -> Result<Option<(String, Option<SessionCandidate>)>, DispatchError> {
    let row = match read {
        Ok(Some(row)) => row,
        Ok(None) => return Ok(None),
        Err(DispatchError::ProjectUnavailable { .. }) => {
            tracing::debug!("{failure_message}");
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    if machine.is_empty() || row.machine_id.as_deref() != Some(machine) {
        return Ok(None);
    }
    Ok(row
        .project_id
        .filter(|project| !project.is_empty())
        .map(|project| (project, row.cached_candidate)))
}

fn apply(
    event: &mut HookEvent,
    project: Option<String>,
    source: ProjectSource,
) -> Result<ProjectResolution, DispatchError> {
    let project = project
        .map(|project| {
            project
                .parse()
                .map(|id| (id, project))
                .map_err(|_| DispatchError::ProjectUnavailable {
                    reason: "invalid resolved project id".into(),
                })
        })
        .transpose()?;
    let project = match project {
        Some((id, project)) => set_project(event, id, project),
        None => {
            event.project_id = None;
            event.data.remove("project_id");
            PassProject::GlobalOnly
        }
    };
    Ok(ProjectResolution {
        project,
        source,
        cached_session: None,
    })
}

pub(super) fn pin_project(event: &mut HookEvent, project: Uuid) -> PassProject {
    set_project(event, project, project.to_string())
}

fn set_project(event: &mut HookEvent, project: Uuid, text: String) -> PassProject {
    event
        .data
        .insert("project_id".into(), Value::String(text.clone()));
    event.project_id = Some(text);
    PassProject::Project(project)
}

/// Lexical path normalization only; remote paths never touch the hub filesystem.
fn lexical_path(value: &str) -> PathBuf {
    let mut path = PathBuf::new();
    for component in Path::new(value).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(path.components().next_back(), Some(Component::Normal(_))) {
                    path.pop();
                } else if !path.has_root() {
                    path.push(component);
                }
            }
            component => path.push(component),
        }
    }
    path
}
