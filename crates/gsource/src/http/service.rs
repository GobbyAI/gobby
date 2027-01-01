//! Source-control dispatch after the front door has authenticated the caller.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{Method, Response, StatusCode, header};
use gobby_core::admission::{self, Admission, Caller, query_pairs};
use serde_json::{Value, json};
use uuid::Uuid;

use super::admission::{BRANCH_PREFIX, BRANCHES, CHECKOUT, COMMITS_SUFFIX, DIFF, STATUS};
use super::branch_checkout;
use super::resolve::Checkouts;
use crate::{
    RemoteGitStatus, StatusDispatcher, StatusPort, StatusScope, StatusTarget, WorkspaceCounts,
    get_diff, list_branch_commits, list_branches,
};

/// The hub's live node channel, supplied by the daemon's listener state.
pub trait NodeStatus: Sync {
    fn node_connected(&self, machine: Uuid) -> bool;
    fn node_status(
        &self,
        scope: StatusScope,
        checkout: &Path,
        timeout: Duration,
    ) -> impl Future<Output = Option<RemoteGitStatus>> + Send;
}

type Answer = (StatusCode, Value);

fn unavailable() -> Answer {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"detail": "Session manager not available"}),
    )
}

pub(crate) async fn serve(
    checkouts: &Checkouts,
    dispatcher: &StatusDispatcher,
    nodes: &impl NodeStatus,
    parts: Parts,
    request_body: Body,
) -> Response<Body> {
    let (status, body) = dispatch(checkouts, dispatcher, nodes, &parts, request_body).await;
    let mut response = Response::new(Body::from(body.to_string()));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/json"),
    );
    response
}

async fn dispatch(
    checkouts: &Checkouts,
    dispatcher: &StatusDispatcher,
    nodes: &impl NodeStatus,
    parts: &Parts,
    body: Body,
) -> Answer {
    let Admission::Admitted(caller) = admission::of(parts) else {
        return unavailable();
    };
    let Ok(local) = Uuid::parse_str(&checkouts.machine_id) else {
        return unavailable();
    };
    let query = query_pairs(parts.uri.query().unwrap_or_default());
    let selector = |name: &str| {
        query
            .iter()
            .rev()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    };
    let path = parts.uri.path();
    if super::admission::is_merge_operator(&parts.method, path) {
        return super::operator_merge::serve(checkouts, local, caller, parts, body).await;
    }
    let project = selector("project_id").filter(|value| !value.is_empty());
    let project_id = project.and_then(|id| Uuid::parse_str(id).ok());
    let machine = if path == STATUS {
        selector("machine_id").filter(|value| !value.is_empty())
    } else {
        None
    };
    let machine_id = machine.and_then(|id| Uuid::parse_str(id).ok());
    if machine.is_some() && machine_id.is_none() {
        return machine_refusal("machine_not_found");
    }
    let port = RequestPort {
        checkouts,
        local,
        caller,
        nodes,
        unresolved_project: project.is_some() && project_id.is_none(),
    };
    if parts.method == Method::POST && path == CHECKOUT {
        let branch = match branch_checkout::read_branch(body).await {
            Ok(branch) => branch,
            Err(error) => return error,
        };
        let project = match port.local_project(project_id).await {
            Ok(Some(project)) => project,
            Ok(None) => return branch_checkout::missing_repository(),
            Err(error) => return error,
        };
        return match port.checkout(local, Some(project)).await {
            Ok(Some(root)) => {
                branch_checkout::switch(&checkouts.pool, local, project, &root, &branch).await
            }
            Ok(None) => branch_checkout::missing_repository(),
            Err(error) => error,
        };
    }
    if path == STATUS {
        return dispatcher.get_status(&port, machine_id, project_id).await;
    }
    let checkout = match port.local_checkout(project_id).await {
        Ok(checkout) => checkout,
        Err(error) => return error,
    };
    let root = checkout.as_deref();
    match path {
        BRANCHES => {
            let Some(ids) = port
                .worktree_ids(project_id.filter(|_| root.is_some()))
                .await
            else {
                return unavailable();
            };
            list_branches(root, &ids).await
        }
        DIFF => get_diff(root, selector("base"), selector("head")).await,
        _ => {
            let Some(branch) = path
                .strip_prefix(BRANCH_PREFIX)
                .and_then(|name| name.strip_suffix(COMMITS_SUFFIX))
            else {
                return (StatusCode::NOT_FOUND, json!({"detail": "Not Found"}));
            };
            // The front door has already decoded the path and refused ambiguous separators.
            list_branch_commits(root, branch, selector("limit")).await
        }
    }
}

fn machine_refusal(code: &str) -> Answer {
    (
        StatusCode::FORBIDDEN,
        json!({"success": false, "error": code, "error_code": code, "stage": "none"}),
    )
}

struct RequestPort<'a, N> {
    checkouts: &'a Checkouts,
    local: Uuid,
    caller: &'a Caller,
    nodes: &'a N,
    // A malformed, explicit selector must never select the default checkout or all workspaces.
    unresolved_project: bool,
}

