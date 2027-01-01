//! Shared queries for the dormant checkout read handlers.

mod detail;
mod operator;
pub(crate) use detail::{ROW as WORKTREE_ROW, qualified};

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use gobby_core::{
    admission::Caller,
    domain_error::{DomainError, DomainErrorClass},
    family::FamilyContext,
    files_home::{FilesHomeError, held_folder::HeldFolder},
    machine::read_machine_id_from_home,
    postgres_pool::Pool,
};
use gobby_sessions::refs::{resolve_session_ref, resolve_session_ref_in_project};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{checkout_attribution::resolve_task, checkout_gate::Principal, deletion::Kind};

pub(crate) const WORKTREES: &str = "/api/source-control/worktrees";
pub(crate) const WORKTREE_STATS: &str = "/api/source-control/worktrees/stats";
pub(crate) const OPERATOR_WORKTREES: &str = "/api/source-control/worktrees/operator";
pub(crate) const OPERATOR_CLAIM_SESSION: &str =
    "/api/source-control/worktrees/operator/claim-session";
pub(crate) const CLONES: &str = "/api/source-control/clones";

#[derive(Clone, Copy)]
enum Read {
    Get,
    List,
    ByTask,
    Stats,
    Stale,
}

fn operation(server: &str, tool: &str) -> Option<(Kind, Read)> {
    Some(match (server, tool) {
        ("gobby-worktrees", "get_worktree") => (Kind::Worktree, Read::Get),
        ("gobby-worktrees", "list_worktrees") => (Kind::Worktree, Read::List),
        ("gobby-worktrees", "get_worktree_by_task") => (Kind::Worktree, Read::ByTask),
        ("gobby-worktrees", "get_worktree_stats") => (Kind::Worktree, Read::Stats),
        ("gobby-worktrees", "detect_stale_worktrees") => (Kind::Worktree, Read::Stale),
        ("gobby-clones", "get_clone") => (Kind::Clone, Read::Get),
        ("gobby-clones", "list_clones") => (Kind::Clone, Read::List),
        ("gobby-clones", "get_clone_by_task") => (Kind::Clone, Read::ByTask),
        ("gobby-clones", "get_clone_stats") => (Kind::Clone, Read::Stats),
        ("gobby-clones", "detect_stale_clones") => (Kind::Clone, Read::Stale),
        _ => return None,
    })
}

fn table(kind: Kind) -> &'static str {
    match kind {
        Kind::Worktree => "worktrees",
        Kind::Clone => "clones",
    }
}

fn invalid(message: impl Into<String>) -> DomainError {
    DomainError::new(DomainErrorClass::Validation, message)
}

fn failure(message: impl Into<String>) -> Value {
    json!({"success":false,"error":message.into()})
}

fn optional_uuid(value: Option<&str>) -> Result<Option<Uuid>, DomainError> {
    value
        .map(|value| {
            value
                .parse()
                .map_err(|_| invalid("Invalid checkout identifier"))
        })
        .transpose()
}

struct Reader<'a> {
    pool: Arc<Pool>,
    home: &'a Path,
    local: Uuid,
    owner: Option<Uuid>,
    confined_project: Option<Uuid>,
}

impl<'a> Reader<'a> {
    fn new(ctx: &'a FamilyContext, principal: &Principal) -> Result<Self, DomainError> {
        let unavailable = || {
            DomainError::new(
                DomainErrorClass::Unavailable,
                "Checkout storage not available",
            )
        };
        let pool = ctx.serve_pool().ok_or_else(unavailable)?;
        let local = read_machine_id_from_home(ctx.home())
            .ok()
            .and_then(|id| id.parse().ok())
            .ok_or_else(unavailable)?;
        let (owner, confined_project) = match principal {
            Principal::Owner(user) => (Some(*user), None),
            Principal::Unbound => (None, None),
            Principal::Route(caller) => Self::route(caller)?,
        };
        Ok(Self {
            pool,
            home: ctx.home(),
            local,
            owner,
            confined_project,
        })
    }

    /// A route caller's user and confining project.
    fn route(caller: &Caller) -> Result<(Option<Uuid>, Option<Uuid>), DomainError> {
        Ok(match caller {
            Caller::ApiKey { user_id, .. } | Caller::Browser { user_id } => (
                Some(
                    user_id
                        .parse()
                        .map_err(|_| machine_refused("machine_not_owned"))?,
                ),
                None,
            ),
            Caller::BrowserConfined(scope) => (
                Some(
                    scope
                        .user_id
                        .parse()
                        .map_err(|_| machine_refused("machine_not_owned"))?,
                ),
                Some(
                    scope
                        .project_id
                        .parse()
                        .map_err(|_| machine_refused("machine_not_owned"))?,
                ),
            ),
            Caller::BreakGlass => (None, None),
            _ => return Err(machine_refused("machine_not_owned")),
        })
    }

