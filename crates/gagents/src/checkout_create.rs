//! Dormant native worktree create: `gobby-worktrees:create_worktree` and
//! `POST /api/source-control/worktrees`.
//!
//! Ports `worktrees/creation.py:92-300` and its callers (`mcp_proxy/tools/worktrees/_create.py`,
//! `servers/routes/source_control_worktrees.py:142-176`). The order is Python's: the supplied
//! path, base selection with its fetch, self-base, the `create_branch=false` branch check, the
//! branch conflict, Git, the task, the row, the isolation marker, the pin (MCP only) and the
//! event. The marker and pin are [`CreateEffects`]; with none installed, or with a `provider`
//! whose hook installers have no native port, a create answers unavailable before any effect.
//!
//! Declared differences from Python: a late failure deletes the branch only when this call
//! created it and its tip is still the fork commit (Python ran `branch -D` on a reused
//! branch); fetch failure text has URL userinfo redacted; the managed root follows the Gobby
//! home rather than `Path.home()`; a browser confined to its project may not create; a
//! supplied `project_path` must be a registered checkout or worktree of its project on this
//! machine, and a worktree supplies only the default base, from its recorded branch, while
//! Git runs in the project's checkout.

mod git;
mod http;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gobby_core::admission::Caller;
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::family::FamilyContext;
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::session_ref::python_uuid;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::checkout_attribution::{frozen_refusal, resolve_task};
use crate::checkout_gate::{Principal, admit, failure};
use crate::checkout_tools::{NO_PROJECT, create_input_schema, project_root_at};
use crate::effects::CreateEffects;

pub use git::{Base, checkout_dir_name, select_base};
pub(crate) use http::{HTTP_PATH, http};

/// A create refusal: Python's `WorktreeCreationResult` failure fields.
pub struct Failure {
    error: String,
    code: &'static str,
    existing: Option<(String, String)>,
}

impl Failure {
    /// Python's `error` text.
    pub fn error(&self) -> &str {
        &self.error
    }

    #[cfg(unix)]
    pub(crate) fn code(&self) -> &'static str {
        self.code
    }

    fn new(error: impl Into<String>, code: &'static str) -> Self {
        Self {
            error: error.into(),
            code,
            existing: None,
        }
    }
}

/// What one create needs once its caller is admitted.
struct Plan<'a> {
    pool: Arc<Pool>,
    effects: Arc<dyn CreateEffects>,
    home: PathBuf,
    local: Uuid,
    project: Uuid,
    repo: PathBuf,
    branch: &'a str,
    base: Option<&'a str>,
    worktree_path: Option<&'a str>,
    create_branch: bool,
    /// The task reference and the project it resolves in (MCP only).
    task: Option<(&'a str, Option<Uuid>)>,
    role: &'static str,
    pin: bool,
}

fn unavailable() -> DomainError {
    DomainError::new(
        DomainErrorClass::Unavailable,
        "Checkout tools are not active",
    )
}

pub(crate) fn effects(context: &FamilyContext) -> Option<Arc<dyn CreateEffects>> {
    context
        .extension::<Arc<dyn CreateEffects>>()
        .map(|effects| Arc::clone(&*effects))
}

fn local_machine(context: &FamilyContext) -> Option<Uuid> {
    gobby_core::machine::read_machine_id_from_home(context.home())
        .ok()
        .and_then(|id| id.parse().ok())
}

/// Run blocking Git and filesystem work off the runtime.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, DomainError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(DomainError::internal)
}

