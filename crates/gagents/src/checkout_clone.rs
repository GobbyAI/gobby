//! Dormant native `gobby-clones:create_clone`.

mod files;

use std::fs::File;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gobby_core::admission::Caller;
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::family::FamilyContext;
use gobby_core::git_child::run_git_in_held_directory_capped;
use gobby_core::held_directory;
use gobby_core::postgres_pool::{FenceCapture, Pool, TransactionError};
use gobby_core::project_metadata::{self, MetadataGuard, MetadataRefusal};
use serde_json::{Value, json};
use tokio::process::Command;
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::checkout_attribution::frozen_refusal;
use crate::checkout_create::{self, Base, checkout_dir_name, checkout_root, select_base};
use crate::checkout_gate::{Principal, admit};
use crate::checkout_tools::clone_input_schema;
use crate::effects::CreateEffects;
use files::{Destination, Owned};

const GIT_TIMEOUT: Duration = Duration::from_secs(30);
const CLONE_TIMEOUT: Duration = Duration::from_secs(300);
const GIT_OUTPUT_LIMIT: u64 = 1024 * 1024;
const TRANSPORTS: &str = "file:git:http:https:ssh";

struct Failure {
    message: String,
    code: Option<&'static str>,
    keep_directory: bool,
}

impl Failure {
    fn plain(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: None,
            keep_directory: false,
        }
    }

    fn coded(message: impl Into<String>, code: &'static str) -> Self {
        Self {
            message: message.into(),
            code: Some(code),
            keep_directory: false,
        }
    }

    fn reply(self) -> Value {
        let mut reply = json!({"success": false, "error": self.message});
        if let Some(code) = self.code {
            reply["error_code"] = json!(code);
        }
        reply
    }
}

fn outside_root(root: &Path) -> Failure {
    Failure::coded(
        format!("Clone path must be directly under {}", root.display()),
        "clone_path_outside_root",
    )
}

fn invalid_clone_argument() -> Failure {
    Failure::coded("Invalid clone argument", "invalid_clone_argument")
}

struct Request {
    branch: String,
    remote: Option<String>,
    base: Option<String>,
    depth: i64,
    destination: Destination,
}

struct Plan {
    pool: Arc<Pool>,
    effects: Arc<dyn CreateEffects>,
    repo: PathBuf,
    project: Uuid,
    machine: Uuid,
    task: Option<Uuid>,
    request: Request,
}