    fn project(&self, project: Option<Uuid>) -> Result<Option<Uuid>, DomainError> {
        if let Some(scope) = self.confined_project {
            if project.is_some_and(|project| project != scope) {
                return Err(DomainError::new(
                    DomainErrorClass::Forbidden,
                    "Browser project mismatch",
                ));
            }
            return Ok(Some(scope));
        }
        Ok(project)
    }

    async fn machine(&self, requested: Option<&str>) -> Result<Uuid, DomainError> {
        let id = optional_uuid(requested)
            .map_err(|_| machine_refused("machine_not_found"))?
            .unwrap_or(self.local);
        let connection = self.pool.get().await.map_err(DomainError::internal)?;
        let machine = connection
            .query_opt("SELECT owner_user_id FROM machines WHERE id=$1", &[&id])
            .await
            .map_err(DomainError::internal)?
            .ok_or_else(|| machine_refused("machine_not_found"))?;
        if self.owner.is_some() && machine.get::<_, Option<Uuid>>(0) != self.owner {
            return Err(machine_refused("machine_not_owned"));
        }
        Ok(id)
    }

    async fn list(
        &self,
        kind: Kind,
        project: Option<Uuid>,
        machine: Uuid,
        status: Option<&str>,
        session: Option<Uuid>,
        limit: Option<i64>,
    ) -> Result<Vec<Value>, DomainError> {
        let table = table(kind);
        let conn = self.pool.get().await.map_err(DomainError::internal)?;
        let rows = conn.query(
            &format!("SELECT to_jsonb(c) - 'base_commit_sha' - 'cleanup_target_branch'
                FROM {table} c WHERE machine_id=$1 AND ($2::uuid IS NULL OR project_id=$2) AND ($3::text IS NULL OR status=$3) AND ($4::uuid IS NULL OR agent_session_id=$4) AND ($6::uuid IS NULL OR EXISTS (SELECT 1 FROM machines m WHERE m.id=$1 AND m.owner_user_id=$6)) ORDER BY created_at DESC, id LIMIT $5"),
            &[&machine, &project, &status, &session, &limit, &self.owner],
        ).await.map_err(DomainError::internal)?;
        Ok(rows.into_iter().map(|row| row.get(0)).collect())
    }

    /// Counts per status; no project matches no row. Python leaves `cleanup` clones out.
    async fn counts(&self, kind: Kind, project: Option<Uuid>) -> Result<Value, DomainError> {
        let table = table(kind);
        let live = match kind {
            Kind::Worktree => "",
            Kind::Clone => "AND status<>'cleanup'",
        };
        let conn = self.pool.get().await.map_err(DomainError::internal)?;
        Ok(conn.query_one(
            &format!("SELECT COALESCE(jsonb_object_agg(status, total), '{{}}'::jsonb) FROM (SELECT status, count(*) AS total FROM {table} WHERE project_id=$1 AND machine_id=$2 AND status IS NOT NULL {live} AND ($3::uuid IS NULL OR EXISTS (SELECT 1 FROM machines m WHERE m.id=$2 AND m.owner_user_id=$3)) GROUP BY status) c"),
            &[&project, &self.local, &self.owner],
        ).await.map_err(DomainError::internal)?.get(0))
    }

    /// Idle checkouts; no project matches no row.
    async fn stale(
        &self,
        kind: Kind,
        project: Option<Uuid>,
        hours: i64,
        limit: i64,
    ) -> Result<Vec<Value>, DomainError> {
        let table = table(kind);
        let (activity, syncing) = match kind {
            Kind::Worktree => ("COALESCE(last_activity_at, updated_at)", false),
            Kind::Clone => ("updated_at", true),
        };
        let cutoff = chrono::TimeDelta::try_hours(hours)
            .and_then(|delta| chrono::Utc::now().checked_sub_signed(delta))
            .ok_or_else(|| invalid("Invalid hours value"))?;
        let conn = self.pool.get().await.map_err(DomainError::internal)?;
        let rows = conn.query(
            &format!("SELECT to_jsonb(c) FROM {table} c WHERE project_id=$1 AND machine_id=$2 AND agent_session_id IS NULL AND (status='active' OR ($3 AND status='syncing')) AND {activity} < $4 AND ($6::uuid IS NULL OR EXISTS (SELECT 1 FROM machines m WHERE m.id=$2 AND m.owner_user_id=$6)) ORDER BY {activity}, id LIMIT $5"),
            &[&project, &self.local, &syncing, &cutoff, &limit, &self.owner],
        ).await.map_err(DomainError::internal)?;
        Ok(rows.into_iter().map(|row| row.get(0)).collect())
    }

    /// Python reads a clone by id or task across projects; only a confined caller's own
    /// project narrows it.
    async fn get_clone(&self, id: &str) -> Result<Option<Value>, DomainError> {
        let Ok(id) = id.parse::<Uuid>() else {
            return Ok(None);
        };
        let conn = self.pool.get().await.map_err(DomainError::internal)?;
        Ok(conn.query_opt(
            "SELECT to_jsonb(c) FROM clones c JOIN machines m ON m.id=c.machine_id WHERE ($1::uuid IS NULL OR c.project_id=$1) AND c.id=$2 AND ($3::uuid IS NULL OR m.owner_user_id=$3)",
            &[&self.confined_project, &id, &self.owner],
        ).await.map_err(DomainError::internal)?.map(|row| row.get(0)))
    }

    async fn clone_by_task(&self, task: Uuid) -> Result<Option<Value>, DomainError> {
        let conn = self.pool.get().await.map_err(DomainError::internal)?;
        Ok(conn.query_opt(
            "SELECT to_jsonb(c) FROM clones c WHERE ($1::uuid IS NULL OR c.project_id=$1) AND c.machine_id=$2 AND c.task_id=$3 AND ($4::uuid IS NULL OR EXISTS (SELECT 1 FROM machines m WHERE m.id=$2 AND m.owner_user_id=$4)) ORDER BY c.created_at DESC,c.id LIMIT 1",
            &[&self.confined_project, &self.local, &task, &self.owner],
        ).await.map_err(DomainError::internal)?.map(|row| row.get(0)))
    }

    /// Python's task reference, a `#N` in the context project. The inner error is its text.
    async fn task(
        &self,
        project: Option<Uuid>,
        reference: &str,
    ) -> Result<Result<Uuid, String>, DomainError> {
        self.pool
            .transaction(None, async |tx| match self.confined_project {
                Some(scope) => resolve_task(tx, reference, scope, true).await,
                None => crate::checkout_create::resolve(tx, reference, project).await,
            })
            .await
            .map_err(DomainError::internal)
    }

    /// Python's session reference, a `#N` in the context project. The inner error is its text.
    async fn session(
        &self,
        project: Option<Uuid>,
        reference: &str,
    ) -> Result<Result<Uuid, String>, DomainError> {
        let project = self.confined_project.or(project);
        let found = self
            .pool
            .transaction(None, async |tx| match self.confined_project {
                Some(scope) => resolve_session_ref_in_project(tx, reference, scope).await,
                None => resolve_session_ref(tx, reference, project).await,
            })
            .await
            .map_err(DomainError::internal)?;
        Ok(found.or_python_error(reference, project))
    }

    async fn project_path(&self, path: &str) -> Result<Uuid, DomainError> {
        let denied = || invalid("Could not resolve project ID");
        if !absolute_without_parent(Path::new(path)) {
            return Err(denied());
        }
        let project = self.project_at_path(path).await?.ok_or_else(denied)?;
        let candidate = PathBuf::from(path);
        let resolved = tokio::task::spawn_blocking(move || candidate.canonicalize())
            .await
            .map_err(DomainError::internal)?
            .map_err(|_| denied())?;
        let resolved = resolved.to_str().ok_or_else(denied)?;
        if self.project_at_path(resolved).await? != Some(project) {
            return Err(denied());
        }
        Ok(project)
    }

    async fn project_at_path(&self, path: &str) -> Result<Option<Uuid>, DomainError> {
        let conn = self.pool.get().await.map_err(DomainError::internal)?;
        let rows = conn.query(
            "WITH roots AS (
                 SELECT project_id, root_path AS root FROM project_checkouts WHERE machine_id=$1
                 UNION ALL SELECT project_id, worktree_path FROM worktrees WHERE machine_id=$1
                 UNION ALL SELECT project_id, clone_path FROM clones WHERE machine_id=$1
             ), matching AS (
                 SELECT project_id, length(root) AS depth FROM roots
                 WHERE (root=$2 OR starts_with($2, root || '/'))
             )
             SELECT DISTINCT project_id FROM matching
             WHERE depth=(SELECT max(depth) FROM matching)
               AND EXISTS (SELECT 1 FROM machines WHERE id=$1 AND ($3::uuid IS NULL OR owner_user_id=$3))
             LIMIT 2",
            &[&self.local, &path, &self.owner],
        ).await.map_err(DomainError::internal)?;
        let project: Option<Uuid> = match rows.as_slice() {
            [row] => Some(row.get(0)),
            _ => None,
        };
        Ok(project.filter(|&id| self.confined_project.is_none_or(|scope| scope == id)))
    }
}

