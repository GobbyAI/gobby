//! Dormant cleanup for registrations belonging to this machine.

use crate::{
    checkout_gate::Principal,
    deletion::{self, CLEANUP_TASK_CLOSED, Cleanup, Kind, Options, Outcome},
    effects::MachineEffects,
};
use chrono::{DateTime, TimeDelta, Utc};
use gobby_core::{
    admission::Caller,
    domain_error::{DomainError, DomainErrorClass},
    family::FamilyContext,
    machine::read_machine_id_from_home,
    postgres_pool::{FenceCapture, Pool, TransactionError},
};
use serde_json::{Map, Value, json};
use std::{
    path::{Component, Path, PathBuf},
    sync::Arc,
};
use uuid::Uuid;

pub(crate) const HTTP_PATH: &str = "/api/source-control/worktrees/cleanup";

const WORKTREE_FIELDS: &[&str] = &[
    "id",
    "project_id",
    "machine_id",
    "task_id",
    "branch_name",
    "worktree_path",
    "base_branch",
    "agent_session_id",
    "status",
    "created_at",
    "updated_at",
    "last_activity_at",
    "merged_at",
    "merge_state",
    "cleanup_after",
    "workspace_role",
];

fn invalid(message: impl Into<String>) -> DomainError {
    DomainError::new(DomainErrorClass::Validation, message)
}

fn unavailable() -> DomainError {
    DomainError::new(
        DomainErrorClass::Unavailable,
        "Checkout storage not available",
    )
}

fn forbidden() -> DomainError {
    DomainError::new(
        DomainErrorClass::Forbidden,
        "Checkout cleanup is not permitted",
    )
}

fn machine_refused(code: &str) -> DomainError {
    DomainError::new(DomainErrorClass::Forbidden, code)
        .with_detail(json!({"error_code": code, "stage": "none"}))
}

fn cutoff(hours: i64) -> Result<DateTime<Utc>, DomainError> {
    TimeDelta::try_hours(hours)
        .and_then(|delta| Utc::now().checked_sub_signed(delta))
        .ok_or_else(|| invalid("Invalid hours value"))
}

fn mcp_hours(arguments: &Value) -> Result<i64, DomainError> {
    match arguments.get("hours") {
        None => Ok(24),
        Some(value) => value
            .as_i64()
            .or_else(|| value.as_str()?.trim().parse().ok())
            .ok_or_else(|| invalid("Invalid hours value")),
    }
}

fn mcp_bool(
    arguments: &Value,
    parameter: &str,
    kind: Kind,
    default: bool,
) -> Result<bool, DomainError> {
    match arguments.get(parameter) {
        None => Ok(default),
        Some(Value::Bool(value)) => Ok(*value),
        Some(Value::String(value)) => Ok(match kind {
            Kind::Worktree => matches!(
                value.to_ascii_lowercase().as_str(),
                "true" | "1" | "yes" | "on"
            ),
            Kind::Clone => matches!(value.as_str(), "true" | "True" | "1"),
        }),
        _ => Err(invalid(format!("Invalid {parameter} value"))),
    }
}

struct Candidate {
    id: Uuid,
    row: Value,
    version: String,
}

struct LocalRegistry {
    pool: Arc<Pool>,
    machine: Uuid,
}

impl LocalRegistry {
    fn new(ctx: &FamilyContext) -> Result<Self, DomainError> {
        let pool = ctx.serve_pool().ok_or_else(unavailable)?;
        let machine = read_machine_id_from_home(ctx.home())
            .ok()
            .and_then(|id| id.parse().ok())
            .ok_or_else(unavailable)?;
        Ok(Self { pool, machine })
    }