pub(crate) async fn mcp(
    context: &FamilyContext,
    default: Option<Uuid>,
    principal: &Principal,
    session: Option<Uuid>,
    arguments: &Value,
) -> Result<Value, DomainError> {
    if let Some(reply) = argument_errors(arguments) {
        return Ok(reply);
    }
    if matches!(principal, Principal::Route(Caller::BrowserConfined(_))) {
        return Err(DomainError::new(
            DomainErrorClass::Forbidden,
            "Checkout create is not permitted",
        ));
    }
    let Some(project) = default else {
        return Ok(Failure::plain("No project context available for clone creation").reply());
    };
    let (pool, gate) = match admit(context, project, principal) {
        Ok(admitted) => admitted,
        Err(refusal) => return refusal,
    };
    let fence = FenceCapture::current_for(&pool).unwrap_or_else(|| pool.capture_fence());
    let effects = checkout_create::effects(context).ok_or_else(|| {
        DomainError::new(
            DomainErrorClass::Unavailable,
            "Checkout tools are not active",
        )
    })?;
    let text = |key: &str| {
        arguments
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    let Some(branch) = arguments["branch_name"].as_str() else {
        return Ok(invalid_clone_argument().reply());
    };
    let remote = text("remote_url");
    if branch.is_empty()
        || branch.starts_with('-')
        || branch.contains('\0')
        || remote.is_some_and(invalid_remote)
    {
        return Ok(invalid_clone_argument().reply());
    }
    let depth = arguments
        .get("depth")
        .map_or(1, |depth| depth.as_i64().unwrap_or(i64::MAX));
    if remote.is_some() && !(1..=i64::from(i32::MAX)).contains(&depth) {
        return Ok(Failure::plain("Clone failed: invalid clone depth").reply());
    }
    let preparation = fence
        .clone()
        .scope(pool.transaction(None, async |tx| {
            if let Some(refusal) = gate.machine(tx).await? {
                return Ok(Err(refusal));
            }
            let Some(row) = tx
                .query_opt("SELECT name FROM projects WHERE id=$1", &[&project])
                .await?
            else {
                return Ok(Err(
                    Failure::plain(format!("Project not found: {project}")).reply()
                ));
            };
            let name: String = row.try_get(0)?;
            let task = match text("task_id") {
                Some(reference) => {
                    match checkout_create::resolve(tx, reference, Some(project)).await? {
                        Ok(task) => Some(task),
                        Err(error) => return Ok(Err(Failure::plain(error).reply())),
                    }
                }
                None => None,
            };
            let owner = if let Some(task) = task {
                tx.query_one(
                    "SELECT claimed_by_session_id FROM tasks WHERE id=$1",
                    &[&task],
                )
                .await?
                .try_get::<_, Option<Uuid>>(0)?
            } else {
                None
            };
            if let Some(session) = owner.or(session)
                && let Some(refusal) =
                    frozen_refusal(tx, "create_clone", None, session, gate.local).await?
            {
                return Ok(Err(refusal));
            }
            Ok::<_, TransactionError>(Ok((name, task)))
        }))
        .await
        .map_err(DomainError::internal)?;
    let (project_name, task) = match preparation {
        Ok(prepared) => prepared,
        Err(reply) => return Ok(reply),
    };
    let Some(repo) = checkout_root(&pool, gate.local, project).await? else {
        return Ok(Failure::plain("Clone tools require a git repository context").reply());
    };
    let destination = match Destination::new(
        context.home().to_path_buf(),
        project_name,
        &checkout_dir_name(branch),
        arguments["clone_path"].as_str(),
    ) {
        Ok(destination) => destination,
        Err(failure) => return Ok(failure.reply()),
    };
    let plan = Plan {
        pool,
        effects,
        repo,
        project,
        machine: gate.local,
        task,
        request: Request {
            branch: branch.to_owned(),
            remote: remote.map(str::to_owned),
            base: text("base_branch").map(str::to_owned),
            depth,
            destination,
        },
    };
    // The worker settles its own I/O and rollbacks when the caller drops the request.
    let (cancel, cancelled) = oneshot::channel::<()>();
    let result = tokio::spawn(fence.scope(create(plan, cancelled)))
        .await
        .map_err(DomainError::internal)?;
    drop(cancel);
    Ok(result.unwrap_or_else(Failure::reply))
}

async fn create(plan: Plan, mut cancelled: oneshot::Receiver<()>) -> Result<Value, Failure> {
    checkpoint(&plan.pool, &mut cancelled).await?;
    let result = tokio::task::spawn_blocking(move || {
        let owned = plan.request.destination.reserve()?;
        Ok::<_, Failure>((plan, owned))
    })
    .await
    .map_err(|_| Failure::plain("Clone failed: could not reserve the directory"))??;
    let (plan, owned) = result;
    let result = populate(&plan, &owned, &mut cancelled).await;
    if result.as_ref().is_err_and(|error| !error.keep_directory) {
        let _ = tokio::task::spawn_blocking(move || owned.remove()).await;
    }
    result
}

async fn populate(
    plan: &Plan,
    owned: &Owned,
    cancelled: &mut oneshot::Receiver<()>,
) -> Result<Value, Failure> {
    let request = &plan.request;
    let path = &request.destination.path;
    checkpoint(&plan.pool, cancelled).await?;
    let (base, remote, source) = match &request.remote {
        Some(remote) => {
            git(
                &owned.directory,
                [
                    "clone",
                    "--depth",
                    &request.depth.to_string(),
                    "--single-branch",
                    "-b",
                    &request.branch,
                    "--",
                    remote,
                    ".",
                ],
                CLONE_TIMEOUT,
            )
            .await?;
            let commit = git(&owned.directory, ["rev-parse", "HEAD"], GIT_TIMEOUT).await?;
            (
                Base {
                    branch: request.base.clone().unwrap_or_else(|| "main".into()),
                    commit,
                },
                remote.clone(),
                "cold",
            )
        }
        None => {
            let repo_path = plan.repo.clone();
            let requested = request.base.clone();
            let base =
                tokio::task::spawn_blocking(move || select_base(&repo_path, requested.as_deref()))
                    .await
                    .map_err(|_| Failure::plain("Clone failed: cannot select the base"))?
                    .map_err(|failure| Failure::coded(failure.error(), failure.code()))?;
            checkpoint(&plan.pool, cancelled).await?;
            git(
                &owned.directory,
                [
                    "clone",
                    "--no-checkout",
                    "--",
                    &plan.repo.to_string_lossy(),
                    ".",
                ],
                CLONE_TIMEOUT,
            )
            .await?;
            checkpoint(&plan.pool, cancelled).await?;
            git(
                &owned.directory,
                ["checkout", "-B", &request.branch, &base.commit],
                GIT_TIMEOUT,
            )
            .await?;
            let repo = held_directory::open(&plan.repo)
                .map_err(|_| Failure::plain("Clone tools require a git repository context"))?;
            let remote = git(&repo, ["remote", "get-url", "origin"], GIT_TIMEOUT)
                .await
                .unwrap_or_else(|_| plan.repo.to_string_lossy().into_owned());
            (base, without_credentials(&remote), "local")
        }
    };
    checkpoint(&plan.pool, cancelled).await?;
    git(
        &owned.directory,
        ["config", "pull.rebase", "true"],
        GIT_TIMEOUT,
    )
    .await?;
    confirm_path(owned, path)?;
    if source == "local" {
        checkpoint(&plan.pool, cancelled).await?;
        let source_path = plan.repo.clone();
        let guard = tokio::task::spawn_blocking(move || metadata_guard(&source_path))
            .await
            .map_err(|_| Failure::plain("Project metadata is unavailable"))??;
        if let Some(_guard) = guard {
            checkpoint(&plan.pool, cancelled).await?;
            confirm_path(owned, path)?;
            plan.effects
                .isolation_marker(plan.project, &plan.repo, path, &base.commit)
                .await
                .map_err(|error| {
                    Failure::plain(format!("Failed to write isolation marker: {error}"))
                })?;
        }
        checkpoint(&plan.pool, cancelled).await?;
        confirm_path(owned, path)?;
        plan.effects
            .pin(path)
            .await
            .map_err(|error| Failure::plain(format!("Failed to pin code index: {error}")))?;
    }
    checkpoint(&plan.pool, cancelled).await?;
    confirm_path(owned, path)?;
    let clone = publish(plan, owned, &base.branch, &remote, cancelled).await?;
    Ok(json!({
        "success": true,
        "clone": clone,
        "base_commit_sha": base.commit,
        "index_source": source,
        "message": format!("Created clone at {}", path.display()),
    }))
}

fn metadata_guard(path: &Path) -> Result<Option<MetadataGuard>, Failure> {
    match std::fs::symlink_metadata(path.join(".gobby")) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        _ => {}
    }
    let guard =
        project_metadata::lock(path, project_metadata::MAX_LOCK_WAIT).map_err(metadata_failure)?;
    guard.read_bounded(1024 * 1024).map_err(metadata_failure)?;
    Ok(Some(guard))
}