/// `create_worktree` for an admitted principal. `default` is the context project, which
/// also scopes a `#N` task reference, as the Python registry's project does.
pub(crate) async fn mcp(
    context: &FamilyContext,
    default: Option<Uuid>,
    principal: &Principal,
    session: Option<Uuid>,
    arguments: &Value,
) -> Result<Value, DomainError> {
    if let Some(invalid) = invalid_arguments(arguments) {
        return Ok(invalid);
    }
    if matches!(principal, Principal::Route(Caller::BrowserConfined(_))) {
        return Err(DomainError::new(
            DomainErrorClass::Forbidden,
            "Checkout create is not permitted",
        ));
    }
    // Python's hub guard checks this machine's ownership first (`remote_workspaces.py:270-361`).
    let (pool, gate) = match admit(context, default.unwrap_or_default(), principal) {
        Ok(admitted) => admitted,
        Err(Ok(refused)) => return Ok(refused),
        Err(Err(error)) => return Err(error),
    };
    if let Some(refused) = pool
        .transaction(None, async |tx| gate.machine(tx).await)
        .await
        .map_err(DomainError::internal)?
    {
        return Ok(refused);
    }
    let text = |key: &str| arguments.get(key).and_then(Value::as_str);
    let effects = match effects(context) {
        Some(effects) if arguments.get("provider").is_none() => effects,
        _ => return Err(unavailable()),
    };
    let task = text("task_id").filter(|task| !task.is_empty());
    if let (Some(session), Some(task)) = (session, task)
        && let Some(refused) = frozen(&pool, gate.local, session, task, default).await?
    {
        return Ok(refused);
    }
    // A registered worktree's recorded branch, the base when the caller names none.
    let mut recorded_base = None;
    let (project, repo) = match text("project_path").filter(|path| !path.is_empty()) {
        Some(path) => match project_root_at(path).await.map_err(DomainError::internal)? {
            Ok((project, root)) => match registered(&pool, gate.local, project, root).await? {
                Some((repo, Registered::Checkout)) => (project, repo),
                Some((repo, Registered::Worktree(branch))) => {
                    if text("base_branch").is_none() {
                        let Some(branch) = branch else {
                            return Ok(json!({
                                "success": false,
                                "error": git::DETACHED_HEAD,
                                "error_code": git::DETACHED_HEAD_CODE,
                            }));
                        };
                        let name = branch.strip_prefix("refs/heads/").unwrap_or(&branch);
                        recorded_base = Some(format!("refs/heads/{name}"));
                    }
                    (project, repo)
                }
                None => {
                    return Ok(json!({
                        "success": false,
                        "error": format!(
                            "Project path is not a registered checkout on this machine: {path}"
                        ),
                        "error_code": "project_path_not_registered",
                    }));
                }
            },
            Err(refused) => return Ok(refused),
        },
        None => match default {
            Some(project) => match checkout_root(&pool, gate.local, project).await? {
                Some(root) => (project, root),
                None => return Ok(failure(NO_PROJECT)),
            },
            None => return Ok(failure(NO_PROJECT)),
        },
    };
    let Some(branch) = text("branch_name") else {
        return Ok(failure("branch_name must be a string"));
    };
    let plan = Plan {
        pool,
        effects,
        home: context.home().to_path_buf(),
        local: gate.local,
        project,
        repo,
        branch,
        base: text("base_branch").or(recorded_base.as_deref()),
        worktree_path: text("worktree_path"),
        create_branch: arguments
            .get("create_branch")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        task: task.map(|task| (task, default)),
        role: "task",
        pin: true,
    };
    Ok(match create(plan).await? {
        Ok(row) => json!({
            "success": true,
            "worktree_id": row["id"],
            "worktree_path": row["worktree_path"],
            "hooks_installed": false,
            "event": event(&row),
        }),
        Err(failure) => {
            let mut reply =
                json!({"success": false, "error": failure.error, "error_code": failure.code});
            if let Some((id, path)) = failure.existing {
                reply["existing_worktree_id"] = json!(id);
                reply["existing_path"] = json!(path);
            }
            reply
        }
    })
}

/// The frozen-workspace refusal of a create for a task the calling session claimed, while
/// that session is in a live run. The task resolves silently: an unknown one is reported
/// by the create itself, after Git.
async fn frozen(
    pool: &Pool,
    local: Uuid,
    session: Uuid,
    task: &str,
    project: Option<Uuid>,
) -> Result<Option<Value>, DomainError> {
    pool.transaction(None, async |tx| {
        let Ok(task) = resolve(tx, task, project).await? else {
            return Ok(None);
        };
        let claimed: Option<Uuid> = tx
            .query_one(
                "SELECT claimed_by_session_id FROM tasks WHERE id=$1",
                &[&task],
            )
            .await?
            .try_get(0)?;
        if claimed != Some(session) {
            return Ok(None);
        }
        frozen_refusal(tx, "create_worktree", None, session, local).await
    })
    .await
    .map_err(DomainError::internal)
}

/// Python's `resolve_task_id_for_mcp`: a `#N`, bare number or path reference resolves in
/// the context project; anything else is a task id, with `get_task`'s text when missing.
pub(crate) async fn resolve(
    tx: &gobby_core::postgres_pool::Transaction<'_>,
    reference: &str,
    project: Option<Uuid>,
) -> Result<Result<Uuid, String>, gobby_core::postgres_pool::TransactionError> {
    let path_form =
        reference.contains('.') && reference.split('.').all(|part| part.parse::<u64>().is_ok());
    let scoped = reference.contains('#')
        || path_form
        || (!reference.is_empty() && reference.bytes().all(|byte| byte.is_ascii_digit()));
    match project {
        Some(project) if scoped => return resolve_task(tx, reference, project, false).await,
        None if reference.contains('#') || reference.bytes().all(|byte| byte.is_ascii_digit()) => {
            return Ok(Err(format!(
                "Task {reference} requires project_id for seq_num lookup"
            )));
        }
        _ => {}
    }
    let missing = format!("Task {reference} not found");
    let Some(id) = python_uuid(reference).and_then(|id| id.parse::<Uuid>().ok()) else {
        return Ok(Err(missing));
    };
    Ok(
        match tx
            .query_opt("SELECT id FROM tasks WHERE id=$1 FOR KEY SHARE", &[&id])
            .await?
        {
            Some(row) => Ok(row.try_get(0)?),
            None => Err(missing),
        },
    )
}