    async fn authorize(
        &self,
        project: Uuid,
        caller: &Principal,
    ) -> Result<Option<Uuid>, DomainError> {
        let conn = self.pool.get().await.map_err(DomainError::internal)?;
        let owner = conn
            .query_opt(
                "SELECT owner_user_id FROM machines WHERE id=$1",
                &[&self.machine],
            )
            .await
            .map_err(DomainError::internal)?
            .ok_or_else(|| machine_refused("machine_not_found"))?
            .get(0);
        if matches!(caller, Principal::Route(Caller::BrowserConfined(_))) {
            return Err(forbidden());
        }
        if !deletion::authorized(caller, project, owner) {
            return Err(machine_refused("machine_not_owned"));
        }
        Ok(
            if matches!(
                caller,
                Principal::Route(Caller::BreakGlass) | Principal::Unbound
            ) {
                None
            } else {
                owner
            },
        )
    }

    async fn project_at(&self, path: &str) -> Result<Option<Uuid>, DomainError> {
        let conn = self.pool.get().await.map_err(DomainError::internal)?;
        let rows = conn
            .query(
                "WITH roots AS (
                 SELECT project_id, root_path AS root FROM project_checkouts WHERE machine_id=$1
                 UNION ALL SELECT project_id, worktree_path FROM worktrees WHERE machine_id=$1
                 UNION ALL SELECT project_id, clone_path FROM clones WHERE machine_id=$1
             ), matching AS (
                 SELECT project_id, length(root) AS depth FROM roots
                 WHERE root=$2 OR starts_with($2, root || '/')
             )
             SELECT DISTINCT project_id FROM matching WHERE depth=(SELECT max(depth) FROM matching)
             LIMIT 2",
                &[&self.machine, &path],
            )
            .await
            .map_err(DomainError::internal)?;
        Ok(match rows.as_slice() {
            [row] => Some(row.get(0)),
            _ => None,
        })
    }

    async fn resolve_project(
        &self,
        caller: &Principal,
        default: Uuid,
        path: Option<&str>,
    ) -> Result<(Uuid, Option<Uuid>), DomainError> {
        let owner = self.authorize(default, caller).await?;
        let Some(path) = path.filter(|path| !path.is_empty()) else {
            return Ok((default, owner));
        };
        let requested = Path::new(path);
        if !requested.is_absolute()
            || requested
                .components()
                .any(|component| component == Component::ParentDir)
        {
            return Err(invalid("Could not resolve project ID"));
        }
        let unknown = || invalid(format!("No .gobby/project.json found in {path}"));
        let project = self.project_at(path).await?.ok_or_else(unknown)?;
        let requested = PathBuf::from(requested);
        let resolved = tokio::task::spawn_blocking(move || requested.canonicalize())
            .await
            .map_err(DomainError::internal)?
            .map_err(|_| invalid(format!("Project path does not exist: {path}")))?;
        if self
            .project_at(resolved.to_str().ok_or_else(unknown)?)
            .await?
            != Some(project)
        {
            return Err(forbidden());
        }
        Ok((project, owner))
    }

    async fn preview(
        &self,
        selection: &str,
        project: Uuid,
        cutoff: DateTime<Utc>,
        owner: Option<Uuid>,
    ) -> Result<Vec<tokio_postgres::Row>, DomainError> {
        self.pool
            .get()
            .await
            .map_err(DomainError::internal)?
            .query(
                &format!("SELECT w.id, to_jsonb(w), w.xmin::text {selection}"),
                &[&project, &self.machine, &cutoff, &owner],
            )
            .await
            .map_err(DomainError::internal)
    }

    async fn stale(
        &self,
        kind: Kind,
        project: Uuid,
        owner: Option<Uuid>,
        cutoff: DateTime<Utc>,
        dry_run: bool,
    ) -> Result<Vec<Candidate>, DomainError> {
        let (table, activity, status_filter, status) = match kind {
            Kind::Worktree => (
                "worktrees",
                "COALESCE(w.last_activity_at,w.updated_at)",
                "w.status='active'",
                "abandoned",
            ),
            Kind::Clone => (
                "clones",
                "w.updated_at",
                "w.status IN ('active','syncing')",
                "stale",
            ),
        };
        let eligible = format!(
            "FROM {table} w WHERE w.project_id=$1 AND w.machine_id=$2
            AND w.agent_session_id IS NULL AND {status_filter} AND {activity} < $3
            AND ($4::uuid IS NULL OR EXISTS (SELECT 1 FROM machines WHERE id=$2 AND owner_user_id=$4))"
        );
        let order = format!("ORDER BY {activity}, w.id LIMIT 50");
        let rows = if dry_run {
            self.preview(&format!("{eligible} {order}"), project, cutoff, owner)
                .await?
        } else {
            self.pool
                .transaction(None, async |tx| -> Result<_, TransactionError> {
                    tx.query(
                        &format!(
                            "WITH candidates AS MATERIALIZED (
                    SELECT w.id, {activity} AS activity {eligible} {order} FOR UPDATE
                ), marked AS (
                    UPDATE {table} w SET status=$5, updated_at=now()
                    FROM candidates c WHERE w.id=c.id
                    RETURNING w.id, to_jsonb(w) AS payload, w.xmin::text AS version, c.activity
                )
                SELECT id, payload, version FROM marked ORDER BY activity, id"
                        ),
                        &[&project, &self.machine, &cutoff, &owner, &status],
                    )
                    .await
                })
                .await
                .map_err(DomainError::internal)?
        };
        Ok(rows
            .into_iter()
            .map(|row| Candidate {
                id: row.get(0),
                row: row.get(1),
                version: row.get(2),
            })
            .collect())
    }

    async fn expired(
        &self,
        project: Uuid,
        owner: Option<Uuid>,
    ) -> Result<Vec<Candidate>, DomainError> {
        let conn = self.pool.get().await.map_err(DomainError::internal)?;
        let rows = conn
            .query(
                &format!(
                    "SELECT w.id, to_jsonb(w), w.xmin::text FROM worktrees w
                WHERE w.project_id=$1 AND w.machine_id=$2 AND w.agent_session_id IS NULL
                AND w.status='merged' AND w.cleanup_after < now() AND {CLEANUP_TASK_CLOSED}
                AND ($3::uuid IS NULL OR EXISTS (SELECT 1 FROM machines WHERE id=$2 AND owner_user_id=$3))
                ORDER BY w.cleanup_after, w.id LIMIT 50"
                ),
                &[&project, &self.machine, &owner],
            )
            .await
            .map_err(DomainError::internal)?;
        Ok(rows
            .into_iter()
            .map(|row| Candidate {
                id: row.get(0),
                row: row.get(1),
                version: row.get(2),
            })
            .collect())
    }
}