fn metadata_failure(refusal: MetadataRefusal) -> Failure {
    if refusal == MetadataRefusal::PendingRecovery {
        Failure::coded(
            "Project metadata recovery is pending",
            "project_metadata_recovery_pending",
        )
    } else {
        Failure::coded(
            "Project metadata is unavailable",
            "project_metadata_unavailable",
        )
    }
}

fn confirm_path(owned: &Owned, path: &Path) -> Result<(), Failure> {
    if owned.still_names(path) {
        Ok(())
    } else {
        Err(Failure::plain(
            "Clone failed: the reserved directory was replaced",
        ))
    }
}

async fn checkpoint(pool: &Pool, cancelled: &mut oneshot::Receiver<()>) -> Result<(), Failure> {
    if is_cancelled(cancelled) {
        return Err(Failure::plain("Clone creation was cancelled"));
    }
    pool.transaction(None, async |_| Ok::<_, TransactionError>(()))
        .await
        .map_err(|_| Failure::plain("Clone creation no longer has write authority"))
}

fn is_cancelled(cancelled: &mut oneshot::Receiver<()>) -> bool {
    !matches!(
        cancelled.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    )
}

async fn publish(
    plan: &Plan,
    owned: &Owned,
    base: &str,
    remote: &str,
    cancelled: &mut oneshot::Receiver<()>,
) -> Result<Value, Failure> {
    let destination = &plan.request.destination.path;
    let path = destination.to_string_lossy();
    let id = Uuid::new_v4();
    plan.pool
        .transaction(None, async |tx| {
            if is_cancelled(cancelled) || !owned.still_names(destination) {
                return Err(TransactionError::Aborted);
            }
            let row = tx
                .query_one(
                    "INSERT INTO clones (id, project_id, machine_id, branch_name, clone_path, \
                     base_branch, task_id, remote_url, status, workspace_role) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'active', 'task') \
                     RETURNING to_jsonb(clones.*)",
                    &[
                        &id,
                        &plan.project,
                        &plan.machine,
                        &plan.request.branch,
                        &path.as_ref(),
                        &base,
                        &plan.task,
                        &remote,
                    ],
                )
                .await?;
            if is_cancelled(cancelled) || !owned.still_names(destination) {
                return Err(TransactionError::Aborted);
            }
            Ok::<_, TransactionError>(row.try_get(0)?)
        })
        .await
        .map_err(|error| {
            if matches!(
                error,
                TransactionError::IndeterminateCommit(_)
                    | TransactionError::IndeterminateCommitTimeout
            ) {
                // The row may already be durable. Keep the checkout for reconciliation.
                let mut failure = Failure::coded(
                    "Clone record publication was not confirmed",
                    "clone_publication_unconfirmed",
                );
                failure.keep_directory = true;
                failure
            } else {
                Failure::plain("Clone failed: could not publish the record")
            }
        })
}