impl<N> RequestPort<'_, N> {
    async fn admit_machine(&self, machine: Uuid) -> Result<(), Answer> {
        let user = match self.caller {
            Caller::BreakGlass => return Ok(()),
            Caller::ApiKey { user_id, .. } | Caller::Browser { user_id } => user_id,
            Caller::BrowserConfined(claims) => &claims.user_id,
            _ => return Err(machine_refusal("machine_not_owned")),
        };
        let client = self.checkouts.pool.get().await.map_err(|_| unavailable())?;
        let row = client
            .query_opt(
                "SELECT owner_user_id::text FROM machines WHERE id = $1",
                &[&machine],
            )
            .await
            .map_err(|_| unavailable())?
            .ok_or_else(|| machine_refusal("machine_not_found"))?;
        let owner: Option<String> = row.try_get(0).map_err(|_| unavailable())?;
        if owner.as_deref() != Some(user.as_str()) {
            return Err(machine_refusal("machine_not_owned"));
        }
        Ok(())
    }

    async fn local_checkout(&self, project: Option<Uuid>) -> Result<Option<PathBuf>, Answer> {
        self.checkout(self.local, self.local_project(project).await?)
            .await
    }

    async fn local_project(&self, project: Option<Uuid>) -> Result<Option<Uuid>, Answer> {
        if self.unresolved_project {
            return Ok(None);
        }
        Ok(match project {
            Some(id) => Some(id),
            None => self
                .checkouts
                .first_local_project()
                .await
                .map_err(|_| unavailable())?
                .map(|id| Uuid::parse_str(&id))
                .transpose()
                .map_err(|_| unavailable())?,
        })
    }

    async fn checkout(
        &self,
        machine: Uuid,
        project: Option<Uuid>,
    ) -> Result<Option<PathBuf>, Answer> {
        let Some(project) = project else {
            return Ok(None);
        };
        let client = self.checkouts.pool.get().await.map_err(|_| unavailable())?;
        let row = client
            .query_opt(
                "SELECT c.root_path FROM projects p LEFT JOIN project_checkouts c
             ON c.project_id = p.id AND c.machine_id = $1
             WHERE p.id = $2 AND p.id NOT IN (
               '00000000-0000-0000-0000-000000000000',
               '00000000-0000-0000-0000-000000000001',
               '00000000-0000-0000-0000-000000000002',
               '00000000-0000-0000-0000-000000060887')",
                &[&machine, &project],
            )
            .await
            .map_err(|_| unavailable())?;
        let Some(row) = row else {
            return Ok(None);
        };
        let root: Option<String> = row.try_get(0).map_err(|_| unavailable())?;
        if machine == self.local && root.is_none() {
            return Err((
                StatusCode::CONFLICT,
                json!({"detail": {
                    "error": "CheckoutNotFoundError",
                    "message": format!("no checkout for machine {machine} project {project}")
                }}),
            ));
        }
        Ok(root.map(PathBuf::from))
    }

    async fn worktree_ids(&self, project: Option<Uuid>) -> Option<HashMap<String, Uuid>> {
        let Some(project) = project else {
            return Some(HashMap::new());
        };
        let client = self.checkouts.pool.get().await.ok()?;
        let rows = client
            .query(
                "SELECT branch_name, id FROM worktrees
             WHERE machine_id = $1 AND project_id = $2 AND branch_name IS NOT NULL",
                &[&self.local, &project],
            )
            .await
            .ok()?;
        rows.into_iter()
            .map(|row| Some((row.try_get(0).ok()?, row.try_get(1).ok()?)))
            .collect()
    }
}

impl<N: NodeStatus> StatusPort for RequestPort<'_, N> {
    async fn resolve_admitted(
        &self,
        machine_id: Option<Uuid>,
        project_id: Option<Uuid>,
    ) -> StatusTarget {
        let machine = machine_id.unwrap_or(self.local);
        let scope = StatusScope {
            machine_id: machine,
            project_id,
        };
        let refused = |(status, body)| StatusTarget::Refused { status, body };
        if let Err(error) = self.admit_machine(machine).await {
            return refused(error);
        }
        if machine == self.local {
            return match self.local_checkout(project_id).await {
                Ok(checkout) => StatusTarget::Local { scope, checkout },
                Err(error) => refused(error),
            };
        }
        if self.unresolved_project {
            return refused((
                StatusCode::NOT_FOUND,
                json!({"detail": "checkout_unresolved"}),
            ));
        }
        match self.checkout(machine, project_id).await {
            Err(error) => refused(error),
            Ok(checkout) => StatusTarget::Remote { scope, checkout },
        }
    }

    async fn workspace_counts(&self, scope: StatusScope) -> Option<WorkspaceCounts> {
        if self.unresolved_project {
            return Some(WorkspaceCounts::default());
        }
        let client = self.checkouts.pool.get().await.ok()?;
        let row = client
            .query_one(
                "SELECT
                (SELECT least(count(*), 50) FROM worktrees
                 WHERE machine_id = $1 AND ($2::uuid IS NULL OR project_id = $2)),
                (SELECT least(count(*), 50) FROM clones
                 WHERE machine_id = $1 AND ($2::uuid IS NULL OR project_id = $2)
                 AND status != 'cleanup')",
                &[&scope.machine_id, &scope.project_id],
            )
            .await
            .ok()?;
        Some(WorkspaceCounts {
            worktrees: usize::try_from(row.try_get::<_, i64>(0).ok()?).ok()?,
            clones: usize::try_from(row.try_get::<_, i64>(1).ok()?).ok()?,
        })
    }

    async fn connected(&self, machine_id: Uuid) -> bool {
        self.nodes.node_connected(machine_id)
    }

    async fn remote_git_status(
        &self,
        scope: StatusScope,
        checkout: &Path,
        timeout: Duration,
    ) -> Option<RemoteGitStatus> {
        self.nodes.node_status(scope, checkout, timeout).await
    }
}