pub(crate) async fn http(
    ctx: &FamilyContext,
    caller: &Caller,
    query: Option<&str>,
) -> Result<Value, DomainError> {
    let mut project = None;
    let mut hours = None;
    let mut dry_run = None;
    for (name, value) in form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
        match name.as_ref() {
            "project_id" => project = Some(value.into_owned()),
            "hours" => hours = Some(value.into_owned()),
            "dry_run" => dry_run = Some(value.into_owned()),
            _ => (),
        }
    }
    let hours = hours
        .as_deref()
        .map(str::trim)
        .map(str::parse)
        .transpose()
        .map_err(|_| invalid("Invalid hours value"))?
        .unwrap_or(24);
    let dry_run = match dry_run.as_deref().map(str::to_ascii_lowercase).as_deref() {
        None | Some("1" | "on" | "t" | "true" | "y" | "yes") => true,
        Some("0" | "off" | "f" | "false" | "n" | "no") => false,
        _ => return Err(invalid("Invalid dry_run value")),
    };
    let Some(project) = project.filter(|id| !id.is_empty()) else {
        return Ok(json!({"candidates": [], "cleaned": 0}));
    };
    if ctx.serve_pool().is_none() {
        return Ok(json!({"candidates": [], "cleaned": 0}));
    }
    let project = project.parse().map_err(|_| invalid("Invalid project ID"))?;
    let registry = LocalRegistry::new(ctx)?;
    let owner = registry
        .authorize(project, &Principal::Route(caller.clone()))
        .await?;
    let rows = registry
        .stale(Kind::Worktree, project, owner, cutoff(hours)?, dry_run)
        .await?;
    let candidates: Vec<Map<String, Value>> = rows
        .into_iter()
        .map(|candidate| {
            WORKTREE_FIELDS
                .iter()
                .map(|&key| (key.to_owned(), candidate.row[key].clone()))
                .collect()
        })
        .collect();
    let cleaned = if dry_run { 0 } else { candidates.len() };
    Ok(json!({"candidates": candidates, "cleaned": cleaned, "dry_run": dry_run}))
}