async fn git<const N: usize>(
    directory: &File,
    arguments: [&str; N],
    timeout: Duration,
) -> Result<String, Failure> {
    let failed = || Failure::plain("Clone failed: Git rejected the requested checkout");
    let dir = OwnedFd::from(directory.try_clone().map_err(|_| failed())?);
    let mut command = Command::new("git");
    for (name, _) in
        std::env::vars_os().filter(|(name, _)| name.as_encoded_bytes().starts_with(b"GIT_"))
    {
        command.env_remove(name);
    }
    command
        .env("GIT_ALLOW_PROTOCOL", TRANSPORTS)
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
        ])
        .args(arguments);
    let output = run_git_in_held_directory_capped(&dir, command, timeout, GIT_OUTPUT_LIMIT)
        .await
        .map_err(|_| failed())?;
    if !output.status.success() {
        return Err(failed());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn invalid_remote(remote: &str) -> bool {
    let remote = remote.trim_start();
    remote.starts_with('-')
        || remote.contains('\0')
        || remote.split_once("://").is_some_and(|(scheme, _)| {
            !TRANSPORTS
                .split(':')
                .any(|transport| scheme.eq_ignore_ascii_case(transport))
        })
        || remote.split_once("::").is_some_and(|(prefix, _)| {
            !prefix.is_empty()
                && prefix
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
        || without_credentials(remote) != remote
}

fn without_credentials(remote: &str) -> String {
    if let Some((scheme, rest)) = remote.split_once("://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
        if let Some((userinfo, _)) = authority.rsplit_once('@')
            && (scheme.eq_ignore_ascii_case("http")
                || scheme.eq_ignore_ascii_case("https")
                || userinfo.contains(':'))
        {
            return format!("{scheme}://{}", &rest[userinfo.len() + 1..]);
        }
    }
    remote.to_owned()
}

fn argument_errors(arguments: &Value) -> Option<Value> {
    const PROPERTIES: [&str; 6] = [
        "branch_name",
        "clone_path",
        "remote_url",
        "task_id",
        "base_branch",
        "depth",
    ];
    let mut errors = Vec::new();
    for (key, value) in arguments.as_object().into_iter().flatten() {
        if !PROPERTIES.contains(&key.as_str()) {
            errors.push(format!(
                "Unknown parameter '{key}'. Valid parameters: [{}]",
                PROPERTIES.join(", ")
            ));
            continue;
        }
        let (expected, matches) = if key == "depth" {
            (
                "integer",
                value.as_i64().is_some() || value.as_u64().is_some(),
            )
        } else {
            ("string", value.is_string())
        };
        if !matches {
            errors.push(format!(
                "Invalid type for parameter '{key}': expected {expected}, got {}",
                checkout_create::json_type(value)
            ));
        }
    }
    if arguments.get("branch_name").is_none() {
        errors.push("Missing required parameter 'branch_name'".into());
    }
    if errors.is_empty() {
        return None;
    }
    Some(json!({
        "success": false,
        "error": format!("Invalid arguments: {}", json!(errors)),
        "error_code": "INVALID_ARGUMENTS",
        "validation_errors": errors,
        "server_name": "gobby-clones",
        "tool_name": "create_clone",
        "hint": "Review the schema for the accepted arguments.",
        "schema": clone_input_schema(),
    }))
}