fn machine_refused(code: &str) -> DomainError {
    DomainError::new(DomainErrorClass::Forbidden, code)
        .with_detail(json!({"error_code":code,"stage":"none"}))
}

pub(crate) fn pluck(row: &Value, keys: &[&str]) -> Value {
    Value::Object(
        keys.iter()
            .map(|&key| (key.to_owned(), row[key].clone()))
            .collect(),
    )
}

fn brief(kind: Kind, row: &Value) -> Value {
    match kind {
        Kind::Worktree => pluck(
            row,
            &[
                "id",
                "branch_name",
                "worktree_path",
                "status",
                "task_id",
                "agent_session_id",
                "created_at",
            ],
        ),
        Kind::Clone => pluck(
            row,
            &[
                "id",
                "machine_id",
                "branch_name",
                "clone_path",
                "status",
                "task_id",
                "agent_session_id",
                "created_at",
                "updated_at",
                "workspace_role",
            ],
        ),
    }
}

fn stale_row(kind: Kind, row: &Value) -> Value {
    let path = match kind {
        Kind::Worktree => "worktree_path",
        Kind::Clone => "clone_path",
    };
    pluck(row, &["id", "branch_name", path, "updated_at", "task_id"])
}

fn number(
    value: Option<&Value>,
    parameter: &str,
    default: i64,
    permit_string: bool,
) -> Result<i64, DomainError> {
    let Some(value) = value else {
        return Ok(default);
    };
    value
        .as_i64()
        .or_else(|| {
            if permit_string {
                value.as_str()?.trim().parse().ok()
            } else {
                None
            }
        })
        .ok_or_else(|| invalid(format!("Invalid {parameter} value: {value}")))
}