struct Request {
    kind: Kind,
    project: Uuid,
    owner: Option<Uuid>,
    hours: i64,
    dry_run: bool,
    remove_files: bool,
    force_delete_branch: bool,
}

pub(crate) async fn mcp(
    ctx: &FamilyContext,
    project: Uuid,
    caller: &Principal,
    server: &str,
    tool: &str,
    arguments: &Value,
) -> Option<Result<Value, DomainError>> {
    let kind = match (server, tool) {
        ("gobby-worktrees", "cleanup_stale_worktrees") => Kind::Worktree,
        ("gobby-clones", "cleanup_stale_clones") => Kind::Clone,
        _ => return None,
    };
    Some(
        async {
            let registry = LocalRegistry::new(ctx)?;
            let path = match (kind, arguments.get("project_path")) {
                (Kind::Worktree, Some(Value::String(path))) => Some(path.as_str()),
                (Kind::Worktree, Some(value)) if !value.is_null() => {
                    return Err(invalid("Invalid project_path value"));
                }
                _ => None,
            };
            let (project, owner) = registry.resolve_project(caller, project, path).await?;
            let request = Request {
                kind,
                project,
                owner,
                hours: mcp_hours(arguments)?,
                dry_run: mcp_bool(arguments, "dry_run", kind, true)?,
                remove_files: mcp_bool(
                    arguments,
                    match kind {
                        Kind::Worktree => "delete_git",
                        Kind::Clone => "delete_files",
                    },
                    kind,
                    false,
                )?,
                force_delete_branch: matches!(kind, Kind::Worktree)
                    && mcp_bool(arguments, "force_delete_branch", kind, false)?,
            };
            if request.dry_run {
                return run_mcp(ctx, &registry, caller, &request).await;
            }
            // Finish the guarded local operation even if the client drops the request.
            let ctx = ctx.clone();
            let caller = caller.clone();
            tokio::spawn(FenceCapture::carry(async move {
                run_mcp(&ctx, &registry, &caller, &request).await
            }))
            .await
            .map_err(DomainError::internal)?
        }
        .await,
    )
}

async fn run_mcp(
    ctx: &FamilyContext,
    registry: &LocalRegistry,
    caller: &Principal,
    request: &Request,
) -> Result<Value, DomainError> {
    let stale = registry
        .stale(
            request.kind,
            request.project,
            request.owner,
            cutoff(request.hours)?,
            request.dry_run,
        )
        .await?;
    let available = !request.dry_run && ctx.extension::<Arc<dyn MachineEffects>>().is_some();
    let mut cleaned = Vec::new();
    let mut success = true;
    for candidate in &stale {
        let (mut entry, cleanup) = match request.kind {
            Kind::Worktree => (
                worktree_entry(candidate, false, !request.dry_run),
                Cleanup::StaleWorktree(&candidate.version),
            ),
            Kind::Clone => (
                json!({
                    "id": candidate.id, "branch_name": candidate.row["branch_name"], "clone_path": candidate.row["clone_path"],
                    "marked_stale": !request.dry_run, "files_deleted": false, "record_deleted": false,
                }),
                Cleanup::StaleClone(&candidate.version),
            ),
        };
        if available && request.remove_files {
            success &= apply_removal(ctx, caller, request, candidate, cleanup, &mut entry).await?;
        }
        cleaned.push(entry);
    }
    if matches!(request.kind, Kind::Worktree) {
        for candidate in registry.expired(request.project, request.owner).await? {
            let mut entry = worktree_entry(&candidate, true, false);
            if available {
                let cleanup = Cleanup::ExpiredWorktree(&candidate.version);
                success &=
                    apply_removal(ctx, caller, request, &candidate, cleanup, &mut entry).await?;
            }
            cleaned.push(entry);
        }
    }
    Ok(json!({
        "success": success, "dry_run": request.dry_run, "count": cleaned.len(),
        "cleaned": cleaned, "threshold_hours": request.hours,
    }))
}