/// This machine's checkout of `project`.
pub(crate) async fn checkout_root(
    pool: &Pool,
    local: Uuid,
    project: Uuid,
) -> Result<Option<PathBuf>, DomainError> {
    let conn = pool.get().await.map_err(DomainError::internal)?;
    Ok(conn
        .query_opt(
            "SELECT root_path FROM project_checkouts WHERE machine_id=$1 AND project_id=$2",
            &[&local, &project],
        )
        .await
        .map_err(DomainError::internal)?
        .map(|row| PathBuf::from(row.get::<_, String>(0))))
}

/// What a supplied `project_path` is registered as on this machine.
enum Registered {
    Checkout,
    /// A worktree, with the branch its row records.
    Worktree(Option<String>),
}

/// This machine's checkout of `project`, when `root` is that checkout or one of the
/// project's worktrees here. An agent can rewrite its worktree's `.git` to name another
/// repository, so Git never runs in a worktree `root`: only its row is used.
async fn registered(
    pool: &Pool,
    local: Uuid,
    project: Uuid,
    root: PathBuf,
) -> Result<Option<(PathBuf, Registered)>, DomainError> {
    let Some(checkout) = checkout_root(pool, local, project).await? else {
        return Ok(None);
    };
    let conn = pool.get().await.map_err(DomainError::internal)?;
    let worktrees: Vec<(String, Option<String>)> = conn
        .query(
            "SELECT worktree_path, branch_name FROM worktrees WHERE machine_id=$1 AND project_id=$2",
            &[&local, &project],
        )
        .await
        .map_err(DomainError::internal)?
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    drop(conn);
    blocking(move || {
        let root = root.canonicalize().ok()?;
        let same = |path: &Path| path.canonicalize().is_ok_and(|path| path == root);
        if same(&checkout) {
            return Some((checkout, Registered::Checkout));
        }
        let (_, branch) = worktrees
            .into_iter()
            .find(|(path, _)| same(Path::new(path)))?;
        Some((checkout, Registered::Worktree(branch)))
    })
    .await
}

/// The `worktree_created` event Python emits.
fn event(row: &Value) -> Value {
    json!({
        "event_type": "worktree_created",
        "worktree_id": row["id"],
        "project_id": row["project_id"],
        "branch_name": row["branch_name"],
        "worktree_path": row["worktree_path"],
        "base_branch": row["base_branch"],
        "task_id": row["task_id"],
    })
}