fn invalid_limit(kind: Kind, server: &str, tool: &str, limit: &Value) -> Value {
    let got = match limit {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::String(_) => "string",
        Value::Number(_) => "number",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    };
    let schema = match kind {
        Kind::Worktree => {
            json!({"type":"object","properties":{"status":{"type":"string"},"agent_session_id":{"type":"string"},"limit":{"type":"integer","default":50},"project_id":{"type":"string"},"project_path":{"type":"string"},"machine_id":{"type":"string"}},"required":[]})
        }
        Kind::Clone => {
            json!({"type":"object","properties":{"status":{"type":"string","description":"Filter by status","enum":["active","syncing","stale","merged","cleanup","deleting"]},"limit":{"type":"integer","description":"Maximum number of results","default":50},"machine_id":{"type":"string","description":"Machine whose clones to list. Omitted or this machine lists local rows; another machine lists its rows through the hub."}}})
        }
    };
    let validation_errors = json!([format!(
        "Invalid type for parameter 'limit': expected integer, got {got}"
    )]);
    json!({"success":false,"error":format!("Invalid arguments: {validation_errors}"),"error_code":"INVALID_ARGUMENTS","validation_errors":validation_errors,"server_name":server,"tool_name":tool,"hint":"Review the schema for the accepted arguments.","schema":schema})
}

pub(crate) fn is_http_path(path: &str) -> bool {
    matches!(
        path,
        WORKTREES | WORKTREE_STATS | OPERATOR_WORKTREES | OPERATOR_CLAIM_SESSION | CLONES
    )
}