fn worktree_entry(candidate: &Candidate, expired: bool, marked_abandoned: bool) -> Value {
    let mut reply = json!({
        "id": candidate.id, "branch_name": candidate.row["branch_name"], "worktree_path": candidate.row["worktree_path"],
        "reason": if expired { "expired" } else { "stale" },
        "marked_abandoned": marked_abandoned, "git_deleted": false,
    });
    if expired {
        reply["cleanup_after"] = candidate.row["cleanup_after"].clone();
    }
    reply
}

async fn apply_removal(
    ctx: &FamilyContext,
    caller: &Principal,
    request: &Request,
    candidate: &Candidate,
    cleanup: Cleanup<'_>,
    entry: &mut Value,
) -> Result<bool, DomainError> {
    let options = Options {
        force: matches!(request.kind, Kind::Clone),
        force_delete_branch: request.force_delete_branch,
        merged_into: None,
    };
    let outcome =
        deletion::remove_cleanup(ctx, candidate.id, request.project, caller, options, cleanup)
            .await?;
    if matches!(request.kind, Kind::Clone) {
        return Ok(clone_removal(entry, outcome));
    }
    Ok(worktree_removal(entry, outcome))
}

fn worktree_removal(entry: &mut Value, outcome: Outcome) -> bool {
    match outcome {
        Outcome::Removed { .. } => entry["git_deleted"] = json!(true),
        Outcome::Missing => {
            entry["git_skipped"] = json!(true);
            entry["git_skip_reason"] = json!("Checkout registration no longer exists");
        }
        Outcome::Refused(error) => {
            entry["git_skipped"] = json!(true);
            let reason = match error["error_code"].as_str() {
                Some(
                    "branch_not_merged_into_base"
                    | "branch_not_merged_into_target"
                    | "merge_state_unresolvable",
                ) if entry["reason"] == "expired" => "Git no longer reports the branch as merged",
                Some("worktree_status_unavailable") => "Could not verify worktree status",
                Some("merge_target_unresolvable") => "Landing branch unavailable",
                _ if error["uncommitted_changes"] == true => "Worktree has uncommitted changes",
                _ => error["error"]
                    .as_str()
                    .or_else(|| error["error_code"].as_str())
                    .unwrap_or("Could not verify worktree removal"),
            };
            entry["git_skip_reason"] = json!(reason);
        }
        Outcome::Incomplete(error) => {
            entry["git_deleted"] = json!(error["git_deleted"] == true);
            if error["error_code"] == "cargo_target_cleanup_failed" {
                entry["error_code"] = error["error_code"].clone();
                entry["cargo_target_error"] = error["error"].clone();
                return false;
            }
            entry["git_error"] = error["error"]
                .as_str()
                .map_or_else(|| json!("Unknown error"), |text| json!(text));
        }
    }
    true
}

fn clone_removal(entry: &mut Value, outcome: Outcome) -> bool {
    match outcome {
        Outcome::Removed { .. } => {
            entry["record_terminal"] = json!(true);
            entry["files_deleted"] = json!(true);
            entry["record_deleted"] = json!(true);
            true
        }
        Outcome::Missing => {
            entry["record_terminal_error"] =
                json!("Clone record disappeared before cleanup could mark it terminal");
            false
        }
        Outcome::Refused(error) => {
            entry["record_terminal"] = json!(false);
            entry["delete_error"] = json!(
                error["error"]
                    .as_str()
                    .or_else(|| error["error_code"].as_str())
                    .unwrap_or("Unknown error")
            );
            false
        }
        Outcome::Incomplete(error) => {
            entry["record_terminal"] = json!(true);
            entry["files_deleted"] = json!(error["files_deleted"] == true);
            entry["delete_error"] = error["error"].clone();
            if error["error_code"] == "cargo_target_cleanup_failed" {
                entry["error_code"] = error["error_code"].clone();
                entry["cargo_target_error"] = error["error"].clone();
            }
            false
        }
    }
}