/// Python's `create_worktree` once the caller and project are settled: the created row as
/// `to_jsonb`, or the refusal.
async fn create(plan: Plan<'_>) -> Result<Result<Value, Failure>, DomainError> {
    let (home, repo) = (plan.home.clone(), plan.repo.clone());
    let (branch, base) = (plan.branch.to_owned(), plan.base.map(str::to_owned));
    let (supplied, create_branch) = (plan.worktree_path.map(str::to_owned), plan.create_branch);
    // The supplied path, base selection, self-base and the existing-branch check.
    let selected = blocking(move || -> Result<_, Failure> {
        let path = supplied
            .map(|path| git::supplied_path(&home, &path))
            .transpose()?;
        let mut selected = git::select_base(&repo, base.as_deref())?;
        if selected.branch == branch.strip_prefix("refs/heads/").unwrap_or(&branch) {
            return Err(Failure::new(
                "Choose a merge base different from the worktree branch",
                "merge_target_is_source_branch",
            ));
        }
        if !create_branch {
            let name = branch.strip_prefix("refs/heads/").unwrap_or(&branch);
            let Some(tip) = git::local_commit(&repo, &format!("refs/heads/{name}^{{commit}}"))
            else {
                return Err(Failure::new(
                    format!("Branch '{branch}' does not exist"),
                    "branch_not_found",
                ));
            };
            selected.commit = tip;
        }
        Ok((path, selected))
    })
    .await?;
    let (path, base) = match selected {
        Ok(selected) => selected,
        Err(failure) => return Ok(Err(failure)),
    };
    if let Some(existing) = conflict(&plan).await? {
        return Ok(Err(existing));
    }

    let (home, repo, branch) = (plan.home.clone(), plan.repo.clone(), plan.branch.to_owned());
    let (base_branch, fork) = (base.branch.clone(), base.commit.clone());
    let made = blocking(move || {
        let path = match path {
            Some(path) => path,
            None => git::default_path(&home, &repo, &branch).map_err(Some)?,
        };
        let created = git::create(&repo, &path, &branch, &base_branch, &fork, create_branch)?;
        Ok::<_, Option<String>>((path, created))
    })
    .await?;
    let (path, created) = match made {
        Ok(made) => made,
        Err(error) => {
            return Ok(Err(Failure::new(
                error.unwrap_or_else(|| "Failed to create git worktree".into()),
                "git_create_failed",
            )));
        }
    };
    let undo = Undo {
        repo: plan.repo.clone(),
        path: path.clone(),
        created,
        fork: base.commit.clone(),
    };

    let task = match plan.task {
        None => None,
        Some((reference, project)) => {
            let resolved = plan
                .pool
                .transaction(None, async |tx| resolve(tx, reference, project).await)
                .await;
            match resolved {
                Ok(Ok(task)) => Some(task),
                Ok(Err(error)) => {
                    undo.run().await?;
                    return Ok(Err(Failure::new(
                        format!("Invalid task reference: {error}"),
                        "invalid_task_reference",
                    )));
                }
                Err(error) => {
                    undo.run().await?;
                    return Err(DomainError::internal(error));
                }
            }
        }
    };

    let base_commit_sha = undo.created.branch_ref.as_ref().map(|_| undo.fork.as_str());
    let (row, id, version) = match insert(&plan, &path, &base.branch, base_commit_sha, task).await {
        Ok(row) => row,
        Err(error) => {
            undo.run().await?;
            return Ok(Err(Failure::new(
                format!("Failed to record worktree in database: {error}"),
                "storage_create_failed",
            )));
        }
    };
    let marker = crate::effects::write_isolation_marker(
        plan.effects.as_ref(),
        plan.project,
        &plan.repo,
        &path,
        &base.commit,
    )
    .await;
    if let Err(error) = marker {
        discard(&plan, &undo, id, &version).await?;
        return Ok(Err(Failure::new(
            format!("Failed to write isolation marker: {}", error.message(&path)),
            "isolation_marker_failed",
        )));
    }
    if plan.pin
        && let Err(error) = plan.effects.pin(&path).await
    {
        discard(&plan, &undo, id, &version).await?;
        return Ok(Err(Failure::new(
            format!("Failed to pin code index: {error}"),
            "code_index_pin_failed",
        )));
    }
    Ok(Ok(row))
}

/// Python's `get_by_branch` on this machine: the raw branch name, in the project.
async fn conflict(plan: &Plan<'_>) -> Result<Option<Failure>, DomainError> {
    let conn = plan.pool.get().await.map_err(DomainError::internal)?;
    let row = conn
        .query_opt(
            "SELECT id, worktree_path FROM worktrees WHERE project_id=$1 AND branch_name=$2 AND machine_id=$3 LIMIT 1",
            &[&plan.project, &plan.branch, &plan.local],
        )
        .await
        .map_err(DomainError::internal)?;
    Ok(row.map(|row| {
        let (id, path): (Uuid, String) = (row.get(0), row.get(1));
        Failure {
            error: format!("Worktree already exists for branch '{}'", plan.branch),
            code: "branch_conflict",
            existing: Some((id.to_string(), path)),
        }
    }))
}

async fn insert(
    plan: &Plan<'_>,
    path: &Path,
    base_branch: &str,
    base_commit_sha: Option<&str>,
    task: Option<Uuid>,
) -> Result<(Value, Uuid, String), String> {
    let path = path.to_string_lossy().into_owned();
    let id = Uuid::new_v4();
    let row = plan
        .pool
        .transaction(None, async |tx| -> Result<_, TransactionError> {
            tx.query_one(
                "INSERT INTO worktrees (id, project_id, machine_id, task_id, branch_name,
                    worktree_path, base_branch, agent_session_id, status, last_activity_at,
                    workspace_role, base_commit_sha)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, NULL, 'active', now(), $8, $9)
                 RETURNING to_jsonb(worktrees.*), xmin::text",
                &[
                    &id,
                    &plan.project,
                    &plan.local,
                    &task,
                    &plan.branch,
                    &path,
                    &base_branch,
                    &plan.role,
                    &base_commit_sha,
                ],
            )
            .await
        })
        .await
        .map_err(|error| DomainError::internal(error).to_string())?;
    Ok((row.get(0), id, row.get(1)))
}