pub(crate) async fn http(
    ctx: &FamilyContext,
    caller: &Caller,
    path: &str,
    query: Option<&str>,
) -> Result<Value, DomainError> {
    if matches!(path, OPERATOR_WORKTREES | OPERATOR_CLAIM_SESSION) {
        return operator::read(ctx, caller, path, query).await;
    }
    let mut project = None;
    let mut machine = None;
    let mut status = None;
    for (key, value) in form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
        match key.as_ref() {
            "project_id" => project = Some(value.into_owned()),
            "machine_id" => machine = Some(value.into_owned()),
            "status" => status = Some(value.into_owned()),
            _ => {}
        }
    }
    let reader = Reader::new(ctx, &Principal::Route(caller.clone()))?;
    let explicit_project = optional_uuid(project.as_deref().filter(|id| !id.is_empty()))?;
    let project = reader.project(explicit_project)?;
    if path == WORKTREE_STATS {
        let stats = if let Some(project) = explicit_project {
            reader.machine(None).await?;
            reader.counts(Kind::Worktree, Some(project)).await?
        } else {
            json!({})
        };
        return Ok(json!({"stats":stats}));
    }

    let kind = if path == WORKTREES {
        Kind::Worktree
    } else {
        Kind::Clone
    };
    let machine = reader.machine(machine.as_deref()).await?;
    let status = if matches!(kind, Kind::Worktree) {
        status.as_deref()
    } else {
        None
    };
    let mut rows = reader
        .list(kind, project, machine, status, None, None)
        .await?;
    if machine == reader.local && matches!(kind, Kind::Worktree) {
        let root = reader.home.join("worktrees");
        rows = tokio::task::spawn_blocking(move || {
            rows.retain(|row| {
                row["worktree_path"]
                    .as_str()
                    .and_then(|path| managed_path(&root, path))
                    .is_some()
            });
            rows
        })
        .await
        .map_err(DomainError::internal)?;
    }
    Ok(json!({(table(kind)):rows}))
}

/// The worktree a reference names among the rows `caller` may see.
pub(crate) async fn resolve_worktree(
    ctx: &FamilyContext,
    caller: &Principal,
    reference: &str,
) -> Result<Result<Uuid, String>, DomainError> {
    detail::resolve(&Reader::new(ctx, caller)?, reference).await
}

pub(crate) async fn mcp(
    ctx: &FamilyContext,
    project: Option<Uuid>,
    caller: &Principal,
    server: &str,
    tool: &str,
    arguments: &Value,
) -> Option<Result<Value, DomainError>> {
    let (kind, read) = operation(server, tool)?;
    Some(
        mcp_read(
            ctx,
            project,
            caller,
            (kind, read),
            (server, tool),
            arguments,
        )
        .await,
    )
}