/// Undo Git's part of a create.
struct Undo {
    repo: PathBuf,
    path: PathBuf,
    created: git::Created,
    fork: String,
}

impl Undo {
    async fn run(&self) -> Result<(), DomainError> {
        let (repo, path, fork) = (self.repo.clone(), self.path.clone(), self.fork.clone());
        let branch_ref = self.created.branch_ref.clone();
        blocking(move || {
            git::rollback(&repo, &path, &git::Created { branch_ref }, &fork);
        })
        .await
    }
}

/// A successor can take over the checkout while the marker or pin is running.
async fn still_ours(pool: &Pool, id: Uuid, version: &str) -> Result<bool, DomainError> {
    let conn = pool.get().await.map_err(DomainError::internal)?;
    let row = conn
        .query_opt(
            "SELECT 1 FROM worktrees WHERE id=$1 AND xmin::text=$2",
            &[&id, &version],
        )
        .await
        .map_err(DomainError::internal)?;
    Ok(row.is_some())
}

/// Python's `_discard_worktree`: the Git rollback, then the row. Best effort.
async fn discard(plan: &Plan<'_>, undo: &Undo, id: Uuid, version: &str) -> Result<(), DomainError> {
    if !still_ours(&plan.pool, id, version).await? {
        return Ok(());
    }
    undo.run().await?;
    let _ = plan
        .pool
        .transaction(None, async |tx| -> Result<_, TransactionError> {
            tx.execute(
                "DELETE FROM worktrees WHERE id=$1 AND xmin::text=$2",
                &[&id, &version],
            )
            .await
        })
        .await;
    Ok(())
}

/// The MCP proxy's argument check of Python's schema, with its reply.
fn invalid_arguments(arguments: &Value) -> Option<Value> {
    const PROPERTIES: [&str; 7] = [
        "branch_name",
        "base_branch",
        "task_id",
        "worktree_path",
        "create_branch",
        "project_path",
        "provider",
    ];
    const PROVIDERS: [&str; 3] = ["claude", "codex", "droid"];
    let mut errors = Vec::new();
    for (key, value) in arguments.as_object().into_iter().flatten() {
        if !PROPERTIES.contains(&key.as_str()) {
            errors.push(
                match PROPERTIES
                    .iter()
                    .find(|name| name.contains(key.as_str()) || key.contains(*name))
                {
                    Some(similar) => {
                        format!("Unknown parameter '{key}'. Did you mean '{similar}'?")
                    }
                    None => {
                        let valid: Vec<String> =
                            PROPERTIES.iter().map(|name| format!("'{name}'")).collect();
                        format!(
                            "Unknown parameter '{key}'. Valid parameters: [{}]",
                            valid.join(", ")
                        )
                    }
                },
            );
            continue;
        }
        if key == "provider" {
            if !value
                .as_str()
                .is_some_and(|provider| PROVIDERS.contains(&provider))
            {
                errors.push(
                    "Invalid value for parameter 'provider': expected one of 'claude', 'codex', \
                     'droid'"
                        .to_owned(),
                );
            }
            continue;
        }
        let (expected, matches) = if key == "create_branch" {
            ("boolean", value.is_boolean())
        } else {
            ("string", value.is_string())
        };
        if !matches {
            errors.push(format!(
                "Invalid type for parameter '{key}': expected {expected}, got {}",
                json_type(value)
            ));
        }
    }
    if arguments.get("branch_name").is_none() {
        errors.push("Missing required parameter 'branch_name'".to_owned());
    }
    if errors.is_empty() {
        return None;
    }
    let shown: Vec<String> = errors
        .iter()
        .map(|error| json!(error).to_string())
        .collect();
    Some(json!({
        "success": false,
        "error": format!("Invalid arguments: [{}]", shown.join(", ")),
        "error_code": "INVALID_ARGUMENTS",
        "validation_errors": errors,
        "server_name": "gobby-worktrees",
        "tool_name": "create_worktree",
        "hint": "Review the schema for the accepted arguments.",
        "schema": create_input_schema(),
    }))
}

/// The JSON type name Python's argument check reports.
pub(crate) fn json_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::String(_) => "string",
        Value::Object(_) => "object",
        Value::Array(_) => "array",
        Value::Number(number)
            if number.is_i64()
                || number.is_u64()
                || number.as_f64().is_some_and(|float| float.fract() == 0.0) =>
        {
            "integer"
        }
        Value::Number(_) => "number",
    }
}