async fn mcp_read(
    ctx: &FamilyContext,
    context_project: Option<Uuid>,
    caller: &Principal,
    (kind, read): (Kind, Read),
    (server, tool): (&str, &str),
    arguments: &Value,
) -> Result<Value, DomainError> {
    let reader = Reader::new(ctx, caller)?;
    let is_worktree = matches!(kind, Kind::Worktree);
    let project = if is_worktree && matches!(read, Read::List | Read::Stats | Read::Stale) {
        if let Some(explicit) = optional_uuid(arguments["project_id"].as_str())? {
            Some(explicit)
        } else if let Some(path) = arguments["project_path"]
            .as_str()
            .filter(|path| !path.is_empty())
        {
            match reader.project_path(path).await {
                Ok(selected) => Some(selected),
                Err(error) => return Ok(failure(error.message())),
            }
        } else {
            context_project
        }
    } else {
        context_project
    };
    let project = reader.project(project)?;
    match read {
        Read::Get if is_worktree => detail::get(&reader, arguments).await,
        Read::ByTask if is_worktree => detail::by_task(&reader, project, arguments).await,
        Read::Get => {
            let Some(id) = arguments["clone_id"].as_str() else {
                return Ok(failure("Missing or invalid clone_id"));
            };
            let Some(mut row) = reader.get_clone(id).await? else {
                return Ok(failure(format!("Clone not found: {id}")));
            };
            let local = row["machine_id"]
                .as_str()
                .and_then(|id| id.parse::<Uuid>().ok())
                == Some(reader.local);
            let exists = if let Some(path) = row["clone_path"].as_str().filter(|_| local) {
                let root = reader.home.join("clones");
                let path = path.to_owned();
                tokio::task::spawn_blocking(move || managed_clone_exists(&root, Path::new(&path)))
                    .await
                    .map_err(DomainError::internal)?
            } else {
                None
            };
            row["disk_exists"] = json!(exists);
            Ok(json!({"clone":row}))
        }
        Read::ByTask => {
            let Some(reference) = arguments["task_id"].as_str() else {
                return Ok(failure("Missing or invalid task_id"));
            };
            reader.machine(None).await?;
            let task = match reader.task(project, reference).await? {
                Ok(id) => id,
                Err(error) => return Ok(failure(error)),
            };
            Ok(json!({"clone":reader.clone_by_task(task).await?}))
        }
        Read::List => {
            let limit_value = arguments.get("limit");
            if let Some(value) = limit_value
                && !value.is_i64()
                && !(is_worktree && value.is_string())
            {
                return Ok(invalid_limit(kind, server, tool, value));
            }
            let limit = match number(limit_value, "limit", 50, is_worktree) {
                Ok(limit) if limit >= 0 => limit,
                Ok(_) => return Ok(failure("Invalid negative limit")),
                Err(error) => return Ok(failure(error.message())),
            };
            let machine = reader.machine(arguments["machine_id"].as_str()).await?;
            let session = match arguments["agent_session_id"]
                .as_str()
                .filter(|reference| is_worktree && !reference.is_empty())
            {
                // The explicit project filters the rows only; a `#N` is the caller's own.
                Some(reference) => match reader.session(context_project, reference).await? {
                    Ok(id) => Some(id),
                    Err(error) => return Ok(failure(error)),
                },
                None => None,
            };
            let rows = reader
                .list(
                    kind,
                    project,
                    machine,
                    arguments["status"].as_str(),
                    session,
                    Some(limit),
                )
                .await?;
            let rows: Vec<_> = rows.iter().map(|row| brief(kind, row)).collect();
            Ok(json!({(table(kind)):rows,"count":rows.len()}))
        }
        Read::Stats => {
            reader.machine(None).await?;
            let counts = reader.counts(kind, project).await?;
            let total: i64 = counts
                .as_object()
                .into_iter()
                .flat_map(|counts| counts.values())
                .filter_map(Value::as_i64)
                .sum();
            Ok(json!({"project_id":project,"counts":counts,"total":total}))
        }
        Read::Stale => {
            reader.machine(None).await?;
            let hours = match number(arguments.get("hours"), "hours", 24, true) {
                Ok(hours) => hours,
                Err(error) => return Ok(failure(error.message())),
            };
            let limit = match number(arguments.get("limit"), "limit", 50, true) {
                Ok(limit) if limit >= 0 => limit,
                Ok(_) => return Ok(failure("Invalid negative limit")),
                Err(error) => return Ok(failure(error.message())),
            };
            let rows = reader.stale(kind, project, hours, limit).await?;
            let rows: Vec<_> = rows.iter().map(|row| stale_row(kind, row)).collect();
            let key = match kind {
                Kind::Worktree => "stale_worktrees",
                Kind::Clone => "stale_clones",
            };
            Ok(json!({(key):rows,"count":rows.len(),"threshold_hours":hours}))
        }
    }
}

fn managed_path(root: &Path, path: &str) -> Option<PathBuf> {
    let path = Path::new(path);
    if !absolute_without_parent(path) || !path.starts_with(root) {
        return None;
    }
    let path = resolve_missing_tail(path)?;
    let root = resolve_missing_tail(root)?;
    (path != root && path.starts_with(root)).then_some(path)
}

fn managed_clone_exists(root: &Path, path: &Path) -> Option<bool> {
    use std::path::Component;

    if !absolute_without_parent(path) {
        return None;
    }
    let relative = path.strip_prefix(root).ok()?;
    if relative.as_os_str().is_empty() {
        return None;
    }
    let mut folder = match HeldFolder::hold(root) {
        Ok(folder) => folder,
        Err(FilesHomeError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return Some(false);
        }
        Err(_) => return None,
    };
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return None;
        };
        match folder.folder(name) {
            Ok(child) => folder = child,
            Err(_) => return Some(false),
        }
    }
    Some(true)
}

fn absolute_without_parent(path: &Path) -> bool {
    path.is_absolute()
        && !path
            .components()
            .any(|component| component == std::path::Component::ParentDir)
}

fn resolve_missing_tail(path: &Path) -> Option<PathBuf> {
    for ancestor in path.ancestors() {
        match ancestor.canonicalize() {
            Ok(resolved) => return Some(resolved.join(path.strip_prefix(ancestor).ok()?)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // Reject dangling symlinks and unresolved parent components.
                ancestor.file_name()?;
                if ancestor.symlink_metadata().is_ok() {
                    return None;
                }
            }
            Err(_) => return None,
        }
    }
    None
}
